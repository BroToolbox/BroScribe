//! Shared, pure-Rust core for optional in-memory visual/OCR tile fallback
//! across macOS, Windows, and Linux (design §9).
//!
//! Platform crates supply window enumeration, single-window in-memory capture,
//! and local OCR; this module owns the shared cache/throttle/backoff state
//! machine, epoch invalidation across session boundaries, unambiguous window
//! selection, tile cropping, speaking-badge pixel detection, and OCR candidate
//! filtering.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::{AxRect, Result, VisualInspectOutcome, VisualTileQuery, VisualTileResult};

/// Built-in model ID for optional Linux X11 meeting-tile OCR (`registry.toml`).
pub const LINUX_OCR_MODEL_ID: &str = "ocrs-latin";
/// Approximate download size of `ocrs-latin` before the model list loads.
pub const LINUX_OCR_MODEL_BYTES: u64 = 2_518_158 + 9_713_787;

/// Minimum spacing between two window captures (~0.5 fps).
pub const MIN_CAPTURE_INTERVAL: Duration = Duration::from_millis(1800);
/// Minimum spacing between two OCR invocations.
pub const MIN_OCR_INTERVAL: Duration = Duration::from_secs(1);
/// How long an OCR nameplate result is cached per scoped tile key.
pub const OCR_CACHE_TTL: Duration = Duration::from_secs(60);
/// Maximum cached tile entries before clearing.
pub const CACHE_CAP: usize = 64;
/// Backoff after consecutive capture failures.
pub const FAILURE_BACKOFF: Duration = Duration::from_secs(10);
/// Maximum consecutive failures before backing off.
pub const MAX_FAILURES: u32 = 3;

/// Reason an in-memory visual capture pass aborted before producing results.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureAbort {
    /// Window lookup or frame capture failed (counts toward failure backoff).
    Failed,
    /// Session stopped or restarted while the capture was in flight.
    Stale,
}

/// Scoped cache key tying observations to one process, tile identifier, and
/// quantized screen-space geometry (4 pt grid) so reordered tiles or new
/// windows never inherit a stale participant name.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TileCacheKey {
    pub pid: u32,
    pub tile_id: String,
    pub qx: i32,
    pub qy: i32,
    pub qw: i32,
    pub qh: i32,
}

impl TileCacheKey {
    pub fn of(pid: u32, query: &VisualTileQuery) -> Self {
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

/// Thread-safe throttle, failure-backoff, and epoch-scoped cache shared by all
/// native [`crate::VisualTileReader`] implementations.
#[derive(Default)]
pub struct VisualCache {
    state: Mutex<VisualState>,
}

impl VisualCache {
    /// Clears cached visual/OCR observations (for one `pid` or all processes)
    /// and advances the cache epoch so any in-flight capture is discarded.
    pub fn clear(&self, pid: Option<u32>) {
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
        state.last_ocr = None;
        state.consecutive_failures = 0;
        state.backoff_until = None;
    }

    /// Runs `capture_and_inspect` under rate-limiting, failure backoff, sticky
    /// `active` reporting on throttled ticks, and epoch invalidation.
    pub fn inspect_with<F>(
        &self,
        permitted: bool,
        pid: u32,
        queries: &[VisualTileQuery],
        capture_and_inspect: F,
    ) -> Result<VisualInspectOutcome>
    where
        F: FnOnce(
            &Self,
            u32,
            &[VisualTileQuery],
            Instant,
            u64,
        ) -> std::result::Result<Vec<VisualTileResult>, CaptureAbort>,
    {
        if !permitted || queries.is_empty() {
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
                let results = cached_throttle_results(&state, pid, queries, now);
                return Ok(VisualInspectOutcome {
                    captured: false,
                    active: state.last_capture_ok,
                    results,
                });
            }
            state.cache_epoch
        };

        let captured = capture_and_inspect(self, pid, queries, now, epoch);
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.cache_epoch != epoch {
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
            Err(CaptureAbort::Stale) => Ok(VisualInspectOutcome::default()),
            Err(CaptureAbort::Failed) => {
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

    /// Records a speaking observation for `key` if `epoch` is still current.
    /// Returns `false` if the session stopped/restarted while capturing.
    pub fn record_speaking(&self, epoch: u64, key: TileCacheKey, speaking: bool) -> bool {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.cache_epoch != epoch {
            return false;
        }
        if guard.speaking_cache.len() >= CACHE_CAP {
            guard.speaking_cache.clear();
        }
        guard.speaking_cache.insert(key, (Instant::now(), speaking));
        true
    }

    /// Checks for a fresh cached OCR entry for `key`.
    /// Returns `Err(())` when `epoch` is stale, `Ok(Some(cached))` on a fresh
    /// hit, and `Ok(None)` on a cache miss.
    pub fn cached_ocr(
        &self,
        epoch: u64,
        key: &TileCacheKey,
        now: Instant,
    ) -> std::result::Result<Option<Option<String>>, CaptureAbort> {
        let guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.cache_epoch != epoch {
            return Err(CaptureAbort::Stale);
        }
        Ok(guard.ocr_cache.get(key).and_then(|(at, name)| {
            (now.duration_since(*at) <= OCR_CACHE_TTL).then(|| name.clone())
        }))
    }

    /// Whether the OCR rate limit allows a fresh OCR invocation right now.
    pub fn allow_ocr(&self) -> bool {
        let guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .last_ocr
            .is_none_or(|last| Instant::now().duration_since(last) >= MIN_OCR_INTERVAL)
    }

    /// Records a fresh OCR observation for `key` if `epoch` is still current.
    /// Returns `false` if the session stopped/restarted while running OCR.
    pub fn record_ocr(&self, epoch: u64, key: TileCacheKey, recognized: Option<String>) -> bool {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.cache_epoch != epoch {
            return false;
        }
        if guard.ocr_cache.len() >= CACHE_CAP {
            guard.ocr_cache.clear();
        }
        let ts = Instant::now();
        guard.last_ocr = Some(ts);
        guard.ocr_cache.insert(key, (ts, recognized));
        true
    }

    /// Inspects all `queries` against a single captured tightly-packed RGBA8
    /// window image, cropping badge and nameplate regions purely in memory and
    /// invoking `recognize_ocr` only on uncached nameplate crops when rate
    /// limits allow.
    #[allow(clippy::too_many_arguments)]
    pub fn inspect_rgba_frame(
        &self,
        pid: u32,
        queries: &[VisualTileQuery],
        now: Instant,
        epoch: u64,
        window_frame: AxRect,
        rgba: &[u8],
        img_w: usize,
        img_h: usize,
        mut recognize_ocr: impl FnMut(&[u8], usize, usize) -> Option<String>,
    ) -> std::result::Result<Vec<VisualTileResult>, CaptureAbort> {
        let mut results = Vec::new();
        for query in queries {
            let key = TileCacheKey::of(pid, query);
            let mut speaking = false;
            if query.needs_speaking {
                let screen_badge = badge_crop(query.frame, query.badge_frame);
                if let Some(local) = to_window_local(screen_badge, window_frame)
                    && let Some((crop, cw, ch)) = crop_rgba(rgba, img_w, img_h, window_frame, local)
                {
                    speaking = detect_speaking_badge(&crop, cw, ch);
                }
                if !self.record_speaking(epoch, key.clone(), speaking) {
                    return Err(CaptureAbort::Stale);
                }
            }

            let mut ocr_name = None;
            if query.needs_name {
                if let Some(cached) = self.cached_ocr(epoch, &key, now)? {
                    ocr_name = cached;
                } else if self.allow_ocr()
                    && let Some(local) = to_window_local(nameplate_crop(query.frame), window_frame)
                    && let Some((crop, cw, ch)) = crop_rgba(rgba, img_w, img_h, window_frame, local)
                {
                    let recognized = recognize_ocr(&crop, cw, ch);
                    if !self.record_ocr(epoch, key, recognized.clone()) {
                        return Err(CaptureAbort::Stale);
                    }
                    ocr_name = recognized;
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

/// Computes the lower-left nameplate crop of a tile for local OCR.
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

/// Converts a window-local rect in logical points to clamped pixel coordinates
/// `(px, py, pw, ph)` inside an image of size `(img_w, img_h)`.
pub fn pixel_crop_bounds(
    window_frame: AxRect,
    local_rect: AxRect,
    img_w: usize,
    img_h: usize,
) -> Option<(usize, usize, usize, usize)> {
    if !window_frame.is_valid() || img_w == 0 || img_h == 0 {
        return None;
    }
    let fw = img_w as f64;
    let fh = img_h as f64;
    let sx = fw / window_frame.width;
    let sy = fh / window_frame.height;
    let px = (local_rect.x * sx).floor().clamp(0.0, fw) as usize;
    let py = (local_rect.y * sy).floor().clamp(0.0, fh) as usize;
    let pw = ((local_rect.width * sx).ceil() as usize).min(img_w.saturating_sub(px));
    let ph = ((local_rect.height * sy).ceil() as usize).min(img_h.saturating_sub(py));
    (pw >= 4 && ph >= 4).then_some((px, py, pw, ph))
}

/// Crops `local_rect` from a tightly packed RGBA8 window image purely in memory.
pub fn crop_rgba(
    full_rgba: &[u8],
    img_w: usize,
    img_h: usize,
    window_frame: AxRect,
    local_rect: AxRect,
) -> Option<(Vec<u8>, usize, usize)> {
    let expected = img_w.checked_mul(img_h)?.checked_mul(4)?;
    if full_rgba.len() < expected {
        return None;
    }
    let (px, py, pw, ph) = pixel_crop_bounds(window_frame, local_rect, img_w, img_h)?;
    let mut out = vec![0u8; pw.checked_mul(ph)?.checked_mul(4)?];
    let src_stride = img_w * 4;
    let dst_stride = pw * 4;
    for row in 0..ph {
        let src_off = (py + row) * src_stride + px * 4;
        let dst_off = row * dst_stride;
        out[dst_off..dst_off + dst_stride]
            .copy_from_slice(&full_rgba[src_off..src_off + dst_stride]);
    }
    Some((out, pw, ph))
}

/// Picks the single candidate window that unambiguously best overlaps `queries`.
///
/// Rejects windows smaller than 100×100 pt, windows with zero tile overlap, and
/// ambiguous ties where a second window of the same process achieves at least
/// 90% of the top overlap (e.g. two stacked maximized browser windows).
pub fn select_unambiguous_window<T>(
    candidates: impl IntoIterator<Item = (T, AxRect)>,
    queries: &[VisualTileQuery],
) -> Option<(T, AxRect)> {
    let mut best: Option<(T, AxRect, f64)> = None;
    let mut second_best = 0.0f64;
    for (win, rect) in candidates {
        if !rect.is_valid() || rect.width < 100.0 || rect.height < 100.0 {
            continue;
        }
        let overlap: f64 = queries
            .iter()
            .filter_map(|q| to_window_local(q.frame, rect))
            .map(|r| r.area())
            .sum();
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
    best.and_then(|(w, r, overlap)| (second_best < overlap * 0.9).then_some((w, r)))
}

/// Normalizes and validates one OCR text candidate for a tile nameplate.
pub fn accept_ocr_candidate(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let len = trimmed.chars().count();
    if (2..=80).contains(&len) && trimmed.chars().any(char::is_alphabetic) {
        Some(trimmed.to_owned())
    } else {
        None
    }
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
        assert!(!detect_speaking_badge(&blank, usize::MAX, 2));
    }

    #[test]
    fn crops_stay_inside_window_bounds_and_copy_rgba_pixels() {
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

        // Paint the badge at window-local (312, 110) in an 800x600 frame and
        // verify crop_rgba + detect_speaking_badge recover it intact.
        let mut frame = vec![0u8; 800 * 600 * 4];
        let disc = paint_disc_with_bars(true);
        for y in 0..28 {
            for x in 0..28 {
                let src = (y * 28 + x) * 4;
                let dst = ((110 + y) * 800 + (312 + x)) * 4;
                frame[dst..dst + 4].copy_from_slice(&disc[src..src + 4]);
            }
        }
        let (cropped, cw, ch) = crop_rgba(&frame, 800, 600, win, badge).unwrap();
        assert_eq!((cw, ch), (28, 28));
        assert!(detect_speaking_badge(&cropped, cw, ch));
    }

    #[test]
    fn select_unambiguous_window_rejects_stacked_ties() {
        let query = VisualTileQuery {
            tile_id: "tile-0".into(),
            frame: AxRect {
                x: 100.0,
                y: 100.0,
                width: 200.0,
                height: 150.0,
            },
            badge_frame: None,
            needs_speaking: true,
            needs_name: false,
        };
        let rect = AxRect {
            x: 0.0,
            y: 0.0,
            width: 1200.0,
            height: 800.0,
        };
        // Single match succeeds.
        let picked = select_unambiguous_window([(1u32, rect)], std::slice::from_ref(&query));
        assert_eq!(picked.map(|(id, _)| id), Some(1));
        // Two identical stacked windows tie -> fails closed.
        let tied = select_unambiguous_window([(1u32, rect), (2u32, rect)], &[query]);
        assert!(tied.is_none());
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

        let hit = cached_throttle_results(&state, 42, std::slice::from_ref(&q1), now);
        assert_eq!(hit.len(), 1);
        assert!(hit[0].speaking);
        assert_eq!(hit[0].ocr_name.as_deref(), Some("Ana Silva"));

        assert!(cached_throttle_results(&state, 42, &[q_moved], now).is_empty());
        assert!(cached_throttle_results(&state, 99, &[q1], now).is_empty());
    }

    #[test]
    fn visual_cache_keeps_active_sticky_across_throttled_ticks_and_clears_on_stop() {
        let cache = VisualCache::default();
        let q = VisualTileQuery {
            tile_id: "tile-0".into(),
            frame: AxRect {
                x: 0.0,
                y: 0.0,
                width: 200.0,
                height: 150.0,
            },
            badge_frame: None,
            needs_speaking: true,
            needs_name: false,
        };
        let first = cache
            .inspect_with(true, 7, std::slice::from_ref(&q), |c, pid, qs, _, epoch| {
                assert!(c.record_speaking(epoch, TileCacheKey::of(pid, &qs[0]), true));
                Ok(vec![VisualTileResult {
                    tile_id: qs[0].tile_id.clone(),
                    speaking: true,
                    ocr_name: None,
                }])
            })
            .unwrap();
        assert!(first.captured);
        assert!(first.active);
        assert_eq!(first.results.len(), 1);

        // Immediate second tick is throttled: captured=false, active=true, held speaking.
        let second = cache
            .inspect_with(true, 7, std::slice::from_ref(&q), |_, _, _, _, _| {
                panic!("throttled tick must not recapture");
            })
            .unwrap();
        assert!(!second.captured);
        assert!(second.active);
        assert_eq!(second.results.len(), 1);
        assert!(second.results[0].speaking);

        // Clearing resets epoch and active state.
        cache.clear(Some(7));
        let after_clear = cache
            .inspect_with(true, 7, std::slice::from_ref(&q), |_, _, _, _, _| {
                Err(CaptureAbort::Failed)
            })
            .unwrap();
        assert!(!after_clear.captured);
        assert!(!after_clear.active);
        assert!(after_clear.results.is_empty());
    }
}
