//! FFT convolution, GCC-PHAT cross-correlation and fractional interpolation.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};

use rustfft::num_complex::Complex32;
use rustfft::{Fft, FftPlanner};

/// Linear convolution of `a` and `b` (length `a.len() + b.len() - 1`) via FFT.
pub fn convolve(a: &[f32], b: &[f32]) -> Vec<f32> {
    if a.is_empty() || b.is_empty() {
        return Vec::new();
    }
    let out_len = a.len() + b.len() - 1;
    let n = out_len.next_power_of_two();
    let mut planner = FftPlanner::<f32>::new();
    let forward = planner.plan_fft_forward(n);
    let inverse = planner.plan_fft_inverse(n);
    let mut x = padded(a, n);
    let mut y = padded(b, n);
    forward.process(&mut x);
    forward.process(&mut y);
    for (p, q) in x.iter_mut().zip(&y) {
        *p *= *q;
    }
    inverse.process(&mut x);
    let scale = 1.0 / n as f32;
    x[..out_len].iter().map(|c| c.re * scale).collect()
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
    inverse_half: Arc<dyn Fft<f32>>,
    /// Twiddle factors `exp(+i * 2*pi*k / len)` for `k = 0..len/2`, used to
    /// unpack the Hermitian cross-spectrum into a half-length real IFFT.
    twiddles: Vec<Complex32>,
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
    scratch: Vec<Complex32>,
}

impl Correlator {
    pub(crate) fn new() -> Self {
        Self {
            plans: None,
            cross: Vec::new(),
            scratch: Vec::new(),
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
        let (n, mag_sum) = self.cross_spectrum(reference, signal, max_lag, true)?;
        let half = n / 2;
        let mean_mag = mag_sum / n as f64;
        if !mean_mag.is_finite() || mean_mag <= 0.0 {
            return None;
        }
        // Magnitude floor: bins with almost no energy carry noise only, so
        // they are not lifted to unit weight. Computing `1.0 / denom` in `f64`
        // keeps even subnormal `f32` cross-spectra exact and finite without a
        // separate `Vec<f64>` magnitude buffer.
        let floor = mean_mag * 1e-3;
        for c in &mut self.cross[..=half] {
            let (re, im) = (f64::from(c.re), f64::from(c.im));
            let inv = 1.0 / (re * re + im * im).sqrt().max(floor);
            c.re = (re * inv) as f32;
            c.im = (im * inv) as f32;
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

    /// Maximum absolute amplitude correlation over the allowed lags.
    /// Callers centre the inputs before masking. The full-window energies
    /// keep partial overlap from inflating the evidence at large lags.
    pub(crate) fn amplitude_correlation(
        &mut self,
        reference: &[f32],
        signal: &[f32],
        min_lag: isize,
        max_lag: usize,
    ) -> Option<f64> {
        let energy = |samples: &[f32]| samples.iter().map(|&x| f64::from(x).powi(2)).sum::<f64>();
        let scale = (energy(reference) * energy(signal)).sqrt();
        if !scale.is_finite() || scale <= 0.0 {
            return None;
        }
        let (n, _) = self.cross_spectrum(reference, signal, max_lag, false)?;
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
    ) -> Option<(usize, f64)> {
        if reference.is_empty()
            || signal.is_empty()
            || !reference.iter().any(|&x| x != 0.0)
            || !signal.iter().any(|&x| x != 0.0)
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
        let c0 = Complex32::new(z0.im * z0.re, 0.0);
        self.cross[0] = c0;
        let zh = self.cross[half];
        let ch = Complex32::new(zh.im * zh.re, 0.0);
        self.cross[half] = ch;
        let mut mag_sum = if full_pad {
            f64::from(c0.re).abs() + f64::from(ch.re).abs()
        } else {
            0.0
        };
        for k in 1..half {
            let zk = self.cross[k];
            let znk = self.cross[n - k].conj();
            let r_k = (zk + znk) * 0.5;
            let s_k = Complex32::new(0.5 * (zk.im - znk.im), -0.5 * (zk.re - znk.re));
            let c = s_k * r_k.conj();
            self.cross[k] = c;
            if full_pad {
                let (re, im) = (f64::from(c.re), f64::from(c.im));
                mag_sum += 2.0 * (re * re + im * im).sqrt();
            }
        }
        Some((n, mag_sum))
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

        // Pair k with half - k in-place using twiddles[half - k] = -twiddles[k].conj().
        for k in 1..quarter {
            let xk = self.cross[k];
            let xmk = self.cross[half - k];
            let tw = twiddles[k];
            self.cross[k] = unpack_pair(xk, xmk, tw);
            self.cross[half - k] = unpack_pair(xmk, xk, Complex32::new(-tw.re, tw.im));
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

/// 8-lane unrolled dual dot product over `SINC_TAPS = 32` (`4 × 8` lanes, no
/// remainder) so LLVM auto-vectorizes to NEON/AVX2 FMA instructions.
#[inline(always)]
fn dot_lerp_32(
    src: &[f32; SINC_TAPS],
    w0: &[f32; SINC_TAPS],
    w1: &[f32; SINC_TAPS],
    alpha: f32,
) -> f32 {
    let mut acc0 = [0.0f32; 8];
    let mut acc1 = [0.0f32; 8];
    let mut i = 0usize;
    while i < SINC_TAPS {
        for lane in 0..8 {
            let s = src[i + lane];
            acc0[lane] += s * w0[i + lane];
            acc1[lane] += s * w1[i + lane];
        }
        i += 8;
    }
    let a0 =
        ((acc0[0] + acc0[1]) + (acc0[2] + acc0[3])) + ((acc0[4] + acc0[5]) + (acc0[6] + acc0[7]));
    let a1 =
        ((acc1[0] + acc1[1]) + (acc1[2] + acc1[3])) + ((acc1[4] + acc1[5]) + (acc1[6] + acc1[7]));
    a0 + alpha * (a1 - a0)
}

/// Vertical 8-output windowed-sinc interpolation over a contiguous interior
/// window sharing a single phase index `q` (`x[start..start + SINC_TAPS + 7]`):
/// eliminates horizontal SIMD reductions and broadcasts each tap weight across
/// 8 contiguous output samples at once.
#[inline(always)]
fn dot_lerp_32_x8(
    x: &[f32],
    w0: &[f32; SINC_TAPS],
    w1: &[f32; SINC_TAPS],
    alphas: [f32; 8],
    out: &mut [f32; 8],
) {
    let mut a0 = [0.0f32; 8];
    let mut a1 = [0.0f32; 8];
    for t in 0..SINC_TAPS {
        let wt0 = w0[t];
        let wt1 = w1[t];
        let xs = &x[t..t + 8];
        for lane in 0..8 {
            let s = xs[lane];
            a0[lane] += s * wt0;
            a1[lane] += s * wt1;
        }
    }
    for lane in 0..8 {
        out[lane] = a0[lane] + alphas[lane] * (a1[lane] - a0[lane]);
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
                        let qf = q0 as f64;
                        let mut alphas = [0.0f32; 8];
                        for (k, slot) in alphas.iter_mut().enumerate() {
                            let pos = base + (i + k) as f64 * step;
                            let frac = pos - (b0 + k as f64);
                            *slot = (frac * INTERP_PHASES as f64 - qf) as f32;
                        }
                        let dst: &mut [f32; 8] = (&mut out[i..i + 8]).try_into().unwrap();
                        dot_lerp_32_x8(
                            &x[start0..start0 + SINC_TAPS + 7],
                            &table[q0],
                            &table[q0 + 1],
                            alphas,
                            dst,
                        );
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
}
