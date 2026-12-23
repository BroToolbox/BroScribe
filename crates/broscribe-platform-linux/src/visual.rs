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
    CaptureAbort, LINUX_OCR_MODEL_ID, PixelRect, VisualCache, accept_ocr_candidate, crop_rows,
    detect_speaking_badge, select_unambiguous_window,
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
/// relative file paths). The marker names them by the registry's `detection`
/// and `recognition` parameters. One it does not name, as in an older install,
/// is found by its file name. Both are never the same file.
fn resolve_verified_onnx_pair(dir: &Path, marker_path: &Path) -> Option<(PathBuf, PathBuf)> {
    let raw = std::fs::read_to_string(marker_path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&raw).ok()?;
    if value.get("id").and_then(serde_json::Value::as_str) != Some(LINUX_OCR_MODEL_ID) {
        return None;
    }
    let files: Vec<&str> = value
        .get("files")?
        .as_array()?
        .iter()
        .filter_map(|entry| entry.get("path")?.as_str())
        .filter(|rel| {
            !(rel.starts_with('/') || rel.contains("..") || rel.contains('\\'))
                && rel.ends_with(".onnx")
                && dir.join(rel).is_file()
        })
        .collect();
    let named = |role: &str| value["params"][role].as_str();
    let guess = |part: &str, other: Option<&str>| {
        let mut files = files.iter().copied();
        files.find(|rel| Some(*rel) != other && rel.to_ascii_lowercase().contains(part))
    };
    let rec = named("recognition");
    let det = named("detection").or_else(|| guess("det", rec))?;
    let rec = rec.or_else(|| guess("rec", Some(det)))?;
    (det != rec && files.contains(&det) && files.contains(&rec))
        .then(|| (dir.join(det), dir.join(rec)))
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
    let image =
        capture_x11_window(&conn, screen_num, window, window_frame).ok_or(CaptureAbort::Failed)?;
    cache.inspect_frame(
        pid,
        queries,
        now,
        epoch,
        window_frame,
        (image.width, image.height),
        |rect| image.crop_rgba(rect),
        |(rgba, w, h)| detect_speaking_badge(rgba, *w, *h),
        |(rgba, w, h)| reader.recognize_name(rgba, *w, *h),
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
) -> Option<X11Image> {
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
    let masks = visual_masks(conn, screen_num, reply.visual).unwrap_or((
        0x00FF_0000,
        0x0000_FF00,
        0x0000_00FF,
    ));
    let msb_first = conn.setup().image_byte_order == ImageOrder::MSB_FIRST;
    X11Image::new(reply.data, usize::from(w), usize::from(h), masks, msb_first)
}

/// One captured window: a 32-bpp X11 `Z_PIXMAP` as the server sent it, with
/// its row stride and byte order.
struct X11Image {
    data: Vec<u8>,
    stride: usize,
    width: usize,
    height: usize,
    masks: (u32, u32, u32),
    msb_first: bool,
}

impl X11Image {
    /// Refuses any other pixel size rather than shearing scanlines.
    fn new(
        data: Vec<u8>,
        width: usize,
        height: usize,
        masks: (u32, u32, u32),
        msb_first: bool,
    ) -> Option<Self> {
        if width == 0 || height == 0 || !data.len().is_multiple_of(height) {
            return None;
        }
        let stride = data.len() / height;
        (stride >= width.checked_mul(4)?).then_some(Self {
            data,
            stride,
            width,
            height,
            masks,
            msb_first,
        })
    }

    fn crop_rgba(&self, rect: PixelRect) -> Option<(Vec<u8>, usize, usize)> {
        let mut pixels = crop_rows(&self.data, self.stride, rect)?;
        for px in pixels.as_chunks_mut::<4>().0 {
            let value = if self.msb_first {
                u32::from_be_bytes(*px)
            } else {
                u32::from_le_bytes(*px)
            };
            *px = [
                extract_channel(value, self.masks.0),
                extract_channel(value, self.masks.1),
                extract_channel(value, self.masks.2),
                255,
            ];
        }
        Some((pixels, rect.2, rect.3))
    }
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
    fn x11_crops_respect_stride_masks_and_byte_order() {
        let masks = (0x00FF_0000, 0x0000_FF00, 0x0000_00FF);
        // Two rows of 2 pixels, each with 4 trailing pad bytes; the crop is
        // the right-hand column.
        let rows = [[0u32, 0x00AA_C8FD, 0], [0, 0x0011_2233, 0]];
        for msb_first in [false, true] {
            let raw: Vec<u8> = rows
                .iter()
                .flatten()
                .flat_map(|px| {
                    if msb_first {
                        px.to_be_bytes()
                    } else {
                        px.to_le_bytes()
                    }
                })
                .collect();
            let image = X11Image::new(raw, 2, 2, masks, msb_first).unwrap();
            let (rgba, w, h) = image.crop_rgba((1, 0, 1, 2)).unwrap();
            assert_eq!((w, h), (1, 2));
            assert_eq!(rgba, [0xAA, 0xC8, 0xFD, 255, 0x11, 0x22, 0x33, 255]);
        }
        // 16 bits per pixel.
        assert!(X11Image::new(vec![0; 8], 2, 2, masks, false).is_none());
    }

    #[test]
    fn verified_ocr_models_validate_id_and_resolve_paths_from_marker() {
        let tmp = tempfile::tempdir().unwrap();
        let reader = LinuxVisualTileReader::new(tmp.path().to_path_buf());
        assert!(reader.verified_ocr_models().is_none());

        let dir = tmp.path().join(LINUX_OCR_MODEL_ID);
        std::fs::create_dir_all(&dir).unwrap();
        // Empty marker fails closed.
        std::fs::write(dir.join(VERIFIED_MARKER), b"{}").unwrap();
        assert!(reader.verified_ocr_models().is_none());

        for (det, rec, params, expected) in [
            // An older marker without roles: by name, never one file twice.
            ("custom-det.onnx", "custom-rec.onnx", "", true),
            ("recording-det.onnx", "recording-rec.onnx", "", true),
            // The registry's own names decide, whatever the files are called.
            (
                "custom-rec.onnx",
                "custom-det.onnx",
                r#","params":{"detection":"custom-rec.onnx","recognition":"custom-det.onnx"}"#,
                true,
            ),
            // With one role named, only the other is found by name.
            (
                "recording-layout.onnx",
                "text-rec.onnx",
                r#","params":{"detection":"recording-layout.onnx"}"#,
                true,
            ),
            (
                "text-det.onnx",
                "reader.onnx",
                r#","params":{"recognition":"reader.onnx"}"#,
                true,
            ),
            // One file for both roles, or one that is not verified.
            (
                "custom-det.onnx",
                "custom-rec.onnx",
                r#","params":{"detection":"custom-det.onnx","recognition":"custom-det.onnx"}"#,
                false,
            ),
            (
                "custom-det.onnx",
                "custom-rec.onnx",
                r#","params":{"detection":"custom-det.onnx","recognition":"other.onnx"}"#,
                false,
            ),
        ] {
            for file in [det, rec] {
                std::fs::write(dir.join(file), b"synthetic").unwrap();
            }
            std::fs::write(
                dir.join(VERIFIED_MARKER),
                format!(
                    r#"{{"id":"ocrs-latin","sources":[],"files":[{{"path":"{det}"}},{{"path":"{rec}"}}]{params}}}"#
                ),
            )
            .unwrap();
            let found = reader.verified_ocr_models().map(|(_, det, rec)| (det, rec));
            let pair = (dir.join(det), dir.join(rec));
            assert_eq!(found, expected.then_some(pair), "{det} {rec} {params}");
        }
    }
}
