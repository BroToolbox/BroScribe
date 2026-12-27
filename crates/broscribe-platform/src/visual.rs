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
const MIN_CAPTURE_INTERVAL: Duration = Duration::from_millis(1800);
/// Minimum spacing between two OCR invocations.
const MIN_OCR_INTERVAL: Duration = Duration::from_secs(1);
/// How long an OCR nameplate result is cached per scoped tile key.
const OCR_CACHE_TTL: Duration = Duration::from_secs(60);
/// Maximum cached tile entries. It bounds how many unnamed tiles take turns
/// at OCR ([`VisualCache`]); no supported meeting app shows more than 49.
const CACHE_CAP: usize = 256;
/// Backoff after consecutive capture failures.
const FAILURE_BACKOFF: Duration = Duration::from_secs(10);
/// Maximum consecutive failures before backing off.
const MAX_FAILURES: u32 = 3;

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
    capture_in_flight: bool,
    last_capture: Option<Instant>,
    active_pid: Option<u32>,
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
        state.capture_in_flight = false;
        state.last_capture = None;
        state.active_pid = None;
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
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.backoff_until.is_some_and(|until| now < until) {
                return Ok(VisualInspectOutcome::default());
            }
            if state.capture_in_flight
                || state
                    .last_capture
                    .is_some_and(|last| now.duration_since(last) < MIN_CAPTURE_INTERVAL)
            {
                let results = cached_throttle_results(&state, pid, queries, now);
                return Ok(VisualInspectOutcome {
                    captured: false,
                    active: state.active_pid == Some(pid),
                    results,
                });
            }
            state.capture_in_flight = true;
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
        state.capture_in_flight = false;
        state.last_capture = Some(Instant::now());
        match captured {
            Ok(results) => {
                state.active_pid = Some(pid);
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
                state.active_pid = None;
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
    fn record_speaking(&self, epoch: u64, key: TileCacheKey, speaking: bool) -> bool {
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

    /// The fresh cached OCR name for `key`, if it had one; an error when
    /// `epoch` is stale.
    fn cached_ocr(
        &self,
        epoch: u64,
        key: &TileCacheKey,
        now: Instant,
    ) -> std::result::Result<Option<String>, CaptureAbort> {
        let guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.cache_epoch != epoch {
            return Err(CaptureAbort::Stale);
        }
        Ok(guard
            .ocr_cache
            .get(key)
            .filter(|(at, _)| now.duration_since(*at) <= OCR_CACHE_TTL)
            .and_then(|(_, name)| name.clone()))
    }

    /// The one of `tiles` whose turn it is to be read, when the rate limit
    /// allows it: one never read, else the one read longest ago. A name still
    /// fresh is not read again. In a call with more unnamed tiles than fit in
    /// [`OCR_CACHE_TTL`], every tile gets its turn, up to [`CACHE_CAP`] tiles.
    /// An error when `epoch` is stale: its frame is not read any more.
    fn next_ocr(
        &self,
        epoch: u64,
        tiles: impl Iterator<Item = TileCacheKey>,
        now: Instant,
    ) -> std::result::Result<Option<TileCacheKey>, CaptureAbort> {
        let guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.cache_epoch != epoch {
            return Err(CaptureAbort::Stale);
        }
        if guard
            .last_ocr
            .is_some_and(|last| now.duration_since(last) < MIN_OCR_INTERVAL)
        {
            return Ok(None);
        }
        let read_at = |key: &TileCacheKey| guard.ocr_cache.get(key).map(|(at, _)| *at);
        Ok(tiles
            .filter(|key| read_at(key).is_none_or(|at| now.duration_since(at) > OCR_CACHE_TTL))
            .min_by_key(read_at))
    }

    /// Records a fresh OCR observation for `key` if `epoch` is still current.
    /// Returns `false` if the session stopped/restarted while running OCR.
    fn record_ocr(&self, epoch: u64, key: TileCacheKey, recognized: Option<String>) -> bool {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.cache_epoch != epoch {
            return false;
        }
        // Only the oldest goes, so that the turns ([`Self::next_ocr`]) go on.
        if guard.ocr_cache.len() >= CACHE_CAP
            && let Some(oldest) = guard
                .ocr_cache
                .iter()
                .min_by_key(|(_, (at, _))| *at)
                .map(|(key, _)| key.clone())
        {
            guard.ocr_cache.remove(&oldest);
        }
        let ts = Instant::now();
        guard.last_ocr = Some(ts);
        guard.ocr_cache.insert(key, (ts, recognized));
        true
    }

    /// Inspects all `queries` against a single captured window image of
    /// `image_size` pixels, purely in memory. `crop` reads one region of it, so
    /// only badges and nameplates are ever converted; `recognize_ocr` runs on
    /// at most one nameplate.
    #[allow(clippy::too_many_arguments)]
    pub fn inspect_frame<C>(
        &self,
        pid: u32,
        queries: &[VisualTileQuery],
        now: Instant,
        epoch: u64,
        window_frame: AxRect,
        image_size: (usize, usize),
        crop: impl Fn(PixelRect) -> Option<C>,
        is_speaking: impl Fn(&C) -> bool,
        mut recognize_ocr: impl FnMut(&C) -> Option<String>,
    ) -> std::result::Result<Vec<VisualTileResult>, CaptureAbort> {
        let bounds = |screen: AxRect| {
            let local = to_window_local(screen, window_frame)?;
            pixel_crop_bounds(window_frame, local, image_size)
        };
        let mut next_ocr = self.next_ocr(
            epoch,
            queries
                .iter()
                .filter(|q| q.needs_name && bounds(nameplate_crop(q.frame)).is_some())
                .map(|q| TileCacheKey::of(pid, q)),
            now,
        )?;
        let mut results = Vec::new();
        for query in queries {
            let key = TileCacheKey::of(pid, query);
            let mut speaking = false;
            if query.needs_speaking {
                speaking = bounds(badge_crop(query.frame, query.badge_frame))
                    .and_then(&crop)
                    .is_some_and(|badge| is_speaking(&badge));
                if !self.record_speaking(epoch, key.clone(), speaking) {
                    return Err(CaptureAbort::Stale);
                }
            }

            let mut ocr_name = None;
            if query.needs_name {
                if next_ocr.take_if(|next| *next == key).is_some() {
                    ocr_name = bounds(nameplate_crop(query.frame))
                        .and_then(&crop)
                        .and_then(|nameplate| recognize_ocr(&nameplate));
                    if !self.record_ocr(epoch, key, ocr_name.clone()) {
                        return Err(CaptureAbort::Stale);
                    }
                } else {
                    ocr_name = self.cached_ocr(epoch, &key, now)?;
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
fn badge_crop(tile: AxRect, explicit: Option<AxRect>) -> AxRect {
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
fn nameplate_crop(tile: AxRect) -> AxRect {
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
fn to_window_local(screen_crop: AxRect, window_frame: AxRect) -> Option<AxRect> {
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

/// A region of a window image in pixels: `(x, y, width, height)`.
pub type PixelRect = (usize, usize, usize, usize);

/// Converts a window-local rect in logical points to clamped pixel coordinates
/// inside an image of size `(img_w, img_h)`.
fn pixel_crop_bounds(
    window_frame: AxRect,
    local_rect: AxRect,
    (img_w, img_h): (usize, usize),
) -> Option<PixelRect> {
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

/// Copies one region out of a 32-bit image whose rows are `stride` bytes.
pub fn crop_rows(image: &[u8], stride: usize, (x, y, w, h): PixelRect) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(w.checked_mul(h)?.checked_mul(4)?);
    for row in y..y + h {
        let start = row * stride + x * 4;
        out.extend_from_slice(image.get(start..start + w * 4)?);
    }
    Some(out)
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
        // verify that the pixel bounds, crop_rows and detect_speaking_badge
        // recover it intact.
        let mut frame = vec![0u8; 800 * 600 * 4];
        let disc = paint_disc_with_bars(true);
        for y in 0..28 {
            for x in 0..28 {
                let src = (y * 28 + x) * 4;
                let dst = ((110 + y) * 800 + (312 + x)) * 4;
                frame[dst..dst + 4].copy_from_slice(&disc[src..src + 4]);
            }
        }
        let bounds = pixel_crop_bounds(win, badge, (800, 600)).unwrap();
        assert_eq!(bounds, (312, 110, 28, 28));
        let cropped = crop_rows(&frame, 800 * 4, bounds).unwrap();
        assert!(detect_speaking_badge(&cropped, 28, 28));
        // A region past the image is refused, not read.
        assert!(crop_rows(&frame, 800 * 4, (0, 590, 28, 28)).is_none());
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

    /// 49 unnamed tiles read every two seconds: a name lasts 60 seconds, so
    /// the first tile is due again before the 32nd had its turn.
    #[test]
    fn every_unnamed_tile_gets_its_turn_at_ocr() {
        let cache = VisualCache::default();
        let tiles: Vec<TileCacheKey> = (0..49)
            .map(|n| TileCacheKey {
                pid: 7,
                tile_id: format!("tile-{n}"),
                qx: n,
                qy: 0,
                qw: 50,
                qh: 40,
            })
            .collect();
        let start = Instant::now();
        let mut order = Vec::new();
        for step in 0..98 {
            let now = start + Duration::from_secs(2) * step;
            let next = cache.next_ocr(0, tiles.iter().cloned(), now);
            let next = next.unwrap().unwrap();
            order.push(next.clone());
            let mut state = cache.state.lock().unwrap();
            state.last_ocr = Some(now);
            state.ocr_cache.insert(next, (now, None));
        }
        assert_eq!(order[..49], tiles, "each tile once");
        assert_eq!(order[49..], tiles, "then each again, oldest first");
        // The rate limit holds whatever is due.
        let soon = start + Duration::from_secs(2) * 97 + MIN_OCR_INTERVAL / 2;
        assert_eq!(cache.next_ocr(0, tiles.iter().cloned(), soon), Ok(None));
    }

    /// One pass reads one nameplate, and never a tile outside the window.
    #[test]
    fn a_pass_reads_one_visible_nameplate_and_keeps_its_name() {
        let cache = VisualCache::default();
        let tile = |id: &str, x: f64| VisualTileQuery {
            tile_id: id.into(),
            frame: AxRect {
                x,
                y: 0.0,
                width: 200.0,
                height: 150.0,
            },
            badge_frame: None,
            needs_speaking: false,
            needs_name: true,
        };
        let window = AxRect {
            x: 0.0,
            y: 0.0,
            width: 400.0,
            height: 150.0,
        };
        let queries = [tile("outside", 900.0), tile("a", 0.0), tile("b", 200.0)];
        let mut reads = 0;
        let mut pass = |queries: &[VisualTileQuery]| {
            cache
                .inspect_frame(
                    7,
                    queries,
                    Instant::now(),
                    0,
                    window,
                    (400, 150),
                    Some,
                    |_| false,
                    |(x, ..)| {
                        reads += 1;
                        Some(format!("Synthetic {x}"))
                    },
                )
                .map(|results| {
                    let names = results.into_iter();
                    let names = names.map(|r| (r.tile_id, r.ocr_name.unwrap()));
                    names.collect::<Vec<_>>()
                })
        };
        let named = [("a".to_owned(), "Synthetic 0".to_owned())];
        assert_eq!(pass(&queries).unwrap(), named);
        assert_eq!(
            pass(&queries).unwrap(),
            named,
            "the name is kept, the next turn must wait"
        );
        // A frame from before a stop and restart is not read.
        cache.clear(None);
        assert_eq!(pass(&queries[1..]), Err(CaptureAbort::Stale));
        assert_eq!(reads, 1);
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
                let concurrent = c
                    .inspect_with(true, 8, qs, |_, _, _, _, _| {
                        panic!("another capture is already in flight");
                    })
                    .unwrap();
                assert_eq!(concurrent, VisualInspectOutcome::default());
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

        let other = cache
            .inspect_with(true, 8, std::slice::from_ref(&q), |_, _, _, _, _| {
                panic!("throttle is shared across processes");
            })
            .unwrap();
        assert_eq!(other, VisualInspectOutcome::default());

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
