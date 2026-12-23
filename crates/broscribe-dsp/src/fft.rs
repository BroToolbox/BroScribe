//! FFT convolution, GCC-PHAT cross-correlation and fractional interpolation.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};

use rustfft::num_complex::Complex32;
use rustfft::{Fft, FftPlanner};

/// Linear convolution of `a` and `b` (length `a.len() + b.len() - 1`) via
/// cached FFT plans. Long inputs use L2-resident parallel overlap-save with
/// two real blocks packed per complex FFT (`(x0 + i*x1) * h`), cutting memory
/// and wall time by orders of magnitude while matching direct convolution.
pub fn convolve(a: &[f32], b: &[f32]) -> Vec<f32> {
    if a.is_empty() || b.is_empty() {
        return Vec::new();
    }
    let (x, h) = if a.len() >= b.len() { (a, b) } else { (b, a) };
    let m = h.len();
    let out_len = x.len() + m - 1;
    if x.len() <= 8_192 {
        let n = next_smooth_len(out_len);
        let plans = cached_plans(n);
        let mut x_buf = padded(x, n);
        let mut h_buf = padded(h, n);
        let scratch_len = plans
            .forward
            .get_inplace_scratch_len()
            .max(plans.inverse.get_inplace_scratch_len());
        let mut scratch = vec![Complex32::new(0.0, 0.0); scratch_len];
        plans.forward.process_with_scratch(&mut x_buf, &mut scratch);
        plans.forward.process_with_scratch(&mut h_buf, &mut scratch);
        let scale = 1.0 / n as f32;
        for (p, q) in x_buf.iter_mut().zip(&h_buf) {
            *p = *p * *q * scale;
        }
        plans.inverse.process_with_scratch(&mut x_buf, &mut scratch);
        return x_buf[..out_len].iter().map(|c| c.re).collect();
    }

    let overlap = m - 1;
    let n = m
        .saturating_mul(4)
        .next_power_of_two()
        .clamp(4_096, 65_536)
        .max(m.saturating_mul(2).next_power_of_two());
    let step = n - overlap;
    let plans = cached_plans(n);
    let mut h_freq = padded(h, n);
    let scratch_len = plans
        .forward
        .get_inplace_scratch_len()
        .max(plans.inverse.get_inplace_scratch_len());
    {
        let mut scratch = vec![Complex32::new(0.0, 0.0); scratch_len];
        plans
            .forward
            .process_with_scratch(&mut h_freq, &mut scratch);
    }
    let inv_n = 1.0 / n as f32;
    for bin in &mut h_freq {
        *bin *= inv_n;
    }

    let mut out = vec![0.0f32; out_len];
    let num_blocks = out_len.div_ceil(step);
    let num_pairs = num_blocks.div_ceil(2);
    let workers = if num_pairs >= 4 && x.len() >= 131_072 {
        std::thread::available_parallelism()
            .map_or(1, |w| w.get())
            .clamp(1, 8)
            .min(num_pairs)
    } else {
        1
    };

    let run_pairs = |pair_start: usize, out_chunk: &mut [f32]| {
        let zero = Complex32::new(0.0, 0.0);
        let mut buf = vec![zero; n];
        let mut scratch = vec![zero; scratch_len];
        let chunk_base = pair_start * 2 * step;
        let mut local_off = 0usize;
        let mut pair = pair_start;
        while local_off < out_chunk.len() {
            let b0 = pair * 2;
            let b1 = b0 + 1;
            let start0 = b0 * step;
            let start1 = b1 * step;
            let has_b1 = start1 < out_len;
            // Pack two real overlap-save input blocks into `buf = x0 + i*x1`.
            // Linearity of convolution over real `h` gives `(x0 + i*x1) * h =
            // (x0 * h) + i*(x1 * h)` in one complex FFT pair.
            fill_overlap_block(x, start0, overlap, &mut buf, true);
            if has_b1 {
                fill_overlap_block(x, start1, overlap, &mut buf, false);
            } else {
                for c in &mut buf {
                    c.im = 0.0;
                }
            }
            plans.forward.process_with_scratch(&mut buf, &mut scratch);
            for (dst, &hf) in buf.iter_mut().zip(&h_freq) {
                *dst *= hf;
            }
            plans.inverse.process_with_scratch(&mut buf, &mut scratch);

            let valid0 = (out_len - start0).min(step);
            let dst0 = &mut out_chunk[start0 - chunk_base..start0 - chunk_base + valid0];
            for (dst, c) in dst0.iter_mut().zip(&buf[overlap..overlap + valid0]) {
                *dst = c.re;
            }
            local_off += valid0;
            if has_b1 {
                let valid1 = (out_len - start1).min(step);
                let dst1 = &mut out_chunk[start1 - chunk_base..start1 - chunk_base + valid1];
                for (dst, c) in dst1.iter_mut().zip(&buf[overlap..overlap + valid1]) {
                    *dst = c.im;
                }
                local_off += valid1;
            }
            pair += 1;
        }
    };

    if workers <= 1 {
        run_pairs(0, &mut out);
    } else {
        let pairs_per_worker = num_pairs.div_ceil(workers);
        let samples_per_worker = pairs_per_worker * 2 * step;
        std::thread::scope(|s| {
            for (w, out_chunk) in out.chunks_mut(samples_per_worker).enumerate() {
                let pair_start = w * pairs_per_worker;
                let run_pairs = &run_pairs;
                s.spawn(move || run_pairs(pair_start, out_chunk));
            }
        });
    }
    out
}

#[inline]
fn fill_overlap_block(
    x: &[f32],
    out_start: usize,
    overlap: usize,
    buf: &mut [Complex32],
    into_re: bool,
) {
    let n = buf.len();
    let x_len = x.len();
    let lead_zeros = overlap.saturating_sub(out_start).min(n);
    let src_start = out_start.saturating_sub(overlap);
    let avail = x_len.saturating_sub(src_start).min(n - lead_zeros);
    if into_re {
        for c in &mut buf[..lead_zeros] {
            c.re = 0.0;
        }
        for (c, &s) in buf[lead_zeros..lead_zeros + avail]
            .iter_mut()
            .zip(&x[src_start..src_start + avail])
        {
            c.re = s;
        }
        for c in &mut buf[lead_zeros + avail..] {
            c.re = 0.0;
        }
    } else {
        for c in &mut buf[..lead_zeros] {
            c.im = 0.0;
        }
        for (c, &s) in buf[lead_zeros..lead_zeros + avail]
            .iter_mut()
            .zip(&x[src_start..src_start + avail])
        {
            c.im = s;
        }
        for c in &mut buf[lead_zeros + avail..] {
            c.im = 0.0;
        }
    }
}

/// Result of a cross-correlation search.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Correlation {
    /// Lag `d` in samples (sub-sample by parabolic interpolation) such that
    /// `signal[n] ≈ h * reference[n - d]`; positive when `signal` lags.
    pub lag: f64,
    /// Height of the whitened correlation peak, about 0..1: 1 for a pure
    /// delayed copy, near 0 for unrelated signals.
    pub peak: f32,
}

/// Generalised cross-correlation with phase transform (GCC-PHAT) between
/// `reference` and `signal`, searching lags in `-max_lag..=max_lag`.
///
/// Whitening makes the peak sharp for coloured signals (speech, room echo) and
/// lands on the direct path of an impulse response. `None` when either input is
/// empty or silent. Repeated searches in this crate share one `Correlator`.
pub fn gcc_phat(reference: &[f32], signal: &[f32], max_lag: usize) -> Option<Correlation> {
    Correlator::new().correlate(reference, signal, max_lag)
}

/// Forward and inverse plans of one FFT length.
struct Plans {
    len: usize,
    forward: Arc<dyn Fft<f32>>,
    inverse: Arc<dyn Fft<f32>>,
    inverse_half: Arc<dyn Fft<f32>>,
    /// Twiddle factors `exp(+i * 2*pi*k / len)` for `k = 0..len/2`, used to
    /// unpack the Hermitian cross-spectrum into a half-length real IFFT.
    twiddles: Vec<Complex32>,
}

/// Given `Z = FFT(r + i*s)` for real inputs `r, s`, extracts the Hermitian
/// cross-spectrum bin `S[k] * conj(R[k])` directly from `(Z[k], Z[n - k])`.
#[inline(always)]
fn cross_bin(zk: Complex32, znk: Complex32) -> Complex32 {
    let re = 0.5 * (zk.im * znk.re + zk.re * znk.im);
    let im = 0.25 * ((znk.re * znk.re + znk.im * znk.im) - (zk.re * zk.re + zk.im * zk.im));
    Complex32::new(re, im)
}

/// Bounded global cache of immutable FFT plans + half-angle twiddles so
/// parallel workers and repeated `Correlator::new()` calls never re-plan or
/// recompute trigonometric twiddle tables for standard window lengths.
const MAX_CACHED_PLANS: usize = 16;

static PLAN_CACHE: LazyLock<Mutex<HashMap<usize, Arc<Plans>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn cached_plans(n: usize) -> Arc<Plans> {
    {
        let cache = PLAN_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(plans) = cache.get(&n) {
            return Arc::clone(plans);
        }
    }
    let half = n / 2;
    let mut planner = FftPlanner::<f32>::new();
    let forward = planner.plan_fft_forward(n);
    let inverse = planner.plan_fft_inverse(n);
    let inverse_half = planner.plan_fft_inverse(half);
    let quarter = half / 2;
    let mut twiddles = Vec::with_capacity(quarter + 1);
    let step = 2.0 * std::f64::consts::PI / n as f64;
    for k in 0..=quarter {
        let (s, c) = (step * k as f64).sin_cos();
        twiddles.push(Complex32::new(c as f32, s as f32));
    }
    let plans = Arc::new(Plans {
        len: n,
        forward,
        inverse,
        inverse_half,
        twiddles,
    });
    let mut cache = PLAN_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if cache.len() >= MAX_CACHED_PLANS {
        cache.clear();
    }
    Arc::clone(cache.entry(n).or_insert(plans))
}

/// Smallest 5-smooth length `>= min_n.max(4)` divisible by 4 (so `n/2` is even
/// for the real half-length IFFT). Used for unwhitened linear correlation where
/// any `n >= min_n` produces the exact same linear lags.
fn next_smooth_len(min_n: usize) -> usize {
    let target = min_n.max(4);
    let mut best = target.next_power_of_two();
    let mut p5 = 4usize;
    while p5 < best {
        let mut p3 = p5;
        while p3 < best {
            let mut n = p3;
            while n < target {
                match n.checked_mul(2) {
                    Some(next) => n = next,
                    None => break,
                }
            }
            if n >= target && n < best {
                best = n;
            }
            match p3.checked_mul(3) {
                Some(next) => p3 = next,
                None => break,
            }
        }
        match p5.checked_mul(5) {
            Some(next) => p5 = next,
            None => break,
        }
    }
    best
}

/// [`gcc_phat`] state kept across searches: a run of equal-length windows
/// reuses its cached plans and scratch buffers. Results equal [`gcc_phat`]'s.
///
/// Exploits real-valued inputs: packs both `reference` and `signal` into one
/// complex forward FFT of length `n` (`z = ref + i * sig`), then computes the
/// real inverse FFT in-place in `cross[..n/2]` using a single complex IFFT of
/// length `n / 2`.
pub(crate) struct Correlator {
    plans: Option<Arc<Plans>>,
    cross: Vec<Complex32>,
    accum: Vec<Complex32>,
    window: Vec<f32>,
    scratch: Vec<Complex32>,
}

impl Correlator {
    pub(crate) fn new() -> Self {
        Self {
            plans: None,
            cross: Vec::new(),
            accum: Vec::new(),
            window: Vec::new(),
            scratch: Vec::new(),
        }
    }

    /// Ensures a periodic Hann window of length `len` is cached for Welch blocks.
    fn ensure_hann_window(&mut self, len: usize) {
        if self.window.len() == len {
            return;
        }
        self.window.clear();
        self.window.reserve(len);
        let scale = std::f64::consts::TAU / len as f64;
        for i in 0..len {
            self.window
                .push((0.5 * (1.0 - (scale * i as f64).cos())) as f32);
        }
    }

    /// Ensures plans, twiddles and scratch buffer exist for `n >= 4` (`n % 4 == 0`).
    fn ensure_plans(&mut self, n: usize) {
        if self.plans.as_ref().is_some_and(|p| p.len == n) {
            return;
        }
        let plans = cached_plans(n);
        let scratch = plans
            .forward
            .get_inplace_scratch_len()
            .max(plans.inverse_half.get_inplace_scratch_len());
        if self.scratch.len() < scratch {
            self.scratch.resize(scratch, Complex32::new(0.0, 0.0));
        }
        self.plans = Some(plans);
    }

    /// [`gcc_phat`] with this correlator's plans and buffers.
    pub(crate) fn correlate(
        &mut self,
        reference: &[f32],
        signal: &[f32],
        max_lag: usize,
    ) -> Option<Correlation> {
        let n = self.cross_spectrum(reference, signal, max_lag, true, true)?;
        self.whiten_and_find_peak(n, max_lag)
    }

    /// Block-averaged (Welch) GCC-PHAT for long alignment windows (`len > block_len`).
    /// Accumulates Hann-windowed unwhitened cross-spectra over 50%-overlapping
    /// fixed-size blocks (`N = 65,536` at 16 kHz / 0.5 s max lag, fitting inside
    /// L2 cache) before applying one PHAT whitening pass and one inverse real
    /// FFT. Tapering each block suppresses rectangular block-edge discontinuities
    /// that otherwise create spurious lag-0 peaks on unrelated tonal signals.
    /// Falls back directly to exact single-block [`Self::correlate`] when
    /// `len <= block_len`.
    pub(crate) fn correlate_welch(
        &mut self,
        reference: &[f32],
        signal: &[f32],
        max_lag: usize,
    ) -> Option<Correlation> {
        let len = reference.len().min(signal.len());
        if len == 0 {
            return None;
        }
        let block_len = max_lag.saturating_mul(4).next_power_of_two().max(32_768);
        if len <= block_len {
            return self.correlate(reference, signal, max_lag);
        }
        let n = block_len.saturating_mul(2).next_power_of_two().max(4);
        let half = n / 2;
        self.ensure_plans(n);
        self.ensure_hann_window(block_len);
        let zero = Complex32::new(0.0, 0.0);
        if self.cross.len() != n {
            self.cross.resize(n, zero);
        }
        self.accum.clear();
        self.accum.resize(half + 1, zero);
        let forward = Arc::clone(&self.plans.as_ref().expect("planned").forward);

        // 50% overlap (`hop = block_len / 2`): windowing both inputs weights
        // the cross-spectrum by Hann² (summing between 0.5 and 1.0 across
        // adjacent blocks) while smoothly tapering every block edge to zero and
        // ensuring any echo burst up to `max_lag` sits away from edges in at
        // least one block.
        let hop = block_len / 2;
        let mut any_block = false;
        let mut pos = 0usize;
        loop {
            let end = (pos + block_len).min(len);
            let start = end.saturating_sub(block_len);
            let r_blk = &reference[start..end];
            let s_blk = &signal[start..end];
            let mut r_nz = false;
            let mut s_nz = false;
            for (((dst, &r), &s), &w) in self.cross[..block_len]
                .iter_mut()
                .zip(r_blk)
                .zip(s_blk)
                .zip(&self.window)
            {
                let rw = r * w;
                let sw = s * w;
                r_nz |= rw != 0.0;
                s_nz |= sw != 0.0;
                *dst = Complex32::new(rw, sw);
            }
            if r_nz && s_nz {
                any_block = true;
                self.cross[block_len..n].fill(zero);
                forward.process_with_scratch(&mut self.cross, &mut self.scratch);
                let z0 = self.cross[0];
                self.accum[0].re += z0.im * z0.re;
                let zh = self.cross[half];
                self.accum[half].re += zh.im * zh.re;
                for k in 1..half {
                    self.accum[k] += cross_bin(self.cross[k], self.cross[n - k]);
                }
            }
            if end == len {
                break;
            }
            pos += hop;
        }
        if !any_block {
            return None;
        }
        self.cross[..=half].copy_from_slice(&self.accum[..=half]);
        self.whiten_and_find_peak(n, max_lag)
    }

    /// Applies PHAT whitening (reusing magnitudes stored in the unused upper
    /// half `self.cross[half + 1..n]` to avoid a second `sqrt` pass, with exact
    /// `f64` fallback for subnormal spectra), computes the real inverse FFT,
    /// and locates the sub-sample parabolic peak in `-max_lag..=max_lag`.
    fn whiten_and_find_peak(&mut self, n: usize, max_lag: usize) -> Option<Correlation> {
        let half = n / 2;
        let c0_re = f64::from(self.cross[0].re);
        let ch_re = f64::from(self.cross[half].re);
        let mut mag_sum = c0_re.abs() + ch_re.abs();
        let mut any_subnormal = false;
        let (lo_half, hi_half) = self.cross.split_at_mut(half + 1);
        for (c, mag_slot) in lo_half[1..half].iter().zip(hi_half.iter_mut()) {
            let sq = c.re * c.re + c.im * c.im;
            if sq >= f32::MIN_POSITIVE && sq.is_finite() {
                let m = sq.sqrt();
                mag_slot.re = m;
                mag_sum += 2.0 * f64::from(m);
            } else {
                any_subnormal = true;
                let (re, im) = (f64::from(c.re), f64::from(c.im));
                mag_sum += 2.0 * (re * re + im * im).sqrt();
            }
        }
        let mean_mag = mag_sum / n as f64;
        if !mean_mag.is_finite() || mean_mag <= 0.0 {
            return None;
        }
        // Magnitude floor: bins with almost no energy carry noise only, so
        // they are not lifted to unit weight.
        let floor = mean_mag * 1e-3;
        if !any_subnormal && floor >= f64::from(f32::MIN_POSITIVE) {
            let floor_f32 = floor as f32;
            lo_half[0].re = (c0_re / c0_re.abs().max(floor)) as f32;
            lo_half[0].im = 0.0;
            lo_half[half].re = (ch_re / ch_re.abs().max(floor)) as f32;
            lo_half[half].im = 0.0;
            for (c, mag_slot) in lo_half[1..half].iter_mut().zip(hi_half.iter()) {
                let inv = 1.0f32 / mag_slot.re.max(floor_f32);
                c.re *= inv;
                c.im *= inv;
            }
        } else {
            // Exact `f64` whitening keeps subnormal cross-spectra finite and
            // accurate without a separate `Vec<f64>` magnitude buffer.
            for c in &mut lo_half[..=half] {
                let (re, im) = (f64::from(c.re), f64::from(c.im));
                let inv = 1.0 / (re * re + im * im).sqrt().max(floor);
                c.re = (re * inv) as f32;
                c.im = (im * inv) as f32;
            }
        }
        self.inverse_real(n);
        let half_buf = &self.cross[..half];
        let inv_scale = 1.0 / half as f32;
        let max_lag = max_lag.min(half - 1) as isize;
        let at = |lag: isize| real_at(half_buf, n, lag) * inv_scale;
        let mut best_lag = 0isize;
        let mut best = f32::NEG_INFINITY;
        for lag in -max_lag..=max_lag {
            let v = at(lag);
            if v > best {
                best = v;
                best_lag = lag;
            }
        }
        let mut lag = best_lag as f64;
        if best_lag > -max_lag && best_lag < max_lag {
            let (ym, y0, yp) = (
                at(best_lag - 1) as f64,
                best as f64,
                at(best_lag + 1) as f64,
            );
            let denom = ym - 2.0 * y0 + yp;
            if denom < 0.0 {
                let delta = 0.5 * (ym - yp) / denom;
                if delta.abs() <= 0.5 {
                    lag += delta;
                }
            }
        }
        Some(Correlation {
            lag,
            peak: best.max(0.0),
        })
    }

    /// Maximum absolute amplitude correlation over the allowed lags using a
    /// caller-provided `scale = (energy(reference) * energy(signal)).sqrt()`.
    ///
    /// Long equal-length windows use exact partitioned overlap-save linear
    /// cross-correlation (`N = 32,768` at 16 kHz / 0.5 s max lag, fitting in
    /// L2 cache), skipping silent blocks and executing one inverse real FFT.
    pub(crate) fn amplitude_correlation_with_scale(
        &mut self,
        reference: &[f32],
        signal: &[f32],
        min_lag: isize,
        max_lag: usize,
        scale: f64,
    ) -> Option<f64> {
        if !scale.is_finite() || scale <= 0.0 || reference.is_empty() || signal.is_empty() {
            return None;
        }
        if reference.len() == signal.len() {
            let len = reference.len();
            let max_lag_eff = max_lag.min(len.saturating_sub(1));
            let max_lag_i = max_lag_eff as isize;
            let min_lag_eff = min_lag.max(-max_lag_i);
            if min_lag_eff > max_lag_i {
                return None;
            }
            let span = (max_lag_i - min_lag_eff) as usize;
            let block = span.next_power_of_two().max(16_384);
            let n = block
                .saturating_add(span)
                .saturating_add(1)
                .next_power_of_two()
                .max(4);
            if len > n && span < n {
                return self.amplitude_correlation_partitioned(
                    reference,
                    signal,
                    min_lag_eff,
                    max_lag_eff,
                    block,
                    n,
                    scale,
                );
            }
        }
        let n = self.cross_spectrum(reference, signal, max_lag, false, false)?;
        let half = n / 2;
        self.inverse_real(n);
        let max_lag = max_lag.min(half - 1) as isize;
        let min_lag = min_lag.max(-max_lag);
        if min_lag > max_lag {
            return None;
        }
        let half_buf = &self.cross[..half];
        let mut best = 0.0f64;
        for lag in min_lag..=max_lag {
            best = best.max(f64::from(real_at(half_buf, n, lag)).abs());
        }
        Some(best / (half as f64 * scale))
    }

    /// Exact partitioned linear cross-correlation over equal-length `reference`
    /// and `signal` for `lag in min_lag..=max_lag`. Accumulates per-block
    /// cross-spectra in L2-resident FFTs of length `n` (skipping all-zero
    /// masked signal or reference blocks) and runs a single inverse real FFT.
    #[allow(clippy::too_many_arguments)]
    fn amplitude_correlation_partitioned(
        &mut self,
        reference: &[f32],
        signal: &[f32],
        min_lag: isize,
        max_lag: usize,
        block: usize,
        n: usize,
        scale: f64,
    ) -> Option<f64> {
        let len = reference.len();
        let half = n / 2;
        let span = (max_lag as isize - min_lag) as usize;
        self.ensure_plans(n);
        let zero = Complex32::new(0.0, 0.0);
        if self.cross.len() != n {
            self.cross.resize(n, zero);
        }
        self.accum.clear();
        self.accum.resize(half + 1, zero);
        let forward = Arc::clone(&self.plans.as_ref().expect("planned").forward);

        let mut any_block = false;
        let mut s = 0usize;
        while s < len {
            let e = (s + block).min(len);
            let s_blk = &signal[s..e];
            if !s_blk.iter().any(|&v| v != 0.0) {
                s = e;
                continue;
            }
            let r_lo = s as isize - max_lag as isize;
            let r_len = (e - s) + span;
            let lead_zeros = (-r_lo).max(0) as usize;
            let src_start = r_lo.max(0) as usize;
            let r_avail = len
                .saturating_sub(src_start)
                .min(r_len.saturating_sub(lead_zeros));
            let r_slice = &reference[src_start..src_start + r_avail];
            if !r_slice.iter().any(|&v| v != 0.0) {
                s = e;
                continue;
            }
            any_block = true;
            // Pack `r_blk` in `.re` (`0..r_len`) and `s_blk` in `.im` (`0..e-s`).
            let s_len = e - s;
            for c in &mut self.cross[..r_len] {
                *c = zero;
            }
            for (dst, &rv) in self.cross[lead_zeros..lead_zeros + r_avail]
                .iter_mut()
                .zip(r_slice)
            {
                dst.re = rv;
            }
            for (dst, &sv) in self.cross[..s_len].iter_mut().zip(s_blk) {
                dst.im = sv;
            }
            self.cross[r_len..n].fill(zero);
            forward.process_with_scratch(&mut self.cross, &mut self.scratch);
            let z0 = self.cross[0];
            self.accum[0].re += z0.im * z0.re;
            let zh = self.cross[half];
            self.accum[half].re += zh.im * zh.re;
            for k in 1..half {
                self.accum[k] += cross_bin(self.cross[k], self.cross[n - k]);
            }
            s = e;
        }
        if !any_block {
            return Some(0.0);
        }
        self.cross[..=half].copy_from_slice(&self.accum[..=half]);
        self.inverse_real(n);
        let half_buf = &self.cross[..half];
        let mut best = 0.0f64;
        // At `shift = lag - max_lag <= 0`, `IFFT(M * conj(R))[shift]` equals
        // `sum_v m_blk[v] * r_blk[v + (max_lag - lag)] = sum_t signal[t] * reference[t - lag]`.
        for lag in min_lag..=(max_lag as isize) {
            let shift = lag - max_lag as isize;
            best = best.max(f64::from(real_at(half_buf, n, shift)).abs());
        }
        Some(best / (half as f64 * scale))
    }

    /// Maximum absolute amplitude correlation over the allowed lags.
    /// Callers centre the inputs before masking. The full-window energies
    /// keep partial overlap from inflating the evidence at large lags.
    #[cfg(test)]
    pub(crate) fn amplitude_correlation(
        &mut self,
        reference: &[f32],
        signal: &[f32],
        min_lag: isize,
        max_lag: usize,
    ) -> Option<f64> {
        let energy = |samples: &[f32]| samples.iter().map(|&x| f64::from(x).powi(2)).sum::<f64>();
        let scale = (energy(reference) * energy(signal)).sqrt();
        self.amplitude_correlation_with_scale(reference, signal, min_lag, max_lag, scale)
    }

    /// Computes the Hermitian cross-spectrum `S[k] * conj(R[k])` for `k = 0..=n/2`
    /// in `self.cross[..=n/2]` using a single forward complex FFT of length `n`.
    /// When `full_pad` is true (GCC-PHAT), pads to `(ref + sig).next_power_of_two()`
    /// because PHAT whitening spreads impulse-response support globally and a
    /// shorter circular length can cancel genuine peaks. When `full_pad` is false
    /// (unwhitened linear amplitude correlation), sizes `n` to
    /// `min(max(ref, sig) + max_lag + 1, ref + sig)` (exact for all linear lags
    /// in `-max_lag..=max_lag`, since wrapped indices lie past `max(ref, sig)`),
    /// halving FFT size and buffer RAM on long windows.
    fn cross_spectrum(
        &mut self,
        reference: &[f32],
        signal: &[f32],
        max_lag: usize,
        full_pad: bool,
        check_nonzero: bool,
    ) -> Option<usize> {
        if reference.is_empty()
            || signal.is_empty()
            || (check_nonzero
                && (!reference.iter().any(|&x| x != 0.0) || !signal.iter().any(|&x| x != 0.0)))
        {
            return None;
        }
        let full_n = reference.len().saturating_add(signal.len());
        let n = if full_pad {
            full_n.next_power_of_two().max(4)
        } else {
            let min_n = reference
                .len()
                .max(signal.len())
                .saturating_add(max_lag)
                .saturating_add(1)
                .min(full_n);
            next_smooth_len(min_n)
        };
        self.ensure_plans(n);
        let zero = Complex32::new(0.0, 0.0);
        if self.cross.len() != n {
            self.cross.resize(n, zero);
        }
        // Single fused pass over both inputs instead of clearing + 2 strided passes.
        let common = reference.len().min(signal.len());
        for ((dst, &r), &s) in self.cross[..common].iter_mut().zip(reference).zip(signal) {
            *dst = Complex32::new(r, s);
        }
        for (dst, &r) in self.cross[common..reference.len()]
            .iter_mut()
            .zip(&reference[common..])
        {
            *dst = Complex32::new(r, 0.0);
        }
        for (dst, &s) in self.cross[common..signal.len()]
            .iter_mut()
            .zip(&signal[common..])
        {
            *dst = Complex32::new(0.0, s);
        }
        self.cross[reference.len().max(signal.len())..].fill(zero);
        let forward = Arc::clone(&self.plans.as_ref().expect("planned").forward);
        forward.process_with_scratch(&mut self.cross, &mut self.scratch);
        let half = n / 2;
        let z0 = self.cross[0];
        self.cross[0] = Complex32::new(z0.im * z0.re, 0.0);
        let zh = self.cross[half];
        self.cross[half] = Complex32::new(zh.im * zh.re, 0.0);
        for k in 1..half {
            self.cross[k] = cross_bin(self.cross[k], self.cross[n - k]);
        }
        Some(n)
    }

    /// Computes the real inverse FFT of Hermitian `self.cross[0..=n/2]` in place
    /// inside `self.cross[0..n/2]` (even indices in `.re`, odd in `.im`, scaled
    /// by `n/2`), eliminating a separate `half_buf` allocation.
    fn inverse_real(&mut self, n: usize) {
        let half = n / 2;
        let quarter = half / 2;
        let plans = self.plans.as_ref().expect("planned");
        let inverse_half = Arc::clone(&plans.inverse_half);
        let twiddles = &plans.twiddles;

        #[inline(always)]
        fn unpack_pair(a: Complex32, b: Complex32, tw: Complex32) -> Complex32 {
            let b_conj = b.conj();
            let even = (a + b_conj) * 0.5;
            let odd_rot = (a - b_conj) * 0.5 * tw;
            Complex32::new(even.re - odd_rot.im, even.im + odd_rot.re)
        }

        // k = 0 pairs X[0] with conj(X[half]), twiddle = 1.
        self.cross[0] = unpack_pair(self.cross[0], self.cross[half], Complex32::new(1.0, 0.0));

        // Pair k with half - k in-place using disjoint slices so LLVM removes
        // bounds checks and vectorizes cleanly.
        if quarter > 1 {
            let (lo, rest) = self.cross[1..half].split_at_mut(quarter - 1);
            let hi = &mut rest[1..];
            for ((xk, xmk), &tw) in lo
                .iter_mut()
                .zip(hi.iter_mut().rev())
                .zip(&twiddles[1..quarter])
            {
                let a = *xk;
                let b = *xmk;
                *xk = unpack_pair(a, b, tw);
                *xmk = unpack_pair(b, a, Complex32::new(-tw.re, tw.im));
            }
        }

        // Midpoint k = half / 2 pairs with itself (half >= 2 is always even).
        if quarter > 0 {
            let xm = self.cross[quarter];
            self.cross[quarter] = unpack_pair(xm, xm, twiddles[quarter]);
        }

        inverse_half.process_with_scratch(&mut self.cross[..half], &mut self.scratch);
    }
}

#[inline(always)]
fn real_at(half_buf: &[Complex32], n: usize, lag: isize) -> f32 {
    let idx = if lag >= 0 {
        lag as usize
    } else {
        n - lag.unsigned_abs()
    };
    let c = half_buf[idx >> 1];
    if idx & 1 == 0 { c.re } else { c.im }
}

fn padded(x: &[f32], n: usize) -> Vec<Complex32> {
    let mut v = vec![Complex32::new(0.0, 0.0); n];
    for (dst, &src) in v.iter_mut().zip(x) {
        dst.re = src;
    }
    v
}

/// Half-width of the windowed-sinc interpolator (taps = 2 × this).
const SINC_HALF: usize = 16;
const SINC_TAPS: usize = SINC_HALF * 2;
/// Oversampled phase steps per sample for the polyphase sinc table.
const INTERP_PHASES: usize = 512;

pub(crate) type SincTable = [[f32; SINC_TAPS]; INTERP_PHASES + 1];

/// Precomputed Hann-windowed sinc weights for fractional offsets `q / INTERP_PHASES`
/// (`q = 0..=INTERP_PHASES`), linearly interpolated between adjacent rows.
/// Endpoints `q == 0` and `q == INTERP_PHASES` store exact Kronecker deltas so
/// integer sample positions hit exact sample values without a per-sample branch.
static SINC_TABLE: LazyLock<Box<SincTable>> = LazyLock::new(|| {
    let half = SINC_HALF as f64;
    let mut table = vec![[0.0f32; SINC_TAPS]; INTERP_PHASES + 1];
    for (q, row) in table.iter_mut().enumerate() {
        if q == 0 {
            row[SINC_HALF - 1] = 1.0;
            continue;
        }
        if q == INTERP_PHASES {
            row[SINC_HALF] = 1.0;
            continue;
        }
        let frac = q as f64 / INTERP_PHASES as f64;
        for (idx, weight) in row.iter_mut().enumerate() {
            let k = idx as i64 - (SINC_HALF as i64 - 1);
            let t = k as f64 - frac;
            let w = if t.abs() < 1e-12 {
                1.0
            } else if t.abs() >= half {
                0.0
            } else {
                let sinc = (std::f64::consts::PI * t).sin() / (std::f64::consts::PI * t);
                let window = 0.5 * (1.0 + (std::f64::consts::PI * t / half).cos());
                sinc * window
            };
            *weight = w as f32;
        }
    }
    table
        .into_boxed_slice()
        .try_into()
        .expect("fixed phase rows")
});

#[inline]
pub(crate) fn sinc_table() -> &'static SincTable {
    &SINC_TABLE
}

use crate::fmadd;

/// 16-lane unrolled dot product over `SINC_TAPS = 32` (`2 × 16` lanes):
/// keeps one weight row live in SIMD registers with zero spills and avoids
/// LLVM's 2-lane SLP degradation on dual-accumulator loops.
#[inline(always)]
fn dot_32(src: &[f32; SINC_TAPS], w: &[f32; SINC_TAPS]) -> f32 {
    let mut acc = [0.0f32; 16];
    for lane in 0..16 {
        acc[lane] = src[lane] * w[lane];
    }
    for lane in 0..16 {
        acc[lane] = fmadd(src[16 + lane], w[16 + lane], acc[lane]);
    }
    let s0 = ((acc[0] + acc[1]) + (acc[2] + acc[3])) + ((acc[4] + acc[5]) + (acc[6] + acc[7]));
    let s1 =
        ((acc[8] + acc[9]) + (acc[10] + acc[11])) + ((acc[12] + acc[13]) + (acc[14] + acc[15]));
    s0 + s1
}

/// Dual windowed-sinc dot product over `SINC_TAPS = 32` expressed as two
/// independent [`dot_32`] calls so LLVM vectorizes cleanly across NEON/SSE2/AVX2.
#[inline(always)]
fn dot_lerp_32(
    src: &[f32; SINC_TAPS],
    w0: &[f32; SINC_TAPS],
    w1: &[f32; SINC_TAPS],
    alpha: f32,
) -> f32 {
    let a0 = dot_32(src, w0);
    let a1 = dot_32(src, w1);
    fmadd(a1 - a0, alpha, a0)
}

/// 8-output windowed-sinc interpolation over a contiguous interior window
/// sharing phase index `q` (`x[start..start + SINC_TAPS + 7]`). Two separate
/// passes keep one weight row hot in SIMD registers at a time with zero stack
/// spills (`#[inline(never)]` prevents outer-loop unrolling from blowing
/// register pressure).
#[inline(never)]
fn dot_lerp_32_x8(
    x: &[f32; SINC_TAPS + 7],
    w0: &[f32; SINC_TAPS],
    w1: &[f32; SINC_TAPS],
    alpha0: f32,
    d_alpha: f32,
    out: &mut [f32; 8],
) {
    let mut a0 = [0.0f32; 8];
    for (k, slot) in a0.iter_mut().enumerate() {
        let s: &[f32; SINC_TAPS] = x[k..k + SINC_TAPS].try_into().unwrap();
        *slot = dot_32(s, w0);
    }
    for (k, (slot, &v0)) in out.iter_mut().zip(&a0).enumerate() {
        let s: &[f32; SINC_TAPS] = x[k..k + SINC_TAPS].try_into().unwrap();
        let v1 = dot_32(s, w1);
        let alpha = fmadd(k as f32, d_alpha, alpha0);
        *slot = fmadd(v1 - v0, alpha, v0);
    }
}

/// Fills `out` with Hann-windowed sinc interpolated values of `x` at
/// `base + i * step` (`i = 0..out.len()`), hoisting the table lookup once and
/// vectorizing across 8 outputs whenever consecutive near-unit-step interior
/// samples share a phase bucket.
pub(crate) fn interpolate_linear_range(x: &[f32], base: f64, step: f64, out: &mut [f32]) {
    let table = sinc_table();
    let len = x.len() as i64;
    let near_unit = step > 0.0 && (step - 1.0).abs() < 0.05;
    let d_alpha = ((step - 1.0) * INTERP_PHASES as f64) as f32;
    let mut i = 0usize;
    while i < out.len() {
        if near_unit && i + 8 <= out.len() {
            let pos0 = base + i as f64 * step;
            let pos7 = base + (i + 7) as f64 * step;
            let b0 = pos0.floor();
            let b7 = pos7.floor();
            let min_base = (SINC_HALF - 1) as f64;
            if b0.is_finite() && b7.is_finite() && b0 >= min_base && b7 < x.len() as f64 {
                let b0_u = b0 as usize;
                let b7_u = b7 as usize;
                let start0 = b0_u - (SINC_HALF - 1);
                if b7_u == b0_u + 7 && start0.saturating_add(SINC_TAPS + 7) <= x.len() {
                    let s0 = (pos0 - b0) * INTERP_PHASES as f64;
                    let s7 = (pos7 - b7) * INTERP_PHASES as f64;
                    let q0 = (s0 as usize).min(INTERP_PHASES - 1);
                    let q7 = (s7 as usize).min(INTERP_PHASES - 1);
                    if q0 == q7 {
                        let alpha0 = (s0 - q0 as f64) as f32;
                        let win: &[f32; SINC_TAPS + 7] =
                            x[start0..start0 + SINC_TAPS + 7].try_into().unwrap();
                        let dst: &mut [f32; 8] = (&mut out[i..i + 8]).try_into().unwrap();
                        dot_lerp_32_x8(win, &table[q0], &table[q0 + 1], alpha0, d_alpha, dst);
                        i += 8;
                        continue;
                    }
                }
            }
        }
        out[i] = interpolate_with_table(x, len, base + i as f64 * step, table);
        i += 1;
    }
}

#[inline(always)]
fn interpolate_with_table(x: &[f32], len: i64, pos: f64, table: &SincTable) -> f32 {
    let base = pos.floor();
    let frac = pos - base;
    let base = base as i64;
    let scaled = frac * INTERP_PHASES as f64;
    let q = (scaled as usize).min(INTERP_PHASES - 1);
    let alpha = (scaled - q as f64) as f32;
    let w0 = &table[q];
    let w1 = &table[q + 1];

    let start = base - (SINC_HALF as i64 - 1);
    if start >= 0 && (start as usize) + SINC_TAPS <= x.len() {
        let src: &[f32; SINC_TAPS] = x[start as usize..start as usize + SINC_TAPS]
            .try_into()
            .unwrap();
        return dot_lerp_32(src, w0, w1, alpha);
    }

    let (mut a0, mut a1) = (0.0f32, 0.0f32);
    for i in 0..SINC_TAPS {
        let idx = start + i as i64;
        if idx >= 0 && idx < len {
            let s = x[idx as usize];
            a0 += s * w0[i];
            a1 += s * w1[i];
        }
    }
    a0 + alpha * (a1 - a0)
}

/// Value of `x` at fractional position `pos` (Hann-windowed sinc, zeros
/// outside the buffer). Uses a precomputed polyphase table with linear
/// interpolation between phases (zero trig calls per sample).
#[cfg(any(test, feature = "fixtures"))]
#[inline]
pub(crate) fn interpolate(x: &[f32], pos: f64) -> f32 {
    interpolate_with_table(x, x.len() as i64, pos, sinc_table())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn convolve_matches_direct_sum() {
        let a = [1.0, 2.0, 3.0];
        let b = [0.0, 1.0, 0.5];
        let c = convolve(&a, &b);
        let expected = [0.0, 1.0, 2.5, 4.0, 1.5];
        assert_eq!(c.len(), expected.len());
        for (x, y) in c.iter().zip(expected) {
            assert!((x - y).abs() < 1e-5, "{c:?}");
        }
    }

    #[test]
    fn gcc_phat_finds_integer_delay() {
        let mut rng = crate::synth::Rng::new(7);
        let reference: Vec<f32> = (0..8000).map(|_| rng.gaussian() as f32).collect();
        let mut signal = vec![0.0f32; 8000];
        signal[123..].copy_from_slice(&reference[..8000 - 123]);
        let c = gcc_phat(&reference, &signal, 1000).unwrap();
        assert!((c.lag - 123.0).abs() < 0.1, "{c:?}");
        assert!(c.peak > 0.5, "{c:?}");
        let back = gcc_phat(&signal, &reference, 1000).unwrap();
        assert!((back.lag + 123.0).abs() < 0.1, "{back:?}");
    }

    #[test]
    fn interpolate_hits_samples_and_midpoints() {
        let x: Vec<f32> = (0..200).map(|i| (i as f32 * 0.05).sin()).collect();
        assert_eq!(interpolate(&x, 50.0), x[50]);
        let mid = interpolate(&x, 100.5);
        let truth = (100.5f32 * 0.05).sin();
        assert!((mid - truth).abs() < 1e-3, "{mid} vs {truth}");
    }

    /// The per-call planning GCC-PHAT this crate used before [`Correlator`]:
    /// the equivalence reference.
    fn planned_per_call(reference: &[f32], signal: &[f32], max_lag: usize) -> Option<Correlation> {
        if reference.is_empty() || signal.is_empty() {
            return None;
        }
        let n = (reference.len() + signal.len()).next_power_of_two();
        let mut planner = FftPlanner::<f32>::new();
        let forward = planner.plan_fft_forward(n);
        let inverse = planner.plan_fft_inverse(n);
        let mut r = padded(reference, n);
        let mut s = padded(signal, n);
        forward.process(&mut r);
        forward.process(&mut s);
        let mut cross: Vec<Complex32> = s.iter().zip(&r).map(|(s, r)| s * r.conj()).collect();
        let mean_mag = cross.iter().map(|c| c.norm()).sum::<f32>() / n as f32;
        if mean_mag.is_nan() || mean_mag <= 0.0 {
            return None;
        }
        let floor = mean_mag * 1e-3;
        for c in &mut cross {
            let mag = c.norm().max(floor);
            *c /= mag;
        }
        inverse.process(&mut cross);
        let max_lag = max_lag.min(n / 2 - 1) as i64;
        let at = |lag: i64| -> f32 {
            let idx = if lag >= 0 {
                lag as usize
            } else {
                (n as i64 + lag) as usize
            };
            cross[idx].re / n as f32
        };
        let mut best_lag = 0i64;
        let mut best = f32::NEG_INFINITY;
        for lag in -max_lag..=max_lag {
            let v = at(lag);
            if v > best {
                best = v;
                best_lag = lag;
            }
        }
        let mut lag = best_lag as f64;
        if best_lag > -max_lag && best_lag < max_lag {
            let (ym, y0, yp) = (
                at(best_lag - 1) as f64,
                best as f64,
                at(best_lag + 1) as f64,
            );
            let denom = ym - 2.0 * y0 + yp;
            if denom < 0.0 {
                let delta = 0.5 * (ym - yp) / denom;
                if delta.abs() <= 0.5 {
                    lag += delta;
                }
            }
        }
        Some(Correlation {
            lag,
            peak: best.max(0.0),
        })
    }

    /// A delayed noise pair silenced over 16 000..24 000, and windows of
    /// equal lengths, the silent one, a shorter one, then the full length.
    fn windows() -> (Vec<f32>, Vec<f32>, Vec<(usize, usize)>) {
        let mut system = crate::synth::noise(48_000, -20.0, 51);
        let mut mic = crate::synth::noise(48_000, -70.0, 52);
        for (m, s) in mic[211..].iter_mut().zip(&system) {
            *m += 0.4 * s;
        }
        system[16_000..24_000].fill(0.0);
        let spans = vec![
            (0, 8_000),
            (8_000, 16_000),
            (16_000, 24_000),
            (24_000, 28_000),
            (40_000, 48_000),
        ];
        (system, mic, spans)
    }

    #[test]
    fn reused_correlator_equals_per_call_planning() {
        let (system, mic, spans) = windows();
        let mut correlator = Correlator::new();
        for (from, to) in spans {
            let (r, s) = (&system[from..to], &mic[from..to]);
            let reused = correlator.correlate(r, s, 1_000);
            let fresh = gcc_phat(r, s, 1_000);
            assert_eq!(reused, fresh, "{from}..{to}");
            let expected = planned_per_call(r, s, 1_000);
            match (reused, expected) {
                (Some(a), Some(b)) => {
                    assert!((a.lag - b.lag).abs() < 1e-5, "{from}..{to}: {a:?} vs {b:?}");
                    assert!(
                        (a.peak - b.peak).abs() < 1e-5,
                        "{from}..{to}: {a:?} vs {b:?}"
                    );
                }
                (None, None) => {}
                other => panic!("{from}..{to}: {other:?}"),
            }
        }
        // The silent window has no correlation; the others find the delay.
        let (r, s) = (&system[16_000..24_000], &mic[16_000..24_000]);
        assert_eq!(correlator.correlate(r, s, 1_000), None);
        let (r, s) = (&system[..8_000], &mic[..8_000]);
        let c = correlator.correlate(r, s, 1_000).unwrap();
        assert!((c.lag - 211.0).abs() < 0.1, "{c:?}");
        // Full-padded GCC-PHAT matches the per-call reference tightly even
        // when `max(ref, sig) + max_lag + 1` would fit in a smaller power of two.
        let (r, s) = (&system[..12_000], &mic[..12_000]);
        let reused = correlator.correlate(r, s, 1_000).unwrap();
        let full = planned_per_call(r, s, 1_000).unwrap();
        assert!(
            (reused.lag - full.lag).abs() < 1e-5,
            "{reused:?} vs {full:?}"
        );
        assert!(
            (reused.peak - full.peak).abs() < 1e-5,
            "{reused:?} vs {full:?}"
        );
        assert_eq!(correlator.correlate(&[], &mic[..10], 1_000), None);
    }

    #[test]
    fn gcc_phat_preserves_peak_under_full_padding_counterexample() {
        // Two-impulse sequence where shortening the FFT from 2^20 to 2^19
        // causes circular wrap-around in PHAT whitening to cancel the true-lag
        // peak to zero. Full `(ref + sig)` padding must retain the peak.
        let len = 480_000usize;
        let delay = 1_600usize;
        let mut reference = vec![0.0f32; len];
        let mut signal = vec![0.0f32; len];
        reference[0] = 1.0;
        reference[262_144] = 0.8;
        signal[delay] = 0.7;
        signal[262_144 + delay] = 1.0;

        let c = gcc_phat(&reference, &signal, 8_000).expect("gcc-phat peak");
        assert!((c.lag - delay as f64).abs() < 1e-2, "{c:?}");
        assert!(c.peak > 0.4, "expected strong peak ~0.48, got {c:?}");
    }

    #[test]
    fn gcc_phat_subnormal_cross_spectrum_stays_finite() {
        // 1) Cross-spectrum magnitudes around 4.5e-23 (whose f32 norm_sqr ~2e-45
        //    is subnormal): f64 norm calculation must preserve full precision
        //    so identical 6.7e-12 impulses produce a unit peak ~1.0.
        let mut ref_mid = vec![0.0f32; 256];
        let mut sig_mid = vec![0.0f32; 256];
        ref_mid[32] = 6.7e-12;
        sig_mid[32] = 6.7e-12;
        let c_mid = gcc_phat(&ref_mid, &sig_mid, 64).expect("mid subnormal peak");
        assert!(c_mid.lag.abs() < 1e-3, "{c_mid:?}");
        assert!(
            (c_mid.peak - 1.0).abs() < 1e-4,
            "expected unit peak ~1.0, got {c_mid:?}"
        );

        // 2) Tiny 1e-20 inputs produce ~1e-40 cross-spectrum magnitudes where
        //    `1.0f32 / denom` would overflow to +Inf; f64 whitening keeps the
        //    reciprocal finite so DC/Nyquist zeros never become NaN.
        let mut reference = vec![0.0f32; 256];
        let mut signal = vec![0.0f32; 256];
        reference[32] = 1e-20;
        signal[72] = 1e-20;

        let c = gcc_phat(&reference, &signal, 64).expect("finite peak");
        assert!(c.lag.is_finite() && (c.lag - 40.0).abs() < 1e-2, "{c:?}");
        assert!(c.peak.is_finite() && c.peak > 0.5, "{c:?}");

        // 3) Ultra-subnormal inputs where an f32 `floor = mean_mag * 1e-3`
        //    would underflow to 0.0 alongside exact-zero FFT bins (alternating
        //    +a/-a has DC=0): f64 floor stays strictly positive, avoiding NaN.
        let mut ref_ultra = vec![0.0f32; 64];
        let mut sig_ultra = vec![0.0f32; 64];
        ref_ultra[8] = 1e-21;
        ref_ultra[9] = -1e-21;
        sig_ultra[16] = 1e-21;
        sig_ultra[17] = -1e-21;
        let c_ultra = gcc_phat(&ref_ultra, &sig_ultra, 16).expect("ultra-subnormal peak");
        assert!(
            c_ultra.lag.is_finite() && (c_ultra.lag - 8.0).abs() < 1e-2,
            "{c_ultra:?}"
        );
        assert!(
            c_ultra.peak.is_finite() && c_ultra.peak > 0.5,
            "{c_ultra:?}"
        );
    }

    #[test]
    fn amplitude_correlation_shortened_fft_matches_direct_linear_correlation() {
        let (system, mic, _) = windows();
        let (r, s) = (&system[..12_000], &mic[..12_000]);
        let max_lag = 500usize;
        let mut correlator = Correlator::new();
        let fft_val = correlator
            .amplitude_correlation(r, s, 0, max_lag)
            .expect("amplitude correlation");
        let energy = |xs: &[f32]| xs.iter().map(|&x| f64::from(x).powi(2)).sum::<f64>();
        let scale = (energy(r) * energy(s)).sqrt();
        let mut direct = 0.0f64;
        for lag in 0..=max_lag {
            let dot: f64 = r[..r.len() - lag]
                .iter()
                .zip(&s[lag..])
                .map(|(&a, &b)| f64::from(a) * f64::from(b))
                .sum();
            direct = direct.max(dot.abs() / scale);
        }
        assert!(
            (fft_val - direct).abs() < 1e-5,
            "fft {fft_val} vs direct {direct}"
        );
    }

    #[test]
    fn welch_gcc_phat_matches_exact_delay_on_long_window() {
        let len = 480_000usize; // 30 s @ 16 kHz (exceeds single Welch block)
        let delay = 640usize;
        let system = crate::synth::noise(len, -20.0, 77);
        let mut mic = crate::synth::noise(len, -55.0, 78);
        for (m, s) in mic[delay..].iter_mut().zip(&system) {
            *m += 0.35 * s;
        }
        let mut corr = Correlator::new();
        let w = corr
            .correlate_welch(&system, &mic, 8_000)
            .expect("welch peak");
        assert!((w.lag - delay as f64).abs() < 0.05, "{w:?}");
        assert!(w.peak > 0.3, "{w:?}");
    }

    #[test]
    fn welch_gcc_phat_matches_exact_on_tone_echo_and_speakerphone_fixtures() {
        let rate = 16_000usize;
        let max_lag = rate / 2; // 500 ms -> block_len = 32_768 (2.048 s)
        let tone = |hz: f32, n: usize| {
            0.5 * (2.0 * std::f32::consts::PI * hz * n as f32 / rate as f32).sin()
        };
        let mut corr = Correlator::new();

        // 1) Independent tones (220 Hz system, 330 Hz mic after 1 s offset):
        // Welch must remain low-peak just like exact GCC-PHAT.
        let len = 6 * rate;
        let sys_tone: Vec<f32> = (0..len).map(|n| tone(220.0, n)).collect();
        let mut mic_indep = vec![0.0f32; len];
        for (n, m) in mic_indep.iter_mut().enumerate().skip(rate) {
            *m = tone(330.0, n);
        }
        let exact_indep = corr.correlate(&sys_tone, &mic_indep, max_lag);
        let welch_indep = corr.correlate_welch(&sys_tone, &mic_indep, max_lag);
        if let Some(w) = welch_indep {
            assert!(
                w.peak < 0.05,
                "spurious Welch peak on independent tones: {w:?} (exact: {exact_indep:?})"
            );
        }

        // 2) Delayed 220 Hz pure tone at 36 ms: a single sinusoid occupies one
        // narrow spectral bin, so neither exact GCC-PHAT nor Hann-windowed Welch
        // claims a broadband alignment lock above `min_peak = 0.05` (real echo
        // handling still cancels it via AEC render lead + amplitude correlation).
        let delay = 36 * rate / 1_000;
        let mut mic_echo = vec![0.0f32; len];
        for (m, s) in mic_echo[delay..].iter_mut().zip(&sys_tone) {
            *m = 0.5 * s;
        }
        let exact_echo = corr
            .correlate(&sys_tone, &mic_echo, max_lag)
            .expect("exact tone echo");
        let welch_echo = corr
            .correlate_welch(&sys_tone, &mic_echo, max_lag)
            .expect("welch tone echo");
        assert!(
            exact_echo.peak < 0.05 && welch_echo.peak < 0.05,
            "narrowband single tone should not exceed min_peak: exact={exact_echo:?} welch={welch_echo:?}"
        );

        // 3) 30 s realistic laptop speakerphone scene (far + near speech + room
        // impulse response + drift): Welch lag must closely match exact GCC-PHAT
        // and stay well above the `min_peak = 0.05` alignment threshold.
        let spec = crate::synth::EchoSceneSpec::laptop(30.0);
        let scene = crate::synth::echo_scene(&spec);
        let exact_scene = corr
            .correlate(&scene.system, &scene.mic, max_lag)
            .expect("exact speakerphone peak");
        let welch_scene = corr
            .correlate_welch(&scene.system, &scene.mic, max_lag)
            .expect("welch speakerphone peak");
        assert!(
            (welch_scene.lag - exact_scene.lag).abs() < 1.0,
            "speakerphone lag drift: welch={welch_scene:?} vs exact={exact_scene:?}"
        );
        assert!(
            welch_scene.peak > 0.05 && exact_scene.peak > 0.05,
            "speakerphone peak too low: welch={welch_scene:?} vs exact={exact_scene:?}"
        );
    }

    /// Non-default timing harness:
    /// `cargo test -p broscribe-dsp --release -- --ignored --nocapture bench_`.
    #[test]
    #[ignore = "benchmark; run explicitly with --ignored"]
    fn bench_alignment_windows_planner_reuse() {
        let rate = 16_000usize;
        let (window, count) = (30 * rate, 8);
        let system = crate::synth::noise(window * count, -20.0, 53);
        let mut mic = crate::synth::noise(window * count, -70.0, 54);
        for (m, s) in mic[600..].iter_mut().zip(&system) {
            *m += 0.3 * s;
        }
        let started = std::time::Instant::now();
        let per_call: Vec<_> = (0..count)
            .map(|i| {
                let span = i * window..(i + 1) * window;
                planned_per_call(&system[span.clone()], &mic[span], rate / 2)
            })
            .collect();
        let per_call_time = started.elapsed();
        let started = std::time::Instant::now();
        let mut correlator = Correlator::new();
        let reused: Vec<_> = (0..count)
            .map(|i| {
                let span = i * window..(i + 1) * window;
                correlator.correlate(&system[span.clone()], &mic[span], rate / 2)
            })
            .collect();
        let reused_time = started.elapsed();
        for (a, b) in reused.iter().zip(&per_call) {
            match (a, b) {
                (Some(a), Some(b)) => {
                    assert!((a.lag - b.lag).abs() < 1e-5, "{a:?} vs {b:?}");
                    assert!((a.peak - b.peak).abs() < 1e-5, "{a:?} vs {b:?}");
                }
                (None, None) => {}
                other => panic!("{other:?}"),
            }
        }
        eprintln!("{count} windows of 30 s: per call {per_call_time:?}, reused {reused_time:?}");
    }

    #[test]
    fn overlap_save_convolve_matches_direct_for_long_and_odd_sizes() {
        let mut rng = crate::synth::Rng::new(91);
        // > 131,072 samples with a 513-tap kernel exercises multi-block,
        // parallel overlap-save and odd block pairing.
        let x: Vec<f32> = (0..150_003).map(|_| rng.gaussian() as f32 * 0.25).collect();
        let h: Vec<f32> = (0..513).map(|_| rng.gaussian() as f32 * 0.1).collect();
        let got = convolve(&x, &h);
        assert_eq!(got.len(), x.len() + h.len() - 1);
        // Spot-check start, block boundaries, interior, and convolution tail.
        let probes = [
            0usize,
            1,
            511,
            512,
            513,
            3_583,
            3_584,
            3_585,
            7_167,
            7_168,
            75_000,
            149_999,
            150_002,
            got.len() - 2,
            got.len() - 1,
        ];
        for idx in probes {
            let mut sum = 0.0f64;
            let j_lo = (idx + 1).saturating_sub(x.len());
            let j_hi = (idx + 1).min(h.len());
            for j in j_lo..j_hi {
                sum += f64::from(x[idx - j]) * f64::from(h[j]);
            }
            assert!(
                (f64::from(got[idx]) - sum).abs() < 1e-4,
                "idx {idx}: got {} vs direct {sum}",
                got[idx]
            );
        }
        // Commutative when kernel is passed first.
        let swapped = convolve(&h, &x);
        assert_eq!(got, swapped);
    }

    #[test]
    fn partitioned_amplitude_correlation_matches_single_fft_exactly() {
        let mut rng = crate::synth::Rng::new(92);
        // 80,000 samples (> 32,768 partitioned threshold) with masked zero blocks
        // to exercise both block accumulation and zero-block skipping.
        let len = 80_000usize;
        let reference: Vec<f32> = (0..len).map(|_| rng.gaussian() as f32).collect();
        let mut signal = vec![0.0f32; len];
        let delay = 731usize;
        for i in delay..len {
            signal[i] = 0.35 * reference[i - delay] + 0.05 * rng.gaussian() as f32;
        }
        // Zero out an entire middle block.
        signal[20_000..45_000].fill(0.0);

        let energy = |xs: &[f32]| xs.iter().map(|&v| f64::from(v) * f64::from(v)).sum::<f64>();
        let scale = (energy(&reference) * energy(&signal)).sqrt();

        for (min_lag, max_lag) in [(144isize, 8_000usize), (-2_000, 2_000), (0, 1_500)] {
            let mut corr_part = Correlator::new();
            let part = corr_part
                .amplitude_correlation_with_scale(&reference, &signal, min_lag, max_lag, scale)
                .expect("partitioned");

            // Direct single-FFT baseline via `cross_spectrum`.
            let mut corr_full = Correlator::new();
            let n = corr_full
                .cross_spectrum(&reference, &signal, max_lag, false, false)
                .unwrap();
            let half = n / 2;
            corr_full.inverse_real(n);
            let max_i = max_lag.min(half - 1) as isize;
            let min_i = min_lag.max(-max_i);
            let mut best = 0.0f64;
            for lag in min_i..=max_i {
                best = best.max(f64::from(real_at(&corr_full.cross[..half], n, lag)).abs());
            }
            let direct = best / (half as f64 * scale);
            assert!(
                (part - direct).abs() < 1e-5,
                "lags [{min_lag}..={max_lag}]: partitioned {part} != direct {direct}"
            );
        }
    }
}
