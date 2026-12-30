use broscribe_platform::visual_context::WindowCandidate;
use broscribe_platform::{Result, WindowInfo, WindowInspector};
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, RECT},
        Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute},
        UI::WindowsAndMessaging::*,
    },
    core::BOOL,
};
#[path = "ax.rs"]
pub(crate) mod ax;
#[path = "status.rs"]
mod status;
pub use ax::WinAppUiReader;
pub use status::WinStatusItem;

pub struct WinWindowInspector;

pub(crate) fn cloaked(hwnd: HWND) -> Option<bool> {
    let mut flags = 0u32;
    // SAFETY: DWMWA_CLOAKED writes a DWORD to the supplied buffer.
    unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            std::ptr::from_mut(&mut flags).cast(),
            size_of::<u32>() as u32,
        )
    }
    .ok()?;
    Some(flags != 0)
}

fn document_window(hwnd: HWND, pid: u32) -> bool {
    let mut rect = RECT::default();
    let mut owner = 0;
    // SAFETY: the output buffers live through each call. Check the owner
    // again after looking up the app, since a window can disappear mid-list.
    unsafe {
        IsWindowVisible(hwnd).as_bool()
            && !IsIconic(hwnd).as_bool()
            && cloaked(hwnd) == Some(false)
            && GetWindowRect(hwnd, &mut rect).is_ok()
            && rect.right > rect.left
            && rect.bottom > rect.top
            && GetWindowThreadProcessId(hwnd, Some(&mut owner)) != 0
            && owner == pid
    }
}

pub(crate) fn top_windows(pid: Option<u32>) -> Result<Vec<(HWND, u32)>> {
    unsafe extern "system" fn collect(hwnd: HWND, param: LPARAM) -> BOOL {
        let windows = unsafe { &mut *(param.0 as *mut Vec<(HWND, u32)>) };
        if unsafe { IsWindowVisible(hwnd) }.as_bool() {
            let mut pid = 0;
            unsafe {
                GetWindowThreadProcessId(hwnd, Some(&mut pid));
            }
            if pid != 0 {
                windows.push((hwnd, pid));
            }
        }
        true.into()
    }
    let mut windows: Vec<(HWND, u32)> = Vec::new();
    unsafe {
        EnumWindows(
            Some(collect),
            LPARAM((&mut windows as *mut Vec<(HWND, u32)>) as isize),
        )
    }
    .map_err(|e| crate::error("enumerating top-level windows", e))?;
    if let Some(pid) = pid {
        windows.retain(|(_, owner)| *owner == pid);
    }
    Ok(windows)
}
impl WindowInspector for WinWindowInspector {
    fn document_windows(&self) -> Result<Vec<WindowCandidate>> {
        let mut apps = std::collections::HashMap::new();
        Ok(top_windows(None)?
            .into_iter()
            .filter_map(|(hwnd, pid)| {
                let app_id = apps
                    .entry(pid)
                    .or_insert_with(|| {
                        crate::native::process_path(pid)
                            .as_deref()
                            .and_then(crate::native::app_identity)
                    })
                    .clone()?;
                // The focused app can have a different PID and its own
                // exclusion. Never offer its frame under the shared host.
                if app_id.eq_ignore_ascii_case("ApplicationFrameHost.exe")
                    || !document_window(hwnd, pid)
                {
                    return None;
                }
                Some(WindowCandidate {
                    app_id,
                    pid,
                    window_id: hwnd.0 as usize as u64,
                })
            })
            .collect())
    }

    fn window_app_ids(&self) -> Result<Vec<String>> {
        let pids: std::collections::BTreeSet<_> =
            top_windows(None)?.into_iter().map(|(_, pid)| pid).collect();
        Ok(pids
            .into_iter()
            .filter_map(crate::native::process_path)
            .filter_map(|path| crate::native::app_identity(&path))
            .collect())
    }

    fn windows(&self) -> Result<Vec<WindowInfo>> {
        top_windows(None).map(|windows| {
            let mut by_pid: std::collections::HashMap<u32, (String, Option<String>)> =
                std::collections::HashMap::new();
            windows
                .into_iter()
                .map(|(hwnd, pid)| {
                    let (app, bundle_id) = by_pid
                        .entry(pid)
                        .or_insert_with(|| {
                            let path = crate::native::process_path(pid);
                            let app = path
                                .as_ref()
                                .and_then(|p| p.file_stem())
                                .map(|s| s.to_string_lossy().into_owned())
                                .unwrap_or_default();
                            let bundle_id = path.as_deref().and_then(crate::native::app_identity);
                            (app, bundle_id)
                        })
                        .clone();
                    let len = unsafe { GetWindowTextLengthW(hwnd) }.max(0) as usize;
                    let mut title = vec![0u16; (len + 1).min(32768)];
                    let copied = unsafe { GetWindowTextW(hwnd, &mut title) }.max(0) as usize;
                    WindowInfo {
                        pid,
                        app,
                        bundle_id,
                        title: Some(String::from_utf16_lossy(&title[..copied])),
                    }
                })
                .collect()
        })
    }
}
