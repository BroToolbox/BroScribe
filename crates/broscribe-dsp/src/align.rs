//! System → mic alignment: per-window GCC-PHAT lags and a linear drift fit.
//!
//! The capture side already places both tracks on the host-time timeline and
//! corrects clock skew (plan §12.6); what remains is the acoustic path delay
//! plus any residual offset and drift. Alignment measures it per window and
//! fits `lag(t) = offset + drift · t`, so the AEC reference can be shifted
//! continuously (no step shifts between windows).

use crate::activity::{db, mean_square};
use crate::fft::{Correlator, interpolate_linear_range};

/// Alignment search settings.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AlignConfig {
    /// Correlation window length.
    pub window_s: f64,
    /// Step between window starts.
    pub hop_s: f64,
    /// Largest |lag| searched.
    pub max_lag_s: f64,
    /// Windows whose whitened peak is below this are ignored.
    pub min_peak: f32,
    /// Windows whose system track is quieter than this (RMS) are ignored.
    pub min_system_dbfs: f32,
    /// Windows further than this from the first fit are dropped before refitting.
    pub outlier_s: f64,
}

impl Default for AlignConfig {
    fn default() -> Self {
        Self {
            window_s: 30.0,
            hop_s: 30.0,
            max_lag_s: 0.5,
            min_peak: 0.05,
            min_system_dbfs: -60.0,
            outlier_s: 0.002,
        }
    }
}

/// Lag measured in one window.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct WindowLag {
    /// Window centre on the mic timeline.
    pub center_s: f64,
    /// `mic(t) ≈ h * system(t - lag)`.
    pub lag_s: f64,
    /// Whitened correlation peak.
    pub peak: f32,
    /// Whether the window was used in the final fit.
    pub used: bool,
}

/// Fitted system → mic alignment.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Alignment {
    /// Lag at t = 0 (seconds; positive when the mic hears the system later).
    pub offset_s: f64,
    /// Lag change per second of mic time, in parts per million.
    pub drift_ppm: f64,
    /// Every measured window, including rejected ones.
    pub windows: Vec<WindowLag>,
}

impl Alignment {
    /// No offset, no drift, no measurements: used when the system track never
    /// correlates with the mic (e.g. a speakerphone that already removed echo).
    pub fn zero() -> Self {
        Self {
            offset_s: 0.0,
            drift_ppm: 0.0,
            windows: Vec::new(),
        }
    }

    /// Lag at mic time `t_s`.
    pub fn lag_s_at(&self, t_s: f64) -> f64 {
        self.offset_s + self.drift_ppm * 1e-6 * t_s
    }

    /// Whether the alignment comes from measurements.
    pub fn is_measured(&self) -> bool {
        self.windows.iter().any(|w| w.used)
    }

    /// Maximum plausible clock drift (ppm) for a consistent global linear
    /// alignment. Real audio oscillators drift well below 100 ppm and capture
    /// already compensates clock skew; steeper slopes indicate a mid-call
    /// acoustic delay jump rather than continuous drift.
    pub(crate) const MAX_CONSISTENT_DRIFT_PPM: f64 = 500.0;

    /// Returns an alignment safe to apply when building [`AlignedReference`].
    ///
    /// 1. Drops implausible slopes (`!drift_ppm.is_finite()` or
    ///    `|drift_ppm| > MAX_CONSISTENT_DRIFT_PPM`) to `drift_ppm = 0.0`.
    /// 2. Computes the causality floor across every finite measured window:
    ///    `floor = min_w (w.lag_s - slope * w.center_s)`. If the slope was
    ///    dropped or any measured window lies more than `outlier_s` below the
    ///    fitted line, shifts `offset_s` down to `floor` while keeping any
    ///    plausible drift so every measured section stays causal
    ///    (`lag_s_at(w.center_s) <= w.lag_s`) for AEC3's adaptive delay
    ///    estimator. For non-negative lags within `max_lag_s`, the resulting
    ///    residual delay fits inside `sonora-aec3`'s 512 ms `MatchedFilter`
    ///    span (signed negative-to-positive jumps plus render lead can exceed
    ///    512 ms).
    pub(crate) fn for_reference(&self, outlier_s: f64) -> std::borrow::Cow<'_, Self> {
        let implausible_drift =
            !self.drift_ppm.is_finite() || self.drift_ppm.abs() > Self::MAX_CONSISTENT_DRIFT_PPM;
        let drift_ppm = if implausible_drift {
            0.0
        } else {
            self.drift_ppm
        };
        let slope = drift_ppm * 1e-6;
        let floor = self
            .windows
            .iter()
            .filter(|w| w.lag_s.is_finite() && w.center_s.is_finite())
            .map(|w| w.lag_s - slope * w.center_s)
            .fold(f64::INFINITY, f64::min);
        let below_line = floor.is_finite() && floor < self.offset_s - outlier_s;
        if !implausible_drift && !below_line {
            return std::borrow::Cow::Borrowed(self);
        }
        std::borrow::Cow::Owned(Self {
            offset_s: if floor.is_finite() {
                floor
            } else {
                self.offset_s
            },
            drift_ppm,
            windows: self.windows.clone(),
        })
    }

    /// Whether correlated windows provide overdetermined agreement with the
    /// single global linear fit (`>= 3` windows, zero rejected outliers,
    /// physically plausible drift, and `>= 50%` track span coverage) to safely
    /// bypass AEC3's internal delay estimator (`use_external_delay_estimator`).
    /// Short 1–2 window tracks, rejected outliers, or implausible slopes
    /// return `false` so AEC3 keeps adaptive delay tracking enabled.
    pub fn is_consistent_linear_fit(&self, track_len_s: f64, window_s: f64) -> bool {
        if self.windows.len() < 3 || !self.windows.iter().all(|w| w.used) {
            return false;
        }
        if !self.drift_ppm.is_finite() || self.drift_ppm.abs() > Self::MAX_CONSISTENT_DRIFT_PPM {
            return false;
        }
        let first = self
            .windows
            .iter()
            .map(|w| w.center_s)
            .fold(f64::INFINITY, f64::min);
        let last = self
            .windows
            .iter()
            .map(|w| w.center_s)
            .fold(f64::NEG_INFINITY, f64::max);
        let expected_span = (track_len_s - window_s).max(0.0);
        last - first >= expected_span * 0.5
    }
}

/// Measures the system → mic lag per window and fits offset + drift,
/// parallelizing across up to 12 workers when there are enough windows.
///
/// `None` when no window has system sound that correlates with the mic.
pub fn estimate_alignment(
    mic: &[f32],
    system: &[f32],
    rate: u32,
    cfg: &AlignConfig,
) -> Option<Alignment> {
    let fs = rate as f64;
    let len = mic.len().min(system.len());
    if len == 0 {
        return None;
    }
    let window = ((cfg.window_s * fs) as usize).clamp(1, len);
    let hop = ((cfg.hop_s * fs) as usize).max(1);
    let max_lag = (cfg.max_lag_s * fs) as usize;
    let mut spans = Vec::new();
    let mut start = 0usize;
    loop {
        let end = (start + window).min(len);
        // A short tail window is folded into the previous one's coverage.
        if end - start < window / 2 && start > 0 {
            break;
        }
        spans.push((start, end));
        if end == len {
            break;
        }
        start += hop;
    }
    let eval_span = |corr: &mut Correlator, (start, end): (usize, usize)| -> Option<WindowLag> {
        let sys = &system[start..end];
        let rms_db = db(mean_square(sys));
        if rms_db >= cfg.min_system_dbfs
            && let Some(c) = corr.correlate_welch(sys, &mic[start..end], max_lag)
            && c.peak >= cfg.min_peak
        {
            return Some(WindowLag {
                center_s: (start + end) as f64 / 2.0 / fs,
                lag_s: c.lag / fs,
                peak: c.peak,
                used: true,
            });
        }
        None
    };
    let eval_batch = |batch: &[(usize, usize)]| -> Vec<WindowLag> {
        let workers = if batch.len() >= 4 {
            std::thread::available_parallelism()
                .map_or(1, |n| n.get())
                .clamp(1, 12)
                .min(batch.len())
        } else {
            1
        };
        if workers <= 1 {
            let mut correlator = Correlator::new();
            batch
                .iter()
                .filter_map(|&span| eval_span(&mut correlator, span))
                .collect()
        } else {
            use std::sync::Mutex;
            use std::sync::atomic::{AtomicUsize, Ordering};
            let next = AtomicUsize::new(0);
            let next_ref = &next;
            let slots: Vec<Mutex<Option<WindowLag>>> =
                (0..batch.len()).map(|_| Mutex::new(None)).collect();
            let slots_ref = &slots;
            std::thread::scope(|s| {
                for _ in 0..workers {
                    s.spawn(move || {
                        let mut local = Correlator::new();
                        loop {
                            let idx = next_ref.fetch_add(1, Ordering::Relaxed);
                            if idx >= batch.len() {
                                break;
                            }
                            if let Some(w) = eval_span(&mut local, batch[idx]) {
                                *slots_ref[idx].lock().expect("window lag slot") = Some(w);
                            }
                        }
                    });
                }
            });
            slots
                .into_iter()
                .filter_map(|m| m.into_inner().expect("window lag slot"))
                .collect()
        }
    };

    // Adaptive two-stage stratified probing on long recordings (`spans.len() > 16`):
    // probe 12 evenly spaced spans covering `[0..end]`. If at least 6 correlate
    // with unanimous agreement (`<= outlier_s`), plausible drift, and >= 50%
    // track span coverage, return directly without scanning the other 90% of
    // windows. Otherwise evaluate every remaining span so sparse speech or
    // mid-call delay jumps get exact full-track coverage.
    const STRATIFIED_MIN_SPANS: usize = 16;
    const PROBE_COUNT: usize = 12;
    const MIN_PROBES_FOR_EARLY_EXIT: usize = 6;
    let mut windows: Vec<WindowLag> = if spans.len() > STRATIFIED_MIN_SPANS {
        let mut is_probe = vec![false; spans.len()];
        let mut probe_spans = Vec::with_capacity(PROBE_COUNT);
        for i in 0..PROBE_COUNT {
            let idx = (i * (spans.len() - 1)) / (PROBE_COUNT - 1);
            if !is_probe[idx] {
                is_probe[idx] = true;
                probe_spans.push(spans[idx]);
            }
        }
        let mut probed = eval_batch(&probe_spans);
        if probed.len() >= MIN_PROBES_FOR_EARLY_EXIT {
            let (offset, slope) = fit(&probed);
            let drift_ppm = slope * 1e6;
            let all_agree = probed
                .iter()
                .all(|w| (w.lag_s - (offset + slope * w.center_s)).abs() <= cfg.outlier_s);
            let candidate = Alignment {
                offset_s: offset,
                drift_ppm,
                windows: probed.clone(),
            };
            let track_len_s = len as f64 / fs;
            if all_agree && candidate.is_consistent_linear_fit(track_len_s, cfg.window_s) {
                return Some(candidate);
            }
        }
        let rest_spans: Vec<(usize, usize)> = spans
            .into_iter()
            .enumerate()
            .filter_map(|(i, span)| (!is_probe[i]).then_some(span))
            .collect();
        probed.extend(eval_batch(&rest_spans));
        probed.sort_by(|a, b| a.center_s.total_cmp(&b.center_s));
        probed
    } else {
        eval_batch(&spans)
    };
    if windows.is_empty() {
        return None;
    }
    let (mut offset, mut slope) = fit(&windows);
    for w in &mut windows {
        w.used = (w.lag_s - (offset + slope * w.center_s)).abs() <= cfg.outlier_s;
    }
    if !windows.iter().any(|w| w.used) {
        // Every window disagrees with the fit: keep the strongest one.
        let best = windows
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.peak.total_cmp(&b.1.peak))
            .map(|(i, _)| i)?;
        windows[best].used = true;
    }
    (offset, slope) = fit(&windows);
    Some(Alignment {
        offset_s: offset,
        drift_ppm: slope * 1e6,
        windows,
    })
}

/// Peak-weighted least squares over the `used` windows → (offset, slope).
fn fit(windows: &[WindowLag]) -> (f64, f64) {
    let used: Vec<&WindowLag> = windows.iter().filter(|w| w.used).collect();
    let sw: f64 = used.iter().map(|w| w.peak as f64).sum();
    if used.len() < 2 || sw <= 0.0 {
        let lag = used.first().map_or(0.0, |w| w.lag_s);
        return (lag, 0.0);
    }
    let mt = used.iter().map(|w| w.peak as f64 * w.center_s).sum::<f64>() / sw;
    let ml = used.iter().map(|w| w.peak as f64 * w.lag_s).sum::<f64>() / sw;
    let stt: f64 = used
        .iter()
        .map(|w| w.peak as f64 * (w.center_s - mt).powi(2))
        .sum();
    if stt <= 1e-12 {
        return (ml, 0.0);
    }
    let stl: f64 = used
        .iter()
        .map(|w| w.peak as f64 * (w.center_s - mt) * (w.lag_s - ml))
        .sum();
    let slope = stl / stt;
    (ml - slope * mt, slope)
}

/// Lazy, zero-allocation view of the system track re-timed onto the mic
/// timeline (`len` samples), avoiding a full-track copy (~220 MiB/h @ 16 kHz).
pub(crate) struct AlignedReference<'a> {
    system: &'a [f32],
    len: usize,
    offset_samples: f64,
    drift_rate: f64,
    constant_shift: Option<i64>,
}

impl<'a> AlignedReference<'a> {
    pub(crate) fn new(
        system: &'a [f32],
        len: usize,
        rate: u32,
        alignment: &Alignment,
        lead_s: f64,
    ) -> Self {
        let fs = f64::from(rate);
        let offset_samples = (alignment.offset_s - lead_s) * fs;
        let drift_rate = alignment.drift_ppm * 1e-6;
        let span = (drift_rate * len as f64).abs();
        let constant_shift = (span < 0.5).then(|| offset_samples.round() as i64);
        Self {
            system,
            len,
            offset_samples,
            drift_rate,
            constant_shift,
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.len
    }

    /// Approximate source frame index in `system` corresponding to mic frame `mic_frame`.
    #[inline]
    pub(crate) fn source_frame_for(&self, mic_frame: usize, frame_len: usize) -> Option<usize> {
        let sample = mic_frame.saturating_mul(frame_len);
        let src_sample = match self.constant_shift {
            Some(shift) => sample as i64 - shift,
            None => (sample as f64 * (1.0 - self.drift_rate) - self.offset_samples).round() as i64,
        };
        (src_sample >= 0).then(|| src_sample as usize / frame_len.max(1))
    }

    /// Borrows `len` samples directly from `self.system` when this reference
    /// uses a constant integer shift and the requested range lies fully inside
    /// `self.system` (zero-copy fast path for `run_aec_aligned`).
    #[inline]
    pub(crate) fn borrow_range(&self, start: usize, len: usize) -> Option<&'a [f32]> {
        let shift = self.constant_shift?;
        if start.saturating_add(len) > self.len {
            return None;
        }
        let src_start = start as i64 - shift;
        let src_end = src_start + len as i64;
        if src_start >= 0 && src_end <= self.system.len() as i64 {
            Some(&self.system[src_start as usize..src_end as usize])
        } else {
            None
        }
    }

    /// Fills `out` with aligned reference samples starting at mic index `start`,
    /// zero-padding any tail past `self.len`.
    pub(crate) fn fill_range(&self, start: usize, out: &mut [f32]) {
        let valid = self.len.saturating_sub(start).min(out.len());
        if let Some(shift) = self.constant_shift {
            let sys_len = self.system.len() as i64;
            let src_start = start as i64 - shift;
            let src_end = src_start + valid as i64;
            if src_end <= 0 || src_start >= sys_len || valid == 0 {
                out.fill(0.0);
                return;
            }
            let lead_zeros = (-src_start).max(0) as usize;
            let copy_src = src_start.max(0) as usize;
            let copy_end = src_end.min(sys_len) as usize;
            let copy_len = copy_end - copy_src;
            out[..lead_zeros].fill(0.0);
            out[lead_zeros..lead_zeros + copy_len]
                .copy_from_slice(&self.system[copy_src..copy_end]);
            out[lead_zeros + copy_len..].fill(0.0);
            return;
        }
        let step = 1.0 - self.drift_rate;
        let base = start as f64 * step - self.offset_samples;
        interpolate_linear_range(self.system, base, step, &mut out[..valid]);
        out[valid..].fill(0.0);
    }

    /// Mean-square energy per `frame`-sample block without materialising the full
    /// track. Uses a zero-copy slice fast path when alignment is a constant
    /// integer shift, and exact bounded-scratch sinc interpolation (parallelised
    /// on long drifting tracks) when fractional drift is active.
    pub(crate) fn frame_energies(&self, frame: usize) -> Vec<f32> {
        let frame = frame.max(1);
        let n_frames = self.len.div_ceil(frame);
        if let Some(shift) = self.constant_shift {
            let sys_len = self.system.len() as i64;
            let eval_const = |start_frame: usize, out_slice: &mut [f32]| {
                for (offset, dst) in out_slice.iter_mut().enumerate() {
                    let start = (start_frame + offset) * frame;
                    let count = (self.len - start).min(frame);
                    let src_start = start as i64 - shift;
                    let src_end = src_start + count as i64;
                    *dst = if src_end <= 0 || src_start >= sys_len || count == 0 {
                        0.0
                    } else {
                        let copy_src = src_start.max(0) as usize;
                        let copy_end = src_end.min(sys_len) as usize;
                        let copy_len = copy_end - copy_src;
                        let ms = mean_square(&self.system[copy_src..copy_end]);
                        if copy_len == count {
                            ms
                        } else {
                            ms * (copy_len as f32 / count as f32)
                        }
                    };
                }
            };
            let mut out = vec![0.0f32; n_frames];
            let workers = if self.len >= 1_000_000 {
                std::thread::available_parallelism()
                    .map_or(1, |n| n.get())
                    .clamp(1, 8)
                    .min(n_frames.max(1))
            } else {
                1
            };
            if workers <= 1 {
                eval_const(0, &mut out);
            } else {
                let per_worker = n_frames.div_ceil(workers);
                std::thread::scope(|s| {
                    for (idx, chunk) in out.chunks_mut(per_worker).enumerate() {
                        let start_frame = idx * per_worker;
                        s.spawn(move || eval_const(start_frame, chunk));
                    }
                });
            }
            return out;
        }

        let block_frames = (65_536 / frame).max(1);
        let eval_range = |start_frame: usize, end_frame: usize| -> Vec<f32> {
            let mut buf = vec![0.0f32; block_frames * frame];
            let mut energies = Vec::with_capacity(end_frame - start_frame);
            let mut f = start_frame;
            while f < end_frame {
                let take_frames = (end_frame - f).min(block_frames);
                let start = f * frame;
                let count = (self.len - start).min(take_frames * frame);
                let slice = &mut buf[..count];
                self.fill_range(start, slice);
                for chunk in slice.chunks(frame) {
                    energies.push(mean_square(chunk));
                }
                f += take_frames;
            }
            energies
        };

        let total_blocks = n_frames.div_ceil(block_frames);
        let workers = if self.len >= 500_000 {
            std::thread::available_parallelism()
                .map_or(1, |n| n.get())
                .clamp(1, 8)
                .min(total_blocks.max(1))
        } else {
            1
        };
        if workers <= 1 {
            return eval_range(0, n_frames);
        }
        // Partition on whole `block_frames` multiples so every `fill_range` call
        // starts at the exact same sample offset regardless of CPU core count.
        let blocks_per_worker = total_blocks.div_ceil(workers);
        let mut parts: Vec<Vec<f32>> = vec![Vec::new(); workers];
        std::thread::scope(|s| {
            for (w, slot) in parts.iter_mut().enumerate() {
                let f0 = (w * blocks_per_worker * block_frames).min(n_frames);
                let f1 = ((w + 1) * blocks_per_worker * block_frames).min(n_frames);
                if f0 < f1 {
                    s.spawn(move || {
                        *slot = eval_range(f0, f1);
                    });
                }
            }
        });
        let mut out = Vec::with_capacity(n_frames);
        for part in parts {
            out.extend(part);
        }
        out
    }
}

/// The system track re-timed onto the mic timeline (`len` samples) so that its
/// echo appears `lead_s` after it: `out[n] = system[n - (lag(n) - lead)]`.
///
/// A small positive lead keeps the AEC reference causal. A constant shift is
/// rounded to whole samples; a drifting one is interpolated (windowed sinc).
pub fn align_reference(
    system: &[f32],
    len: usize,
    rate: u32,
    alignment: &Alignment,
    lead_s: f64,
) -> Vec<f32> {
    let view = AlignedReference::new(system, len, rate, alignment, lead_s);
    let mut out = vec![0.0f32; len];
    let workers = if view.constant_shift.is_none() && len >= 500_000 {
        std::thread::available_parallelism()
            .map_or(1, |n| n.get())
            .clamp(1, 8)
    } else {
        1
    };
    if workers <= 1 {
        view.fill_range(0, &mut out);
    } else {
        let chunk_len = len.div_ceil(workers);
        std::thread::scope(|s| {
            for (idx, chunk) in out.chunks_mut(chunk_len).enumerate() {
                let start = idx * chunk_len;
                let view = &view;
                s.spawn(move || view.fill_range(start, chunk));
            }
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reference_is_shifted_by_lag_minus_lead() {
        let system: Vec<f32> = (0..100).map(|i| i as f32).collect();
        let a = Alignment {
            offset_s: 0.010,
            drift_ppm: 0.0,
            windows: Vec::new(),
        };
        // rate 1 kHz: lag 10 samples, lead 2 samples → shift 8.
        let out = align_reference(&system, 100, 1000, &a, 0.002);
        assert_eq!(out[8], 0.0);
        assert_eq!(out[9], 1.0);
        assert_eq!(out[50], 42.0);
    }

    #[test]
    fn fit_recovers_line() {
        let windows: Vec<WindowLag> = (0..5)
            .map(|i| WindowLag {
                center_s: i as f64 * 10.0,
                lag_s: 0.03 + 50e-6 * i as f64 * 10.0,
                peak: 0.5,
                used: true,
            })
            .collect();
        let (o, s) = fit(&windows);
        assert!((o - 0.03).abs() < 1e-9);
        assert!((s - 50e-6).abs() < 1e-12);
    }

    const RATE: u32 = 16_000;

    #[test]
    fn windows_equal_fresh_per_window_correlation() {
        // 10 s, 2 s windows every 1.5 s: six full windows and a 1 s tail of
        // another FFT length (replanned, then reused buffers again).
        let len = 10 * RATE as usize;
        let system = crate::synth::noise(len, -20.0, 41);
        let mut mic = crate::synth::noise(len, -70.0, 42);
        for (m, s) in mic[300..].iter_mut().zip(&system) {
            *m += 0.5 * s;
        }
        let cfg = AlignConfig {
            window_s: 2.0,
            hop_s: 1.5,
            ..AlignConfig::default()
        };
        let a = estimate_alignment(&mic, &system, RATE, &cfg).expect("aligned");
        let (window, hop) = (2 * RATE as usize, 3 * RATE as usize / 2);
        let max_lag = RATE as usize / 2;
        let expected: Vec<(f64, f64, f32)> = (0..7)
            .map(|i| {
                let start = i * hop;
                let end = (start + window).min(len);
                let c = crate::fft::gcc_phat(&system[start..end], &mic[start..end], max_lag)
                    .expect("correlates");
                (
                    (start + end) as f64 / 2.0 / f64::from(RATE),
                    c.lag / f64::from(RATE),
                    c.peak,
                )
            })
            .collect();
        let measured: Vec<(f64, f64, f32)> = a
            .windows
            .iter()
            .map(|w| (w.center_s, w.lag_s, w.peak))
            .collect();
        assert_eq!(measured, expected);
        assert!(a.windows.iter().all(|w| w.used));
        assert!((a.offset_s - 300.0 / f64::from(RATE)).abs() < 1e-5, "{a:?}");
        assert!(a.drift_ppm.abs() < 1.0, "{a:?}");
    }

    #[test]
    fn drifting_reference_places_each_source_sample() {
        // A smooth signal, so the windowed sinc stays close to the truth.
        let system: Vec<f32> = (0..10_000).map(|i| (i as f32 * 0.01).sin()).collect();
        let a = Alignment {
            offset_s: 0.010,
            drift_ppm: 200.0,
            windows: Vec::new(),
        };
        // rate 1 kHz, lead 2 ms: shift(n) = 8 + 0.0002·n samples.
        let out = align_reference(&system, system.len(), 1000, &a, 0.002);
        assert_eq!(out.len(), system.len());
        for n in (100..9_900).step_by(97) {
            let src = n as f64 - (8.0 + 0.0002 * n as f64);
            let truth = (src * 0.01).sin() as f32;
            // One sample of misplacement would be off by about 1e-2.
            assert!(
                (out[n] - truth).abs() < 2e-3,
                "n {n}: {} vs {truth}",
                out[n]
            );
        }
    }

    #[test]
    fn alignment_needs_overlap_and_system_sound() {
        let cfg = AlignConfig::default();
        assert_eq!(estimate_alignment(&[], &[0.1; 10], RATE, &cfg), None);
        let silent = vec![0.0f32; RATE as usize];
        let mic = crate::synth::noise(RATE as usize, -30.0, 43);
        assert_eq!(estimate_alignment(&mic, &silent, RATE, &cfg), None);
    }

    #[test]
    fn consistent_linear_fit_requires_overdetermined_low_drift_span() {
        let win = |center_s: f64, lag_s: f64, peak: f32, used: bool| WindowLag {
            center_s,
            lag_s,
            peak,
            used,
        };
        let flat = |center_s: f64| win(center_s, 0.025, 0.4, true);
        let good = Alignment {
            offset_s: 0.025,
            drift_ppm: 12.0,
            windows: vec![flat(15.0), flat(45.0), flat(75.0)],
        };
        assert!(good.is_consistent_linear_fit(90.0, 30.0));

        // 1-window (36 s) and 2-window (60 s) tracks must NOT bypass adaptive AEC.
        for (len_s, centers) in [(36.0, &[15.0][..]), (60.0, &[15.0, 45.0][..])] {
            let a = Alignment {
                offset_s: 0.025,
                drift_ppm: 0.0,
                windows: centers.iter().map(|&c| flat(c)).collect(),
            };
            assert!(!a.is_consistent_linear_fit(len_s, 30.0));
        }

        // Implausible drift (two-window jump) and total disagreement both anchor at min lag.
        let two_jump = Alignment {
            offset_s: 0.295,
            drift_ppm: -6_000.0,
            windows: vec![win(15.0, 0.205, 0.9, true), win(45.0, 0.025, 0.8, true)],
        };
        assert!(!two_jump.is_consistent_linear_fit(60.0, 30.0));
        let three_disagreed = Alignment {
            offset_s: 0.205,
            drift_ppm: 0.0,
            windows: vec![
                win(15.0, 0.205, 0.95, true),
                win(45.0, 0.205, 0.90, false),
                win(75.0, 0.025, 0.85, false),
            ],
        };
        for a in [&two_jump, &three_disagreed] {
            let r = a.for_reference(0.002);
            assert_eq!((r.drift_ppm, r.offset_s), (0.0, 0.025));
        }

        // Long-recording downward jumps (50/10 at 0 ppm and 60/60 at -75 ppm):
        // causality floor pulls offset down while preserving plausible drift.
        let jump_windows = |n: usize, split: usize, used: &[usize]| -> Vec<WindowLag> {
            (0..n)
                .map(|i| {
                    win(
                        15.0 + 30.0 * i as f64,
                        if i < split { 0.205 } else { 0.025 },
                        0.8,
                        used.contains(&i),
                    )
                })
                .collect()
        };
        let ref_50_10 = Alignment {
            offset_s: 0.205,
            drift_ppm: 0.0,
            windows: jump_windows(60, 50, &[24, 25]),
        }
        .for_reference(0.002)
        .into_owned();
        assert_eq!(ref_50_10.drift_ppm, 0.0);
        assert!(ref_50_10.offset_s <= 0.025, "{ref_50_10:?}");

        let align_60_60 = Alignment {
            offset_s: 0.25,
            drift_ppm: -75.0,
            windows: jump_windows(120, 60, &[19, 20, 99, 100]),
        };
        let ref_60_60 = align_60_60.for_reference(0.002);
        assert_eq!(ref_60_60.drift_ppm, -75.0);
        for w in &align_60_60.windows {
            assert!(
                ref_60_60.lag_s_at(w.center_s) <= w.lag_s + 1e-12,
                "non-causal at t={}: ref {} > lag {}",
                w.center_s,
                ref_60_60.lag_s_at(w.center_s),
                w.lag_s
            );
        }

        // Rejected outlier above the line keeps `Cow::Borrowed`; steep drift or narrow span fail.
        let mut with_high_outlier = good.clone();
        with_high_outlier.windows[2].used = false;
        with_high_outlier.windows[2].lag_s = 0.200;
        assert!(!with_high_outlier.is_consistent_linear_fit(90.0, 30.0));
        assert!(matches!(
            with_high_outlier.for_reference(0.002),
            std::borrow::Cow::Borrowed(_)
        ));
        let mut steep_drift = good.clone();
        steep_drift.drift_ppm = 600.0;
        assert!(!steep_drift.is_consistent_linear_fit(90.0, 30.0));
        assert!(!good.is_consistent_linear_fit(300.0, 30.0));
    }

    #[test]
    fn aligned_reference_frame_energies_match_materialized_reference() {
        let rate = 16_000u32;
        let frame = 160usize;
        // Include sharp frame-boundary impulses so fractional interpolation matters.
        let mut system = vec![0.0f32; 20_000];
        for i in (0..system.len()).step_by(frame) {
            system[i] = 0.9;
            if i + 1 < system.len() {
                system[i + 1] = -0.6;
            }
        }
        for drift_ppm in [0.0, 125.0] {
            let alignment = Alignment {
                offset_s: 0.015_3,
                drift_ppm,
                windows: Vec::new(),
            };
            let materialized = align_reference(&system, system.len(), rate, &alignment, 0.005);
            let expected = crate::activity::frame_energies(&materialized, frame);
            let view = AlignedReference::new(&system, system.len(), rate, &alignment, 0.005);
            let actual = view.frame_energies(frame);
            assert_eq!(actual.len(), expected.len());
            for (idx, (&a, &e)) in actual.iter().zip(&expected).enumerate() {
                assert!(
                    (a - e).abs() <= 1e-6,
                    "drift {drift_ppm} ppm frame {idx}: actual {a} != expected {e}"
                );
            }
        }
    }

    #[test]
    fn stratified_alignment_handles_long_consistent_and_midcall_jump() {
        // 20 windows (window_s = 2.0, hop_s = 2.0 => 40 s > STRATIFIED_MIN_SPANS = 16).
        let len = 40 * RATE as usize;
        let system = crate::synth::noise(len, -20.0, 51);
        let delay1 = 400usize; // 25 ms
        let mut mic = crate::synth::noise(len, -70.0, 52);
        for (m, s) in mic[delay1..].iter_mut().zip(&system) {
            *m += 0.45 * s;
        }
        let cfg = AlignConfig {
            window_s: 2.0,
            hop_s: 2.0,
            ..AlignConfig::default()
        };
        let consistent = estimate_alignment(&mic, &system, RATE, &cfg).expect("consistent");
        assert!(
            consistent.windows.len() <= 12,
            "stratified probe should short-circuit on unanimous linear track: got {}",
            consistent.windows.len()
        );
        assert!(consistent.is_consistent_linear_fit(40.0, 2.0));
        assert!((consistent.offset_s - delay1 as f64 / f64::from(RATE)).abs() < 1e-4);

        // Now inject a mid-call delay jump from 25 ms to 180 ms at 20 s:
        // stratified probe must detect disagreement and fall back to all 20 windows.
        let delay2 = 2_880usize; // 180 ms
        let jump = 20 * RATE as usize;
        let mut mic_jump = crate::synth::noise(len, -70.0, 53);
        for i in delay1..jump {
            mic_jump[i] += 0.45 * system[i - delay1];
        }
        for i in jump.max(delay2)..len {
            mic_jump[i] += 0.45 * system[i - delay2];
        }
        let jumped = estimate_alignment(&mic_jump, &system, RATE, &cfg).expect("jumped");
        assert!(
            jumped.windows.len() > 12,
            "mid-call jump must trigger full Stage 2 scan: got {} windows",
            jumped.windows.len()
        );
        assert!(!jumped.is_consistent_linear_fit(40.0, 2.0));
    }
}
