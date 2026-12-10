//! Optional, non-prompting visual/OCR fallback for meeting-app tiles on macOS
//! (design §9).
//!
//! Only runs when Screen Recording is already granted
//! (`CGPreflightScreenCaptureAccess`); never prompts the user, never writes
//! images to disk or sends them over the network. Captures the matching window
//! once per cycle via ScreenCaptureKit (`SCScreenshotManager`), crops requested
//! tile regions in memory with `CGImage::with_image_in_rect`, inspects badge
//! pixels for animated speaking bars, and runs local Apple Vision OCR
//! (`VNRecognizeTextRequest`) on unnamed tile nameplates.

use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr::{self, NonNull};
use std::sync::{Mutex, mpsc};
use std::time::{Duration, Instant};

use block2::RcBlock;
use broscribe_platform::{
    AxRect, Result, VisualInspectOutcome, VisualTileQuery, VisualTileReader, VisualTileResult,
};
use objc2::encode::{Encode, Encoding};
use objc2::msg_send;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{AnyClass, AnyObject, Bool};
use objc2_core_foundation::{CFRetained, CGPoint, CGRect, CGSize};
use objc2_core_graphics::{
    CGBitmapContextCreate, CGColorSpace, CGContext, CGImage, CGImageAlphaInfo,
    CGImageByteOrderInfo, CGPreflightScreenCaptureAccess,
};
use objc2_foundation::{NSArray, NSDictionary, NSError, NSString};

#[link(name = "ScreenCaptureKit", kind = "framework")]
unsafe extern "C" {}

#[link(name = "Vision", kind = "framework")]
unsafe extern "C" {}

/// Minimum spacing between two ScreenCaptureKit window captures (~0.5 fps).
const MIN_CAPTURE_INTERVAL: Duration = Duration::from_millis(1800);
/// Minimum spacing between two Vision OCR invocations.
const MIN_OCR_INTERVAL: Duration = Duration::from_secs(1);
/// How long an OCR nameplate result is cached per scoped tile key.
const OCR_CACHE_TTL: Duration = Duration::from_secs(60);
/// Maximum cached tile entries before clearing.
const CACHE_CAP: usize = 64;
/// Backoff after consecutive capture failures.
const FAILURE_BACKOFF: Duration = Duration::from_secs(10);
/// Maximum consecutive failures before backing off.
const MAX_FAILURES: u32 = 3;
/// Timeout waiting for an asynchronous ScreenCaptureKit callback.
const CAPTURE_TIMEOUT: Duration = Duration::from_millis(1500);

/// Typed pointer wrapper with exact Objective-C `^{CGImage=}` encoding so
/// `objc2`'s debug-build signature verification passes for
/// `VNImageRequestHandler -initWithCGImage:options:`.
#[repr(transparent)]
#[derive(Clone, Copy)]
struct CGImagePtr(*const CGImage);

// SAFETY: `CGImageRef` is a C pointer to the opaque `CGImage` struct, whose
// Objective-C type encoding is `^{CGImage=}`.
unsafe impl Encode for CGImagePtr {
    const ENCODING: Encoding = Encoding::Pointer(&Encoding::Struct("CGImage", &[]));
}

/// Scoped cache key tying observations to one process, tile identifier, and
/// quantized screen-space geometry (4 pt grid) so reordered tiles or new
/// windows never inherit a stale participant name.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct TileCacheKey {
    pid: u32,
    tile_id: String,
    qx: i32,
    qy: i32,
    qw: i32,
    qh: i32,
}

impl TileCacheKey {
    fn of(pid: u32, query: &VisualTileQuery) -> Self {
        let q = |v: f64| (v / 4.0).round() as i32;
        Self {
            pid,
            tile_id: query.tile_id.clone(),
            qx: q(query.frame.x),
            qy: q(query.frame.y),
            qw: q(query.frame.width),
            qh: q(query.frame.height),
        }
    }
}

#[derive(Default)]
struct VisualState {
    last_capture: Option<Instant>,
    last_capture_ok: bool,
    last_ocr: Option<Instant>,
    cache_epoch: u64,
    ocr_cache: HashMap<TileCacheKey, (Instant, Option<String>)>,
    speaking_cache: HashMap<TileCacheKey, (Instant, bool)>,
    consecutive_failures: u32,
    backoff_until: Option<Instant>,
}

/// macOS [`VisualTileReader`] over ScreenCaptureKit + Apple Vision.
#[derive(Default)]
pub struct MacVisualTileReader {
    state: Mutex<VisualState>,
}

impl VisualTileReader for MacVisualTileReader {
    fn screen_capture_permitted(&self) -> bool {
        CGPreflightScreenCaptureAccess()
    }

    fn clear_cache(&self, pid: Option<u32>) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.cache_epoch = state.cache_epoch.wrapping_add(1);
        match pid {
            Some(target) => {
                state.ocr_cache.retain(|k, _| k.pid != target);
                state.speaking_cache.retain(|k, _| k.pid != target);
            }
            None => {
                state.ocr_cache.clear();
                state.speaking_cache.clear();
            }
        }
        state.last_capture = None;
        state.last_capture_ok = false;
    }

    fn inspect_tiles(&self, pid: u32, queries: &[VisualTileQuery]) -> Result<VisualInspectOutcome> {
        if !self.screen_capture_permitted() || queries.is_empty() {
            return Ok(VisualInspectOutcome::default());
        }
        let now = Instant::now();
        let epoch = {
            let state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.backoff_until.is_some_and(|until| now < until) {
                return Ok(VisualInspectOutcome::default());
            }
            if state
                .last_capture
                .is_some_and(|last| now.duration_since(last) < MIN_CAPTURE_INTERVAL)
            {
                // On rate-limited ticks, replay held speaking state (for the
                // capture throttle window) and fresh cached OCR names so
                // hysteresis never chops continuous visual speech and
                // `visual_fallback_active` stays sticky without flapping.
                let results = cached_throttle_results(&state, pid, queries, now);
                return Ok(VisualInspectOutcome {
                    captured: false,
                    active: state.last_capture_ok,
                    results,
                });
            }
            state.cache_epoch
        };

        let captured = capture_and_inspect(&self.state, pid, queries, now, epoch);
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.cache_epoch != epoch {
            // Session stopped/restarted while this capture was in flight.
            return Ok(VisualInspectOutcome::default());
        }
        state.last_capture = Some(Instant::now());
        match captured {
            Ok(results) => {
                state.last_capture_ok = true;
                state.consecutive_failures = 0;
                state.backoff_until = None;
                Ok(VisualInspectOutcome {
                    captured: true,
                    active: true,
                    results,
                })
            }
            Err(()) => {
                state.last_capture_ok = false;
                state.consecutive_failures = state.consecutive_failures.saturating_add(1);
                if state.consecutive_failures >= MAX_FAILURES {
                    state.backoff_until = Some(Instant::now() + FAILURE_BACKOFF);
                    state.consecutive_failures = 0;
                }
                Ok(VisualInspectOutcome::default())
            }
        }
    }
}

fn cached_throttle_results(
    state: &VisualState,
    pid: u32,
    queries: &[VisualTileQuery],
    now: Instant,
) -> Vec<VisualTileResult> {
    queries
        .iter()
        .filter_map(|q| {
            let key = TileCacheKey::of(pid, q);
            let speaking = q.needs_speaking
                && state.speaking_cache.get(&key).is_some_and(|(at, spk)| {
                    *spk && now.duration_since(*at) <= MIN_CAPTURE_INTERVAL
                });
            let ocr_name = if q.needs_name {
                state
                    .ocr_cache
                    .get(&key)
                    .and_then(|(at, name)| {
                        (now.duration_since(*at) <= OCR_CACHE_TTL).then(|| name.clone())
                    })
                    .flatten()
            } else {
                None
            };
            (speaking || ocr_name.is_some()).then(|| VisualTileResult {
                tile_id: q.tile_id.clone(),
                speaking,
                ocr_name,
            })
        })
        .collect()
}

/// Computes the standard speaking-badge region inside a tile in screen points.
pub fn badge_crop(tile: AxRect, explicit: Option<AxRect>) -> AxRect {
    if let Some(badge) = explicit.filter(AxRect::is_valid) {
        return AxRect {
            x: badge.x - 3.0,
            y: badge.y - 3.0,
            width: badge.width + 6.0,
            height: badge.height + 6.0,
        };
    }
    AxRect {
        x: (tile.max_x() - 38.0).max(tile.x),
        y: tile.y + 10.0,
        width: 28.0_f64.min(tile.width),
        height: 28.0_f64.min(tile.height),
    }
}

/// Computes the lower-left nameplate crop of a tile for Vision OCR.
pub fn nameplate_crop(tile: AxRect) -> AxRect {
    let height = (tile.height / 3.0).clamp(16.0, 44.0).min(tile.height);
    let width = (tile.width * 0.75).max(32.0).min(tile.width);
    AxRect {
        x: tile.x,
        y: (tile.max_y() - height).max(tile.y),
        width,
        height,
    }
}

/// Converts a screen-coordinate crop rect into window-local coordinates clipped
/// to `window_frame`. Returns `None` if the intersection is empty.
pub fn to_window_local(screen_crop: AxRect, window_frame: AxRect) -> Option<AxRect> {
    let x0 = screen_crop.x.max(window_frame.x);
    let y0 = screen_crop.y.max(window_frame.y);
    let x1 = screen_crop.max_x().min(window_frame.max_x());
    let y1 = screen_crop.max_y().min(window_frame.max_y());
    let width = x1 - x0;
    let height = y1 - y0;
    if width >= 4.0 && height >= 4.0 {
        Some(AxRect {
            x: x0 - window_frame.x,
            y: y0 - window_frame.y,
            width,
            height,
        })
    } else {
        None
    }
}

/// Crops `local_rect` (in window-local points) from a full-window `CGImage`.
fn crop_window_image(
    full_image: &CGImage,
    window_frame: AxRect,
    local_rect: AxRect,
) -> Option<CFRetained<CGImage>> {
    if !window_frame.is_valid() {
        return None;
    }
    let img_w = CGImage::width(Some(full_image)) as f64;
    let img_h = CGImage::height(Some(full_image)) as f64;
    if img_w <= 0.0 || img_h <= 0.0 {
        return None;
    }
    let sx = img_w / window_frame.width;
    let sy = img_h / window_frame.height;
    let px = (local_rect.x * sx).floor().clamp(0.0, img_w);
    let py = (local_rect.y * sy).floor().clamp(0.0, img_h);
    let pw = (local_rect.width * sx).ceil().min(img_w - px);
    let ph = (local_rect.height * sy).ceil().min(img_h - py);
    if pw < 4.0 || ph < 4.0 {
        return None;
    }
    let rect = CGRect::new(CGPoint::new(px, py), CGSize::new(pw, ph));
    CGImage::with_image_in_rect(Some(full_image), rect)
}

/// Pure-Rust speaking-badge pixel detector over tightly packed RGBA8 pixels.
///
/// Looks for a compact light-blue circular badge (such as Google Meet's
/// `#AAC8FD` audio pill) containing at least two dark-blue animated sound bars
/// with a tall central run (≥ 7 px). Returns `false` for solid fills, borders,
/// or flat backgrounds.
pub fn detect_speaking_badge(rgba: &[u8], width: usize, height: usize) -> bool {
    let Some(expected_len) = width.checked_mul(height).and_then(|n| n.checked_mul(4)) else {
        return false;
    };
    if width < 8 || height < 8 || rgba.len() < expected_len {
        return false;
    }
    let mut disc_pixels = 0usize;
    let mut min_x = width;
    let mut max_x = 0usize;
    let mut min_y = height;
    let mut max_y = 0usize;
    let mut border_hits = 0usize;

    let pixel_is_disc = |r: u8, g: u8, b: u8| -> bool {
        let dr = (r as i32 - 0xAA).abs();
        let dg = (g as i32 - 0xC8).abs();
        let db = (b as i32 - 0xFD).abs();
        dr + dg + db <= 69
    };

    let pixel_is_bar = |r: u8, g: u8, b: u8| -> bool {
        r <= 90 && g <= 120 && b <= 175 && (b as i32) >= (r as i32 + 50)
    };

    for y in 0..height {
        for x in 0..width {
            let off = (y * width + x) * 4;
            let (r, g, b, a) = (rgba[off], rgba[off + 1], rgba[off + 2], rgba[off + 3]);
            if a < 128 {
                continue;
            }
            if pixel_is_disc(r, g, b) {
                disc_pixels += 1;
                min_x = min_x.min(x);
                max_x = max_x.max(x);
                min_y = min_y.min(y);
                max_y = max_y.max(y);
                if x == 0 || y == 0 || x + 1 == width || y + 1 == height {
                    border_hits += 1;
                }
            }
        }
    }

    if disc_pixels == 0 || max_x <= min_x || max_y <= min_y {
        return false;
    }
    let blob_w = max_x - min_x + 1;
    let blob_h = max_y - min_y + 1;
    let diameter = width.min(height) as f64;
    if (blob_w as f64) < 0.45 * diameter || (blob_h as f64) < 0.45 * diameter {
        return false;
    }
    let box_area = (blob_w * blob_h) as f64;
    let expected_disc_area = std::f64::consts::FRAC_PI_4 * diameter * diameter;
    let box_fill = disc_pixels as f64 / box_area;
    let border_ratio = border_hits as f64 / disc_pixels as f64;
    if (disc_pixels as f64) < 0.25 * expected_disc_area || box_fill > 0.90 || border_ratio > 0.15 {
        return false;
    }

    let mut bar_columns = 0usize;
    let mut tallest_run = 0usize;
    for x in min_x..=max_x {
        let mut run = 0usize;
        let mut col_best = 0usize;
        for y in min_y..=max_y {
            let off = (y * width + x) * 4;
            let (r, g, b, a) = (rgba[off], rgba[off + 1], rgba[off + 2], rgba[off + 3]);
            if a >= 128 && pixel_is_bar(r, g, b) {
                run += 1;
                col_best = col_best.max(run);
            } else {
                run = 0;
            }
        }
        if col_best >= 3 {
            bar_columns += 1;
            tallest_run = tallest_run.max(col_best);
        }
    }
    bar_columns >= 2 && tallest_run >= 7
}

fn capture_and_inspect(
    state: &Mutex<VisualState>,
    pid: u32,
    queries: &[VisualTileQuery],
    now: Instant,
    epoch: u64,
) -> std::result::Result<Vec<VisualTileResult>, ()> {
    autoreleasepool(|_| {
        let (window, window_frame) = find_sc_window(pid, queries).ok_or(())?;
        // Capture the target window ONCE (single ScreenCaptureKit call), then
        // crop badge and nameplate regions cleanly in memory.
        let full_image = capture_window(&window, window_frame).ok_or(())?;
        let mut results = Vec::new();
        for query in queries {
            let key = TileCacheKey::of(pid, query);
            let mut speaking = false;
            if query.needs_speaking {
                let screen_badge = badge_crop(query.frame, query.badge_frame);
                if let Some(local) = to_window_local(screen_badge, window_frame)
                    && let Some(cropped) = crop_window_image(&full_image, window_frame, local)
                    && let Some((rgba, w, h)) = cgimage_to_rgba(&cropped)
                {
                    speaking = detect_speaking_badge(&rgba, w, h);
                }
                let mut guard = state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if guard.cache_epoch != epoch {
                    return Err(());
                }
                if guard.speaking_cache.len() >= CACHE_CAP {
                    guard.speaking_cache.clear();
                }
                guard
                    .speaking_cache
                    .insert(key.clone(), (Instant::now(), speaking));
            }

            let mut ocr_name = None;
            if query.needs_name {
                let cached = {
                    let guard = state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if guard.cache_epoch != epoch {
                        return Err(());
                    }
                    guard.ocr_cache.get(&key).and_then(|(at, name)| {
                        (now.duration_since(*at) <= OCR_CACHE_TTL).then(|| name.clone())
                    })
                };
                if let Some(name) = cached {
                    ocr_name = name;
                } else {
                    let allow_ocr = {
                        let guard = state
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        guard.last_ocr.is_none_or(|last| {
                            Instant::now().duration_since(last) >= MIN_OCR_INTERVAL
                        })
                    };
                    if allow_ocr
                        && let Some(local) =
                            to_window_local(nameplate_crop(query.frame), window_frame)
                        && let Some(cropped) = crop_window_image(&full_image, window_frame, local)
                    {
                        let recognized = recognize_name_vision(&cropped);
                        let mut guard = state
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        if guard.cache_epoch != epoch {
                            return Err(());
                        }
                        if guard.ocr_cache.len() >= CACHE_CAP {
                            guard.ocr_cache.clear();
                        }
                        let ts = Instant::now();
                        guard.last_ocr = Some(ts);
                        guard.ocr_cache.insert(key, (ts, recognized.clone()));
                        ocr_name = recognized;
                    }
                }
            }

            if speaking || ocr_name.is_some() {
                results.push(VisualTileResult {
                    tile_id: query.tile_id.clone(),
                    speaking,
                    ocr_name,
                });
            }
        }
        Ok(results)
    })
}

/// Transfer wrapper for an immutable `SCShareableContent` snapshot returned on
/// ScreenCaptureKit's internal completion queue.
struct SendObj(Retained<AnyObject>);
// SAFETY: `SCShareableContent` is an immutable snapshot whose properties are
// only read on the receiving thread after the completion block finishes.
unsafe impl Send for SendObj {}

/// Finds the on-screen `SCWindow` owned by `pid` that best overlaps `queries`.
fn find_sc_window(pid: u32, queries: &[VisualTileQuery]) -> Option<(Retained<AnyObject>, AxRect)> {
    let cls = AnyClass::get(c"SCShareableContent")?;
    let (tx, rx) = mpsc::sync_channel::<Option<SendObj>>(1);
    let block = RcBlock::new(move |content: *mut AnyObject, _err: *mut NSError| {
        // SAFETY: ScreenCaptureKit passes either NULL or a valid borrowed
        // `SCShareableContent` instance; retaining extends its lifetime safely.
        let retained = unsafe { Retained::retain(content) }.map(SendObj);
        let _ = tx.send(retained);
    });
    // SAFETY: `SCShareableContent` class method taking two BOOLs and a
    // completion handler block.
    unsafe {
        let _: () = msg_send![
            cls,
            getShareableContentExcludingDesktopWindows: Bool::YES,
            onScreenWindowsOnly: Bool::YES,
            completionHandler: &*block
        ];
    }
    let content = rx.recv_timeout(CAPTURE_TIMEOUT).ok()??.0;
    // SAFETY: `windows` returns an `NSArray<SCWindow>`.
    let windows: Retained<NSArray<AnyObject>> = unsafe { msg_send![&content, windows] };
    let target_pid = i32::try_from(pid).ok()?;

    let mut best: Option<(Retained<AnyObject>, AxRect, f64)> = None;
    let mut second_best = 0.0f64;
    for win in windows.iter() {
        // SAFETY: `owningApplication` returns `SCRunningApplication?`.
        let app: Option<Retained<AnyObject>> = unsafe { msg_send![&win, owningApplication] };
        let Some(app) = app else { continue };
        let win_pid: i32 = unsafe { msg_send![&app, processID] };
        if win_pid != target_pid {
            continue;
        }
        let layer: isize = unsafe { msg_send![&win, windowLayer] };
        if layer != 0 {
            continue;
        }
        let frame: CGRect = unsafe { msg_send![&win, frame] };
        let rect = AxRect {
            x: frame.origin.x,
            y: frame.origin.y,
            width: frame.size.width,
            height: frame.size.height,
        };
        if !rect.is_valid() || rect.width < 100.0 || rect.height < 100.0 {
            continue;
        }
        let overlap: f64 = queries
            .iter()
            .filter_map(|q| to_window_local(q.frame, rect))
            .map(|r| r.area())
            .sum();
        // Require positive overlap with at least one requested tile so we do
        // not capture an unrelated window of the same process.
        if overlap <= 0.0 {
            continue;
        }
        if let Some((_, _, prev)) = &best {
            if overlap > *prev {
                second_best = second_best.max(*prev);
                best = Some((win, rect, overlap));
            } else {
                second_best = second_best.max(overlap);
            }
        } else {
            best = Some((win, rect, overlap));
        }
    }
    // Skip capture when two on-screen windows of the same process tie on tile
    // overlap (e.g. two maximized browser windows) so we never OCR an unrelated
    // window.
    best.and_then(|(w, r, overlap)| (second_best < overlap * 0.9).then_some((w, r)))
}

/// Captures `sc_window` once via `SCScreenshotManager`, returning an in-memory
/// `CGImage` at 1× point resolution (cropped in memory per tile afterwards).
fn capture_window(sc_window: &AnyObject, window_frame: AxRect) -> Option<CFRetained<CGImage>> {
    let filter_cls = AnyClass::get(c"SCContentFilter")?;
    let cfg_cls = AnyClass::get(c"SCStreamConfiguration")?;
    let mgr_cls = AnyClass::get(c"SCScreenshotManager")?;

    // SAFETY: documented `SCContentFilter` initializer for a single window.
    let filter: Retained<AnyObject> = unsafe {
        let alloc: *mut AnyObject = msg_send![filter_cls, alloc];
        let raw: *mut AnyObject = msg_send![alloc, initWithDesktopIndependentWindow: sc_window];
        Retained::from_raw(raw)?
    };
    // SAFETY: default `SCStreamConfiguration` initializer and property setters.
    let cfg: Retained<AnyObject> = unsafe {
        let alloc: *mut AnyObject = msg_send![cfg_cls, alloc];
        let raw: *mut AnyObject = msg_send![alloc, init];
        let cfg = Retained::from_raw(raw)?;
        let w = window_frame.width.round().clamp(1.0, 4096.0) as usize;
        let h = window_frame.height.round().clamp(1.0, 4096.0) as usize;
        let _: () = msg_send![&cfg, setWidth: w];
        let _: () = msg_send![&cfg, setHeight: h];
        let _: () = msg_send![&cfg, setShowsCursor: Bool::NO];
        cfg
    };

    let (tx, rx) = mpsc::sync_channel::<Option<CFRetained<CGImage>>>(1);
    let block = RcBlock::new(move |img: *const c_void, _err: *mut NSError| {
        let retained = NonNull::new(img.cast::<CGImage>().cast_mut()).map(|p| {
            // SAFETY: callback passes a valid borrowed `CGImageRef`; retaining
            // creates an owned reference safe to send to the waiting thread.
            unsafe {
                let borrowed: &CGImage = p.as_ref();
                CFRetained::from(borrowed)
            }
        });
        let _ = tx.send(retained);
    });

    // SAFETY: macOS 14+ `SCScreenshotManager` class method.
    unsafe {
        let _: () = msg_send![
            mgr_cls,
            captureImageWithFilter: &*filter,
            configuration: &*cfg,
            completionHandler: &*block
        ];
    }
    rx.recv_timeout(CAPTURE_TIMEOUT).ok()?
}

/// Renders a `CGImage` into a tightly packed RGBA8 buffer in memory.
fn cgimage_to_rgba(image: &CGImage) -> Option<(Vec<u8>, usize, usize)> {
    let width = CGImage::width(Some(image));
    let height = CGImage::height(Some(image));
    if width == 0 || height == 0 || width > 4096 || height > 4096 {
        return None;
    }
    let bytes_per_row = width.checked_mul(4)?;
    let mut buf = vec![0u8; bytes_per_row.checked_mul(height)?];
    let space = CGColorSpace::new_device_rgb()?;
    let bitmap_info = CGImageByteOrderInfo::Order32Big.0 | CGImageAlphaInfo::PremultipliedLast.0;
    // SAFETY: `buf` is valid for `bytes_per_row * height` bytes for the
    // lifetime of the bitmap context, which is dropped before `buf` returns.
    let ctx = unsafe {
        CGBitmapContextCreate(
            buf.as_mut_ptr().cast::<c_void>(),
            width,
            height,
            8,
            bytes_per_row,
            Some(&space),
            bitmap_info,
        )
    }?;
    let rect = CGRect::new(
        CGPoint::new(0.0, 0.0),
        CGSize::new(width as f64, height as f64),
    );
    CGContext::draw_image(Some(&ctx), rect, Some(image));
    drop(ctx);
    Some((buf, width, height))
}

/// Runs local Apple Vision `VNRecognizeTextRequest` on an in-memory `CGImage`
/// nameplate crop and returns the leftmost high-confidence candidate.
fn recognize_name_vision(image: &CGImage) -> Option<String> {
    let req_cls = AnyClass::get(c"VNRecognizeTextRequest")?;
    let handler_cls = AnyClass::get(c"VNImageRequestHandler")?;

    // SAFETY: standard Apple Vision request configuration and synchronous run.
    unsafe {
        let req_alloc: *mut AnyObject = msg_send![req_cls, alloc];
        let req_raw: *mut AnyObject = msg_send![req_alloc, init];
        let request = Retained::from_raw(req_raw)?;
        // VNRequestTextRecognitionLevelAccurate == 0
        let _: () = msg_send![&request, setRecognitionLevel: 0_isize];
        let _: () = msg_send![&request, setUsesLanguageCorrection: Bool::NO];
        let _: () = msg_send![&request, setAutomaticallyDetectsLanguage: Bool::YES];

        let opts = NSDictionary::<NSString, AnyObject>::new();
        let handler_alloc: *mut AnyObject = msg_send![handler_cls, alloc];
        let img_ptr = CGImagePtr(ptr::from_ref(image));
        let handler_raw: *mut AnyObject = msg_send![
            handler_alloc,
            initWithCGImage: img_ptr,
            options: &*opts
        ];
        let handler = Retained::from_raw(handler_raw)?;

        let requests = NSArray::from_retained_slice(std::slice::from_ref(&request));
        let mut err: *mut NSError = ptr::null_mut();
        let ok: Bool = msg_send![&handler, performRequests: &*requests, error: &mut err];
        if !ok.as_bool() {
            return None;
        }
        let obs: Option<Retained<NSArray<AnyObject>>> = msg_send![&request, results];
        let obs = obs?;
        let mut best: Option<(f64, String)> = None;
        for item in obs.iter() {
            let box_rect: CGRect = msg_send![&item, boundingBox];
            let candidates: Retained<NSArray<AnyObject>> = msg_send![&item, topCandidates: 1_usize];
            let Some(top) = candidates.firstObject() else {
                continue;
            };
            let confidence: f32 = msg_send![&top, confidence];
            if confidence < 0.5 {
                continue;
            }
            let text: Retained<NSString> = msg_send![&top, string];
            let text = text.to_string();
            let trimmed = text.trim();
            let len = trimmed.chars().count();
            if !(2..=80).contains(&len) || !trimmed.chars().any(char::is_alphabetic) {
                continue;
            }
            if best.as_ref().is_none_or(|(x, _)| box_rect.origin.x < *x) {
                best = Some((box_rect.origin.x, trimmed.to_owned()));
            }
        }
        best.map(|(_, s)| s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paint_disc_with_bars(bars: bool) -> Vec<u8> {
        let (w, h) = (28usize, 28usize);
        let mut rgba = vec![0u8; w * h * 4];
        let (cx, cy, r) = (14.0f64, 14.0f64, 10.5f64);
        for y in 0..h {
            for x in 0..w {
                let dx = x as f64 - cx;
                let dy = y as f64 - cy;
                let off = (y * w + x) * 4;
                if dx * dx + dy * dy <= r * r {
                    rgba[off] = 0xAA;
                    rgba[off + 1] = 0xC8;
                    rgba[off + 2] = 0xFD;
                    rgba[off + 3] = 255;
                } else {
                    rgba[off] = 32;
                    rgba[off + 1] = 33;
                    rgba[off + 2] = 36;
                    rgba[off + 3] = 255;
                }
            }
        }
        if bars {
            for &x in &[11usize, 14, 17] {
                let y_range = if x == 14 { 9..=18 } else { 11..=16 };
                for y in y_range {
                    let off = (y * w + x) * 4;
                    rgba[off] = 30;
                    rgba[off + 1] = 60;
                    rgba[off + 2] = 140;
                    rgba[off + 3] = 255;
                }
            }
        }
        rgba
    }

    #[test]
    fn speaking_badge_detector_distinguishes_animated_bars_from_idle_disc() {
        let active = paint_disc_with_bars(true);
        let idle = paint_disc_with_bars(false);
        let blank = vec![0u8; 28 * 28 * 4];
        assert!(detect_speaking_badge(&active, 28, 28));
        assert!(!detect_speaking_badge(&idle, 28, 28));
        assert!(!detect_speaking_badge(&blank, 28, 28));
        // Overflow dimensions safely return false.
        assert!(!detect_speaking_badge(&blank, usize::MAX, 2));
    }

    #[test]
    fn cgimage_ptr_encoding_matches_vision_method_signature() {
        assert_eq!(CGImagePtr::ENCODING.to_string(), "^{CGImage=}");
    }

    #[test]
    fn crops_stay_inside_window_bounds() {
        let tile = AxRect {
            x: 100.0,
            y: 200.0,
            width: 300.0,
            height: 200.0,
        };
        let win = AxRect {
            x: 50.0,
            y: 100.0,
            width: 800.0,
            height: 600.0,
        };
        let badge = to_window_local(badge_crop(tile, None), win).unwrap();
        assert_eq!(badge.x, 312.0);
        assert_eq!(badge.y, 110.0);
        assert_eq!(badge.width, 28.0);
        assert_eq!(badge.height, 28.0);

        let name = to_window_local(nameplate_crop(tile), win).unwrap();
        assert_eq!(name.x, 50.0);
        assert_eq!(name.height, 44.0);
        assert_eq!(name.width, 225.0);
    }

    #[test]
    fn throttle_cache_holds_speaking_and_scopes_by_geometry_and_pid() {
        let mut state = VisualState::default();
        let q1 = VisualTileQuery {
            tile_id: "tile-0".into(),
            frame: AxRect {
                x: 10.0,
                y: 20.0,
                width: 200.0,
                height: 150.0,
            },
            badge_frame: None,
            needs_speaking: true,
            needs_name: true,
        };
        let q_moved = VisualTileQuery {
            frame: AxRect {
                x: 250.0,
                ..q1.frame
            },
            ..q1.clone()
        };
        let now = Instant::now();
        let key = TileCacheKey::of(42, &q1);
        state.speaking_cache.insert(key.clone(), (now, true));
        state
            .ocr_cache
            .insert(key, (now, Some("Ana Silva".to_owned())));

        // Same pid and position: held speaking + OCR name returned.
        let hit = cached_throttle_results(&state, 42, std::slice::from_ref(&q1), now);
        assert_eq!(hit.len(), 1);
        assert!(hit[0].speaking);
        assert_eq!(hit[0].ocr_name.as_deref(), Some("Ana Silva"));

        // Moved tile or different PID: never reuses stale occupant name.
        assert!(cached_throttle_results(&state, 42, &[q_moved], now).is_empty());
        assert!(cached_throttle_results(&state, 99, &[q1], now).is_empty());
    }
}
