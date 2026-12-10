//! Optional, non-prompting visual/OCR fallback for meeting-app tiles on
//! Windows (design §9).
//!
//! Captures the single matching on-screen top-level window once per cycle in
//! memory via GDI `PrintWindow(..., PW_RENDERFULLCONTENT)`, crops badge and
//! nameplate regions purely in memory, detects animated speaking badges, and
//! runs local Windows WinRT OCR (`Windows.Media.Ocr.OcrEngine`) on unnamed
//! tile nameplates. Never prompts for permission, never writes images to disk,
//! and never sends pixels over the network.

use std::ffi::c_void;
use std::mem::size_of;
use std::time::Instant;

use broscribe_platform::visual::{
    CaptureAbort, VisualCache, accept_ocr_candidate, select_unambiguous_window,
};
use broscribe_platform::{
    AxRect, Result, VisualInspectOutcome, VisualTileQuery, VisualTileReader, VisualTileResult,
};
use windows::Graphics::Imaging::{BitmapPixelFormat, SoftwareBitmap};
use windows::Media::Ocr::OcrEngine;
use windows::Security::Cryptography::CryptographicBuffer;
use windows::Win32::Foundation::{HWND, LPARAM, RECT};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS,
    DeleteDC, DeleteObject, GdiFlush, GetDC, HBITMAP, HDC, HGDIOBJ, ReleaseDC, SelectObject,
};
use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindowRect, GetWindowThreadProcessId, IsHungAppWindow, IsIconic,
    IsWindowVisible, PW_RENDERFULLCONTENT,
};
use windows_core::BOOL;

/// Maximum window bitmap dimension accepted for in-memory capture.
const MAX_CAPTURE_DIM: i32 = 4096;

/// Windows [`VisualTileReader`] over GDI `PrintWindow` + WinRT `OcrEngine`.
#[derive(Default)]
pub struct WinVisualTileReader {
    cache: VisualCache,
}

impl VisualTileReader for WinVisualTileReader {
    fn screen_capture_permitted(&self) -> bool {
        true
    }

    fn clear_cache(&self, pid: Option<u32>) {
        self.cache.clear(pid);
    }

    fn inspect_tiles(&self, pid: u32, queries: &[VisualTileQuery]) -> Result<VisualInspectOutcome> {
        self.cache.inspect_with(
            self.screen_capture_permitted(),
            pid,
            queries,
            capture_and_inspect,
        )
    }
}

fn capture_and_inspect(
    cache: &VisualCache,
    pid: u32,
    queries: &[VisualTileQuery],
    now: Instant,
    epoch: u64,
) -> std::result::Result<Vec<VisualTileResult>, CaptureAbort> {
    let (hwnd, window_frame) = find_window(pid, queries).ok_or(CaptureAbort::Failed)?;
    let (rgba, img_w, img_h) =
        capture_window_rgba(hwnd, window_frame).ok_or(CaptureAbort::Failed)?;
    // Initialize COM once for WinRT OCR calls on this worker thread (if needed).
    let _com = crate::Com::new().ok();
    let mut engine: Option<Option<OcrEngine>> = None;
    cache.inspect_rgba_frame(
        pid,
        queries,
        now,
        epoch,
        window_frame,
        &rgba,
        img_w,
        img_h,
        |crop_rgba, cw, ch| {
            let eng =
                engine.get_or_insert_with(|| OcrEngine::TryCreateFromUserProfileLanguages().ok());
            eng.as_ref()
                .and_then(|e| recognize_name_winrt(e, crop_rgba, cw, ch))
        },
    )
}

struct EnumState {
    pid: u32,
    windows: Vec<(HWND, AxRect)>,
}

unsafe extern "system" fn collect_window(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let state = unsafe { &mut *(lparam.0 as *mut EnumState) };
    let mut owner = 0u32;
    let _ = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut owner)) };
    if owner != state.pid {
        return BOOL(1);
    }
    if !unsafe { IsWindowVisible(hwnd) }.as_bool()
        || unsafe { IsIconic(hwnd) }.as_bool()
        || unsafe { IsHungAppWindow(hwnd) }.as_bool()
    {
        return BOOL(1);
    }
    // Skip DWM-cloaked windows (e.g. windows on another virtual desktop or
    // suspended UWP frames) so we never capture an off-screen window.
    let mut cloaked = 0u32;
    let cloak_res = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&mut cloaked as *mut u32).cast::<c_void>(),
            size_of::<u32>() as u32,
        )
    };
    if cloak_res.is_ok() && cloaked != 0 {
        return BOOL(1);
    }
    let mut rect = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut rect) }.is_ok() {
        let ax = AxRect {
            x: f64::from(rect.left),
            y: f64::from(rect.top),
            width: f64::from(rect.right) - f64::from(rect.left),
            height: f64::from(rect.bottom) - f64::from(rect.top),
        };
        state.windows.push((hwnd, ax));
    }
    BOOL(1)
}

fn find_window(pid: u32, queries: &[VisualTileQuery]) -> Option<(HWND, AxRect)> {
    let mut state = EnumState {
        pid,
        windows: Vec::new(),
    };
    let _ = unsafe {
        EnumWindows(
            Some(collect_window),
            LPARAM((&mut state as *mut EnumState) as isize),
        )
    };
    select_unambiguous_window(state.windows, queries)
}

struct GdiCaptureGuard {
    screen_dc: HDC,
    mem_dc: HDC,
    bitmap: HBITMAP,
    prev: HGDIOBJ,
}

impl Drop for GdiCaptureGuard {
    fn drop(&mut self) {
        unsafe {
            if !self.prev.is_invalid() && !self.mem_dc.0.is_null() {
                let _ = SelectObject(self.mem_dc, self.prev);
            }
            if !self.bitmap.0.is_null() {
                let _ = DeleteObject(HGDIOBJ(self.bitmap.0));
            }
            if !self.mem_dc.0.is_null() {
                let _ = DeleteDC(self.mem_dc);
            }
            if !self.screen_dc.0.is_null() {
                let _ = ReleaseDC(None, self.screen_dc);
            }
        }
    }
}

/// Captures `hwnd` once into a tightly packed top-down RGBA8 buffer in memory.
fn capture_window_rgba(hwnd: HWND, window_frame: AxRect) -> Option<(Vec<u8>, usize, usize)> {
    let width = window_frame.width.round() as i32;
    let height = window_frame.height.round() as i32;
    if width <= 0 || height <= 0 || width > MAX_CAPTURE_DIM || height > MAX_CAPTURE_DIM {
        return None;
    }
    let screen_dc = unsafe { GetDC(None) };
    if screen_dc.0.is_null() {
        return None;
    }
    let mem_dc = unsafe { CreateCompatibleDC(Some(screen_dc)) };
    if mem_dc.0.is_null() {
        unsafe {
            let _ = ReleaseDC(None, screen_dc);
        }
        return None;
    }
    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            // Negative height creates a top-down DIB matching screen Y order.
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits: *mut c_void = std::ptr::null_mut();
    let bitmap =
        match unsafe { CreateDIBSection(Some(mem_dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) } {
            Ok(bmp) if !bmp.0.is_null() && !bits.is_null() => bmp,
            _ => {
                unsafe {
                    let _ = DeleteDC(mem_dc);
                    let _ = ReleaseDC(None, screen_dc);
                }
                return None;
            }
        };
    let prev = unsafe { SelectObject(mem_dc, HGDIOBJ(bitmap.0)) };
    let _guard = GdiCaptureGuard {
        screen_dc,
        mem_dc,
        bitmap,
        prev,
    };
    if prev.is_invalid() {
        return None;
    }

    let ok = unsafe { PrintWindow(hwnd, mem_dc, PRINT_WINDOW_FLAGS(PW_RENDERFULLCONTENT)) };
    if !ok.as_bool() {
        return None;
    }
    // Synchronize GDI drawing before reading DIB section memory directly.
    let _ = unsafe { GdiFlush() };

    let w = width as usize;
    let h = height as usize;
    let pixel_count = w.checked_mul(h)?;
    let byte_len = pixel_count.checked_mul(4)?;
    // SAFETY: `CreateDIBSection` allocated `w * h * 4` bytes of 32-bit BGRA
    // pixel storage valid while `bitmap` is alive (owned by `_guard`).
    let bgra = unsafe { std::slice::from_raw_parts(bits.cast::<u8>(), byte_len) };
    let mut rgba = vec![0u8; byte_len];
    for (src, dst) in bgra
        .as_chunks::<4>()
        .0
        .iter()
        .zip(rgba.as_chunks_mut::<4>().0.iter_mut())
    {
        dst[0] = src[2];
        dst[1] = src[1];
        dst[2] = src[0];
        dst[3] = 255;
    }
    Some((rgba, w, h))
}

/// Runs local Windows WinRT `OcrEngine` on an in-memory RGBA8 nameplate crop
/// and returns the leftmost valid text line.
fn recognize_name_winrt(
    engine: &OcrEngine,
    rgba: &[u8],
    width: usize,
    height: usize,
) -> Option<String> {
    let expected = width.checked_mul(height)?.checked_mul(4)?;
    if width < 4 || height < 4 || rgba.len() < expected {
        return None;
    }
    let w_i32 = i32::try_from(width).ok()?;
    let h_i32 = i32::try_from(height).ok()?;
    let mut bgra = vec![0u8; expected];
    for (src, dst) in rgba[..expected]
        .as_chunks::<4>()
        .0
        .iter()
        .zip(bgra.as_chunks_mut::<4>().0.iter_mut())
    {
        dst[0] = src[2];
        dst[1] = src[1];
        dst[2] = src[0];
        dst[3] = src[3];
    }
    let buffer = CryptographicBuffer::CreateFromByteArray(&bgra).ok()?;
    let bitmap =
        SoftwareBitmap::CreateCopyFromBuffer(&buffer, BitmapPixelFormat::Bgra8, w_i32, h_i32)
            .ok()?;
    let result = engine.RecognizeAsync(&bitmap).ok()?.join().ok()?;
    let lines = result.Lines().ok()?;
    let mut best: Option<(f32, String)> = None;
    for line in lines {
        let Ok(text) = line.Text() else { continue };
        let Some(clean) = accept_ocr_candidate(&text.to_string()) else {
            continue;
        };
        let min_x = line
            .Words()
            .ok()
            .and_then(|words| {
                words
                    .into_iter()
                    .filter_map(|w| w.BoundingRect().ok().map(|r| r.X))
                    .reduce(f32::min)
            })
            .unwrap_or(f32::MAX);
        if best.as_ref().is_none_or(|(x, _)| min_x < *x) {
            best = Some((min_x, clean));
        }
    }
    best.map(|(_, s)| s)
}
