//! Optional, non-prompting visual/OCR fallback for meeting-app tiles on Linux
//! (design §9).
//!
//! Captures the single matching on-screen X11 window once per cycle in memory
//! via `x11rb` (`GetImage`) only when an X11 compositing manager owns
//! `_NET_WM_CM_S<screen>` (failing closed on non-composited X11 so obscured
//! windows on uncomposited servers are not captured), crops badge and
//! nameplate regions purely in memory, detects animated speaking badges, and
//! runs local pure-Rust `ocrs` OCR on unnamed tile nameplates when the user
//! has installed a verified `ocrs-latin` model under `<data_dir>/models/`.
//!
//! On Wayland or headless sessions without an X11 desktop, fails closed without
//! prompting (`screen_capture_permitted() == false`). Never writes images to
//! disk, never downloads models implicitly, and never sends pixels over the
//! network.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Instant, SystemTime};

use broscribe_platform::visual::{
    CaptureAbort, LINUX_OCR_MODEL_ID, VisualCache, accept_ocr_candidate, select_unambiguous_window,
};
use broscribe_platform::{
    AxRect, Result, VisualInspectOutcome, VisualTileQuery, VisualTileReader, VisualTileResult,
};
use ocrs::{ImageSource, OcrEngine, OcrEngineParams};
use rten::Model;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ConnectionExt, ImageFormat, ImageOrder, MapState, Visualid, Window,
};

use crate::desktop::LinuxWindowInspector;

const VERIFIED_MARKER: &str = ".verified";
/// Maximum window bitmap dimension accepted for in-memory capture.
const MAX_CAPTURE_DIM: u16 = 4096;

#[derive(Default)]
struct OcrCache {
    /// Modification time of `.verified` when `engine` or `load_failed` was
    /// recorded, so installing, replacing, or removing the model invalidates
    /// the cached engine immediately without retrying corrupt files every poll.
    marker_mtime: Option<SystemTime>,
    engine: Option<OcrEngine>,
    load_failed: bool,
}

/// Linux [`VisualTileReader`] over composited X11 `GetImage` + optional local
/// `ocrs`.
pub struct LinuxVisualTileReader {
    models_dir: PathBuf,
    cache: VisualCache,
    ocr: Mutex<OcrCache>,
}

impl LinuxVisualTileReader {
    pub fn new(models_dir: PathBuf) -> Self {
        Self {
            models_dir,
            cache: VisualCache::default(),
            ocr: Mutex::new(OcrCache::default()),
        }
    }

    fn verified_ocr_models(&self) -> Option<(SystemTime, PathBuf, PathBuf)> {
        let dir = self.models_dir.join(LINUX_OCR_MODEL_ID);
        let marker_path = dir.join(VERIFIED_MARKER);
        let mtime = std::fs::metadata(&marker_path).ok()?.modified().ok()?;
        let (det, rec) = resolve_verified_onnx_pair(&dir, &marker_path)?;
        Some((mtime, det, rec))
    }

    fn recognize_name(&self, rgba: &[u8], width: usize, height: usize) -> Option<String> {
        let Some((mtime, det_path, rec_path)) = self.verified_ocr_models() else {
            // Model was removed or is unverified: drop any previously loaded engine.
            let mut guard = self
                .ocr
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *guard = OcrCache::default();
            return None;
        };
        let mut guard = self
            .ocr
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.marker_mtime != Some(mtime) {
            guard.marker_mtime = Some(mtime);
            guard.engine = load_ocr_engine(&det_path, &rec_path);
            guard.load_failed = guard.engine.is_none();
        } else if guard.load_failed {
            return None;
        }
        let engine = guard.engine.as_ref()?;
        recognize_name_ocrs(engine, rgba, width, height)
    }
}

impl VisualTileReader for LinuxVisualTileReader {
    fn screen_capture_permitted(&self) -> bool {
        // Silent in-memory window capture is available only on X11; Wayland
        // requires an explicit desktop portal prompt and fails closed here.
        LinuxWindowInspector::titles_available()
    }

    fn clear_cache(&self, pid: Option<u32>) {
        self.cache.clear(pid);
    }

    fn inspect_tiles(&self, pid: u32, queries: &[VisualTileQuery]) -> Result<VisualInspectOutcome> {
        self.cache.inspect_with(
            self.screen_capture_permitted(),
            pid,
            queries,
            |cache, pid, queries, now, epoch| {
                capture_and_inspect(self, cache, pid, queries, now, epoch)
            },
        )
    }
}

/// Resolves the detection and recognition `.onnx` files listed in `.verified`
/// (ensuring the marker matches `LINUX_OCR_MODEL_ID` and contains valid
/// relative file paths so registry overrides work without hardcoding filenames).
fn resolve_verified_onnx_pair(dir: &Path, marker_path: &Path) -> Option<(PathBuf, PathBuf)> {
    let raw = std::fs::read_to_string(marker_path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&raw).ok()?;
    if value.get("id").and_then(serde_json::Value::as_str) != Some(LINUX_OCR_MODEL_ID) {
        return None;
    }
    let files = value.get("files")?.as_array()?;
    let mut det: Option<PathBuf> = None;
    let mut rec: Option<PathBuf> = None;
    for entry in files {
        let Some(rel) = entry.get("path").and_then(serde_json::Value::as_str) else {
            continue;
        };
        if rel.is_empty()
            || rel.starts_with('/')
            || rel.contains("..")
            || rel.contains('\\')
            || !rel.ends_with(".onnx")
        {
            continue;
        }
        let lower = rel.to_ascii_lowercase();
        let full = dir.join(rel);
        if !full.is_file() {
            continue;
        }
        if lower.contains("det") && det.is_none() {
            det = Some(full);
        } else if lower.contains("rec") && rec.is_none() {
            rec = Some(full);
        }
    }
    Some((det?, rec?))
}

fn load_ocr_engine(det_path: &Path, rec_path: &Path) -> Option<OcrEngine> {
    let detection_model = Model::load_file(det_path).ok()?;
    let recognition_model = Model::load_file(rec_path).ok()?;
    OcrEngine::new(OcrEngineParams {
        detection_model: Some(detection_model),
        recognition_model: Some(recognition_model),
        ..Default::default()
    })
    .ok()
}

fn recognize_name_ocrs(
    engine: &OcrEngine,
    rgba: &[u8],
    width: usize,
    height: usize,
) -> Option<String> {
    let expected = width.checked_mul(height)?.checked_mul(4)?;
    if width < 4 || height < 4 || rgba.len() < expected {
        return None;
    }
    let w_u32 = u32::try_from(width).ok()?;
    let h_u32 = u32::try_from(height).ok()?;
    let mut rgb = Vec::with_capacity(width.checked_mul(height)?.checked_mul(3)?);
    for px in rgba[..expected].as_chunks::<4>().0 {
        rgb.push(px[0]);
        rgb.push(px[1]);
        rgb.push(px[2]);
    }
    let source = ImageSource::from_bytes(&rgb, (w_u32, h_u32)).ok()?;
    let input = engine.prepare_input(source).ok()?;
    let text = engine.get_text(&input).ok()?;
    text.lines().find_map(accept_ocr_candidate)
}

fn capture_and_inspect(
    reader: &LinuxVisualTileReader,
    cache: &VisualCache,
    pid: u32,
    queries: &[VisualTileQuery],
    now: Instant,
    epoch: u64,
) -> std::result::Result<Vec<VisualTileResult>, CaptureAbort> {
    let (conn, screen_num) = x11rb::connect(None).map_err(|_| CaptureAbort::Failed)?;
    if !has_compositing_manager(&conn, screen_num) {
        // Without an X11 compositing manager, obscured regions of a window can
        // return another application's pixels via GetImage. Fail closed.
        return Err(CaptureAbort::Failed);
    }
    let (window, window_frame) =
        find_x11_window(&conn, screen_num, pid, queries).ok_or(CaptureAbort::Failed)?;
    let (rgba, img_w, img_h) =
        capture_x11_window(&conn, screen_num, window, window_frame).ok_or(CaptureAbort::Failed)?;
    cache.inspect_rgba_frame(
        pid,
        queries,
        now,
        epoch,
        window_frame,
        &rgba,
        img_w,
        img_h,
        |crop_rgba, cw, ch| reader.recognize_name(crop_rgba, cw, ch),
    )
}

fn intern_atom<C: Connection>(conn: &C, name: &[u8]) -> Option<u32> {
    conn.intern_atom(false, name)
        .ok()?
        .reply()
        .ok()
        .map(|r| r.atom)
}

fn has_compositing_manager<C: Connection>(conn: &C, screen_num: usize) -> bool {
    let selection = format!("_NET_WM_CM_S{screen_num}");
    let Some(atom) = intern_atom(conn, selection.as_bytes()) else {
        return false;
    };
    conn.get_selection_owner(atom)
        .ok()
        .and_then(|c| c.reply().ok())
        .is_some_and(|r| r.owner != x11rb::NONE)
}

fn find_x11_window<C: Connection>(
    conn: &C,
    screen_num: usize,
    pid: u32,
    queries: &[VisualTileQuery],
) -> Option<(Window, AxRect)> {
    let root = conn.setup().roots.get(screen_num)?.root;
    // Pipeline the four atom lookups into a single X11 round trip.
    let clients_c = conn.intern_atom(false, b"_NET_CLIENT_LIST").ok()?;
    let pid_c = conn.intern_atom(false, b"_NET_WM_PID").ok()?;
    let state_c = conn.intern_atom(false, b"_NET_WM_STATE").ok()?;
    let hidden_c = conn.intern_atom(false, b"_NET_WM_STATE_HIDDEN").ok()?;
    let clients = clients_c.reply().ok()?.atom;
    let pid_atom = pid_c.reply().ok()?.atom;
    let state_atom = state_c.reply().ok()?.atom;
    let hidden_atom = hidden_c.reply().ok()?.atom;
    let list = conn
        .get_property(false, root, clients, AtomEnum::WINDOW, 0, 65536)
        .ok()?
        .reply()
        .ok()?;
    let win_ids: Vec<Window> = list.value32().into_iter().flatten().collect();
    // Pipeline all `_NET_WM_PID` queries into one round trip, then pipeline
    // attributes, state, geometry, and root-relative coordinates only for
    // windows owned by `pid` (preserving original client-list order).
    let pid_cookies: Vec<_> = win_ids
        .into_iter()
        .filter_map(|win| {
            conn.get_property(false, win, pid_atom, AtomEnum::CARDINAL, 0, 1)
                .ok()
                .map(|cookie| (win, cookie))
        })
        .collect();
    let mut matching_cookies = Vec::new();
    for (win, pid_cookie) in pid_cookies {
        let Some(owner) = pid_cookie
            .reply()
            .ok()
            .and_then(|r| r.value32().and_then(|mut v| v.next()))
        else {
            continue;
        };
        if owner != pid {
            continue;
        }
        let Ok(attrs_cookie) = conn.get_window_attributes(win) else {
            continue;
        };
        let state_cookie = conn
            .get_property(false, win, state_atom, AtomEnum::ATOM, 0, 64)
            .ok();
        let Ok(geom_cookie) = conn.get_geometry(win) else {
            continue;
        };
        let Ok(pos_cookie) = conn.translate_coordinates(win, root, 0, 0) else {
            continue;
        };
        matching_cookies.push((win, attrs_cookie, state_cookie, geom_cookie, pos_cookie));
    }
    let mut candidates = Vec::new();
    for (win, attrs_cookie, state_cookie, geom_cookie, pos_cookie) in matching_cookies {
        let Ok(attrs) = attrs_cookie.reply() else {
            continue;
        };
        if attrs.map_state != MapState::VIEWABLE {
            continue;
        }
        let is_hidden = state_cookie.and_then(|c| c.reply().ok()).is_some_and(|r| {
            r.value32()
                .into_iter()
                .flatten()
                .any(|atom| atom == hidden_atom)
        });
        if is_hidden {
            continue;
        }
        let Ok(geom) = geom_cookie.reply() else {
            continue;
        };
        let Ok(pos) = pos_cookie.reply() else {
            continue;
        };
        let rect = AxRect {
            x: f64::from(pos.dst_x),
            y: f64::from(pos.dst_y),
            width: f64::from(geom.width),
            height: f64::from(geom.height),
        };
        candidates.push((win, rect));
    }
    select_unambiguous_window(candidates, queries)
}

fn visual_masks<C: Connection>(
    conn: &C,
    screen_num: usize,
    visual_id: Visualid,
) -> Option<(u32, u32, u32)> {
    let screen = conn.setup().roots.get(screen_num)?;
    for depth in &screen.allowed_depths {
        for visual in &depth.visuals {
            if visual.visual_id == visual_id {
                return Some((visual.red_mask, visual.green_mask, visual.blue_mask));
            }
        }
    }
    None
}

fn extract_channel(pixel: u32, mask: u32) -> u8 {
    if mask == 0 {
        return 0;
    }
    let shift = mask.trailing_zeros();
    let max_val = mask >> shift;
    let raw = (pixel & mask) >> shift;
    if max_val == 255 {
        raw as u8
    } else {
        (u64::from(raw) * 255)
            .checked_div(u64::from(max_val))
            .unwrap_or(0) as u8
    }
}

fn capture_x11_window<C: Connection>(
    conn: &C,
    screen_num: usize,
    window: Window,
    window_frame: AxRect,
) -> Option<(Vec<u8>, usize, usize)> {
    let w_round = window_frame.width.round();
    let h_round = window_frame.height.round();
    if w_round <= 0.0
        || h_round <= 0.0
        || w_round > f64::from(MAX_CAPTURE_DIM)
        || h_round > f64::from(MAX_CAPTURE_DIM)
    {
        // Reject oversized windows rather than capturing a partial slice that
        // would misalign downstream tile crops.
        return None;
    }
    let w = w_round as u16;
    let h = h_round as u16;
    let reply = conn
        .get_image(ImageFormat::Z_PIXMAP, window, 0, 0, w, h, u32::MAX)
        .ok()?
        .reply()
        .ok()?;
    let (r_mask, g_mask, b_mask) = visual_masks(conn, screen_num, reply.visual).unwrap_or((
        0x00FF_0000,
        0x0000_FF00,
        0x0000_00FF,
    ));
    let msb_first = conn.setup().image_byte_order == ImageOrder::MSB_FIRST;
    decode_x11_pixmap(
        &reply.data,
        usize::from(w),
        usize::from(h),
        (r_mask, g_mask, b_mask),
        msb_first,
    )
}

/// Decodes a 32-bpp X11 `Z_PIXMAP` buffer (honouring row stride and server
/// byte order) into tightly packed RGBA8 pixels.
fn decode_x11_pixmap(
    data: &[u8],
    w: usize,
    h: usize,
    (r_mask, g_mask, b_mask): (u32, u32, u32),
    msb_first: bool,
) -> Option<(Vec<u8>, usize, usize)> {
    if w == 0 || h == 0 || !data.len().is_multiple_of(h) {
        return None;
    }
    let row_stride = data.len() / h;
    let row_bytes = w.checked_mul(4)?;
    // Support standard 32-bpp X11 Z_PIXMAP buffers (with optional row padding);
    // reject non-32-bpp formats cleanly rather than shearing scanlines.
    if row_stride < row_bytes {
        return None;
    }
    let mut rgba = vec![0u8; w.checked_mul(h)?.checked_mul(4)?];
    for row in 0..h {
        let src_row = &data[row * row_stride..row * row_stride + row_bytes];
        let dst_row = &mut rgba[row * row_bytes..(row + 1) * row_bytes];
        for (src, dst) in src_row
            .as_chunks::<4>()
            .0
            .iter()
            .zip(dst_row.as_chunks_mut::<4>().0.iter_mut())
        {
            let px = if msb_first {
                u32::from_be_bytes(*src)
            } else {
                u32::from_le_bytes(*src)
            };
            dst[0] = extract_channel(px, r_mask);
            dst[1] = extract_channel(px, g_mask);
            dst[2] = extract_channel(px, b_mask);
            dst[3] = 255;
        }
    }
    Some((rgba, w, h))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_channel_decodes_bgrx_and_rgbx_masks() {
        let px = 0x00AA_C8FDu32;
        assert_eq!(extract_channel(px, 0x00FF_0000), 0xAA);
        assert_eq!(extract_channel(px, 0x0000_FF00), 0xC8);
        assert_eq!(extract_channel(px, 0x0000_00FF), 0xFD);
    }

    #[test]
    fn decode_x11_pixmap_respects_stride_and_byte_order() {
        let masks = (0x00FF_0000, 0x0000_FF00, 0x0000_00FF);
        // 2x1 little-endian BGRX with 4 extra trailing pad bytes on the row.
        let mut raw = Vec::new();
        raw.extend_from_slice(&0x00AA_C8FDu32.to_le_bytes());
        raw.extend_from_slice(&0x0011_2233u32.to_le_bytes());
        raw.extend_from_slice(&[0u8; 4]);
        let (rgba, w, h) = decode_x11_pixmap(&raw, 2, 1, masks, false).unwrap();
        assert_eq!((w, h), (2, 1));
        assert_eq!(&rgba[..8], &[0xAA, 0xC8, 0xFD, 255, 0x11, 0x22, 0x33, 255]);
    }

    #[test]
    fn verified_ocr_models_validate_id_and_resolve_paths_from_marker() {
        let tmp = tempfile::tempdir().unwrap();
        let reader = LinuxVisualTileReader::new(tmp.path().to_path_buf());
        assert!(reader.verified_ocr_models().is_none());

        let dir = tmp.path().join(LINUX_OCR_MODEL_ID);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("custom-det.onnx"), b"det").unwrap();
        std::fs::write(dir.join("custom-rec.onnx"), b"rec").unwrap();
        // Empty marker fails closed.
        std::fs::write(dir.join(VERIFIED_MARKER), b"{}").unwrap();
        assert!(reader.verified_ocr_models().is_none());

        // Valid marker with custom filenames resolves both paths.
        std::fs::write(
            dir.join(VERIFIED_MARKER),
            r#"{"id":"ocrs-latin","sources":[],"files":[{"path":"custom-det.onnx","bytes":3,"sha256":"00"},{"path":"custom-rec.onnx","bytes":3,"sha256":"00"}]}"#,
        )
        .unwrap();
        let (_, det, rec) = reader.verified_ocr_models().unwrap();
        assert!(det.ends_with("custom-det.onnx"));
        assert!(rec.ends_with("custom-rec.onnx"));
    }
}
