//! Streaming band-limited resampler with an arbitrary ratio, used to bring
//! each journal segment from its (skew-corrected) device rate to the common
//! timeline rate, and by the daemon to feed 16 kHz to the live preview.
//!
//! Windowed sinc (Blackman) read from an oversampled polyphase table with
//! linear interpolation between phases. The kernel is centred on each output
//! instant, so resampling adds no delay. An exact 1:1 ratio is a copy.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};

/// Zero crossings of the sinc on each side.
const ZERO_CROSSINGS: usize = 16;
/// Table entries per input sample.
const PHASES: usize = 256;
/// Maximum number of immutable polyphase kernels kept in the process cache.
const MAX_CACHED_KERNELS: usize = 32;

struct CachedKernel {
    passthrough: bool,
    rational: Option<(u64, u64)>,
    half: usize,
    stride: usize,
    poly: Arc<[f32]>,
}

type KernelCacheMap = HashMap<(u64, u64), Arc<CachedKernel>>;

static KERNEL_CACHE: LazyLock<Mutex<KernelCacheMap>> = LazyLock::new(|| Mutex::new(HashMap::new()));

fn build_or_cached_kernel(in_rate: f64, out_rate: f64) -> Arc<CachedKernel> {
    let key = (in_rate.to_bits(), out_rate.to_bits());
    {
        let cache = KERNEL_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(k) = cache.get(&key) {
            return Arc::clone(k);
        }
    }
    let step = in_rate / out_rate;
    let passthrough = (step - 1.0).abs() < 1e-12;
    let rational = (!passthrough).then(|| exact_rational(step)).flatten();
    // Cut-off as a fraction of the input Nyquist frequency.
    let fc = 0.95 * (1.0 / step).min(1.0);
    let half = if passthrough {
        0
    } else {
        (ZERO_CROSSINGS as f64 / fc).ceil() as usize
    };
    let taps = 2 * half;
    let stride = taps.next_multiple_of(16);
    let poly: Arc<[f32]> = if passthrough {
        Arc::from([])
    } else if matches!(rational, Some((_, 1))) {
        // Exact integer step lands on `frac == 0` (`q == PHASES`) for every
        // output sample: `idx = (k + 1) * PHASES`, `t = (k + 1) - half`.
        let half_f = half as f64;
        let mut row = vec![0.0f32; stride];
        for (k, slot) in row.iter_mut().take(taps.saturating_sub(1)).enumerate() {
            let t = (k + 1) as f64 - half_f;
            *slot = blackman_sinc_weight(t, fc, half_f);
        }
        Arc::from(row)
    } else {
        let max_idx = taps * PHASES;
        let mid_idx = half * PHASES;
        let half_f = half as f64;
        let inv_phases = 1.0 / PHASES as f64;
        // Even symmetry around `t = 0`: `w(max_idx - idx) == w(idx)` halves
        // trigonometric evaluations during construction.
        let mut half_weights = Vec::with_capacity(mid_idx + 1);
        for idx in 0..=mid_idx {
            let t = idx as f64 * inv_phases - half_f;
            half_weights.push(blackman_sinc_weight(t, fc, half_f));
        }
        let sample_weight = |idx: usize| -> f32 {
            if idx < max_idx {
                half_weights[idx.min(max_idx - idx)]
            } else {
                0.0
            }
        };
        if let Some((num, den)) = rational {
            // Pre-interpolate each exact rational phase `m = 0..den` from
            // the 256-phase table so outputs match the general table within
            // floating-point rounding while cutting runtime FMAs in half.
            let den_usize = den as usize;
            let mut poly = vec![0.0f32; den_usize * stride];
            for m in 0..den_usize {
                let frac = ((m as u64 * num) % den) as f64 / den as f64;
                let u = ((1.0 - frac) * PHASES as f64).clamp(0.0, PHASES as f64);
                let q = u.floor() as usize;
                let row = &mut poly[m * stride..m * stride + taps];
                if q >= PHASES {
                    for (k, slot) in row.iter_mut().enumerate() {
                        *slot = sample_weight(k * PHASES + PHASES);
                    }
                } else {
                    let f = (u - q as f64) as f32;
                    let one_minus_f = 1.0 - f;
                    for (k, slot) in row.iter_mut().enumerate() {
                        let w0 = sample_weight(k * PHASES + q);
                        let w1 = sample_weight(k * PHASES + q + 1);
                        *slot = w0 * one_minus_f + w1 * f;
                    }
                }
            }
            Arc::from(poly)
        } else {
            let mut poly = vec![0.0f32; (PHASES + 1) * stride];
            for q in 0..=PHASES {
                let row = &mut poly[q * stride..q * stride + taps];
                for (k, slot) in row.iter_mut().enumerate() {
                    *slot = sample_weight(k * PHASES + q);
                }
            }
            Arc::from(poly)
        }
    };
    let kernel = Arc::new(CachedKernel {
        passthrough,
        rational,
        half,
        stride,
        poly,
    });
    // Cache exact/standard rate pairs (`passthrough`, integer, or small rational
    // ratios) so arbitrary skew-corrected fractional rates never evict them.
    if passthrough || rational.is_some() {
        let mut cache = KERNEL_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if cache.len() >= MAX_CACHED_KERNELS {
            cache.clear();
        }
        return Arc::clone(cache.entry(key).or_insert(kernel));
    }
    kernel
}

pub struct Resampler {
    /// Input samples per output sample.
    step: f64,
    passthrough: bool,
    /// Exact rational ratio `num / den` with `den <= PHASES` (e.g. `3 / 1` for
    /// 48 kHz -> 16 kHz, `441 / 160` for 44.1 kHz -> 16 kHz): `poly` stores
    /// `den` pre-interpolated rows of length `stride`, halving FMAs and
    /// eliminating per-sample lerp.
    rational: Option<(u64, u64)>,
    /// Kernel half-width in input samples (`taps = 2 * half`).
    half: usize,
    /// Row stride in `poly`: `(2 * half).next_multiple_of(16)` with trailing
    /// zero weights so interior dot products run in pure 16-lane FMA chunks
    /// with no scalar remainder loop.
    stride: usize,
    /// Polyphase kernel rows of length `stride` (shared via `Arc` for cached rates).
    poly: Arc<[f32]>,
    buf: Vec<f32>,
    /// Index of the first live sample in `buf`.
    head: usize,
    /// Absolute input index of `buf[head]`.
    buf_start: u64,
    /// Input samples received.
    fed: u64,
    /// Output samples produced.
    produced: u64,
    ended: bool,
}

/// Finds an exact rational `num / den` matching `step` with `den <= PHASES`
/// (e.g. `3 / 1` for 48 kHz -> 16 kHz, `441 / 160` for 44.1 kHz -> 16 kHz).
fn exact_rational(step: f64) -> Option<(u64, u64)> {
    if !step.is_finite() || step <= 0.0 || step > 1e6 {
        return None;
    }
    for den in 1..=(PHASES as u64) {
        let scaled = step * den as f64;
        let num = scaled.round();
        // A whole step has one row for every output, so a clock fitted a hair
        // off it must keep interpolating.
        let tolerance = if den == 1 { 1e-12 } else { 1e-11 };
        if num >= 1.0 && (scaled - num).abs() < tolerance {
            return Some((num as u64, den));
        }
    }
    None
}

#[inline]
fn blackman_sinc_weight(t: f64, fc: f64, half_f: f64) -> f32 {
    let x = fc * t;
    let sinc = if x.abs() < 1e-12 {
        1.0
    } else {
        (std::f64::consts::PI * x).sin() / (std::f64::consts::PI * x)
    };
    let u = t / half_f;
    let window = 0.42
        + 0.5 * (std::f64::consts::PI * u).cos()
        + 0.08 * (2.0 * std::f64::consts::PI * u).cos();
    (fc * sinc * window) as f32
}

impl Resampler {
    /// Converts from `in_rate` to `out_rate` (both in Hz, may be fractional
    /// for skew-corrected rates).
    pub fn new(in_rate: f64, out_rate: f64) -> Self {
        let step = in_rate / out_rate;
        let kernel = build_or_cached_kernel(in_rate, out_rate);
        Self {
            step,
            passthrough: kernel.passthrough,
            rational: kernel.rational,
            half: kernel.half,
            stride: kernel.stride,
            poly: Arc::clone(&kernel.poly),
            buf: Vec::new(),
            head: 0,
            buf_start: 0,
            fed: 0,
            produced: 0,
            ended: false,
        }
    }

    /// Forgets every input and output, keeping the kernel table and buffer
    /// capacity: the next input is resampled exactly as by a new resampler
    /// for the same rates.
    pub fn reset(&mut self) {
        self.buf.clear();
        self.head = 0;
        self.buf_start = 0;
        self.fed = 0;
        self.produced = 0;
        self.ended = false;
    }

    /// Resamples `input` as one whole signal into `out` (replacing its
    /// contents), exactly as [`resample`] does: [`Self::output_len`] samples
    /// anchored at the first input sample. Reuses this resampler's kernel
    /// directly over `input` without copying into the streaming ring buffer.
    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        self.reset();
        out.clear();
        if self.passthrough {
            out.extend_from_slice(input);
            self.fed = input.len() as u64;
            self.produced = input.len() as u64;
            self.ended = true;
            return;
        }
        let len = self.output_len(input.len() as u64) as usize;
        out.resize(len, 0.0);
        self.fed = input.len() as u64;
        self.ended = true;
        let workers = if len >= 65_536 && input.len() >= 131_072 {
            std::thread::available_parallelism()
                .map_or(1, |n| n.get())
                .clamp(1, 8)
                .min(len / 16_384)
        } else {
            1
        };
        if workers <= 1 {
            let mut produced = 0u64;
            let filled =
                self.pull_from_slice(input, 0, input.len() as i64, true, &mut produced, out);
            self.produced = produced;
            out.truncate(filled);
        } else {
            let per_worker = len.div_ceil(workers);
            let input_len = input.len() as i64;
            let resampler = &*self;
            std::thread::scope(|s| {
                for (idx, chunk) in out.chunks_mut(per_worker).enumerate() {
                    let start = (idx * per_worker) as u64;
                    s.spawn(move || {
                        let mut produced = start;
                        let filled = resampler.pull_from_slice(
                            input,
                            0,
                            input_len,
                            true,
                            &mut produced,
                            chunk,
                        );
                        debug_assert_eq!(filled, chunk.len());
                    });
                }
            });
            self.produced = len as u64;
        }
    }

    /// Output length for `input_frames` input samples.
    pub fn output_len(&self, input_frames: u64) -> u64 {
        (input_frames as f64 / self.step).round() as u64
    }

    pub fn push(&mut self, input: &[f32]) {
        self.buf.extend_from_slice(input);
        self.fed += input.len() as u64;
    }

    /// No more input: missing samples after the end read as zero.
    pub fn finish(&mut self) {
        self.ended = true;
    }

    /// Core polyphase pull operating directly on any borrowed input slice
    /// representing `[buf_start .. buf_start + slice.len())`.
    fn pull_from_slice(
        &self,
        slice: &[f32],
        buf_start: i64,
        fed: i64,
        ended: bool,
        produced: &mut u64,
        out: &mut [f32],
    ) -> usize {
        let half = self.half as i64;
        let taps = 2 * self.half;
        let stride = self.stride;
        let buf_end = buf_start + slice.len() as i64;
        // The last base whose full `stride` window lies inside `slice` and,
        // before the end, inside the fed input.
        let max_interior_base = buf_end - half - 1 - (stride - taps) as i64;
        let max_interior_base = if ended {
            max_interior_base
        } else {
            max_interior_base.min(fed - half - 1)
        };
        let row = |q: usize| &self.poly[q * stride..(q + 1) * stride];
        // One phase row against the window that starts at `first`. Samples
        // outside `slice` read as zero.
        let edge = |first: i64, weights: &[f32]| {
            let lo = (buf_start - first).clamp(0, taps as i64) as usize;
            let hi = (buf_end - first).clamp(0, taps as i64) as usize;
            if lo < hi {
                let off = (first + lo as i64 - buf_start) as usize;
                dot(&slice[off..off + (hi - lo)], &weights[lo..hi])
            } else {
                0.0
            }
        };
        let mut n = 0;
        let mut prod = *produced;
        if let Some((num, den)) = self.rational {
            // Incremental integer steps replace per-sample `u128` division
            // (`___udivti3`) while remaining bit-for-bit identical for all
            // `prod >= 0` (`rem < den <= 256` never overflows).
            let (q_step, r_step) = ((num / den) as i64, num % den);
            let next = |(phase, base, rem): (usize, i64, u64)| {
                let phase = if phase + 1 == den as usize {
                    0
                } else {
                    phase + 1
                };
                let rem = rem + r_step;
                if rem >= den {
                    (phase, base + q_step + 1, rem - den)
                } else {
                    (phase, base + q_step, rem)
                }
            };
            let at = prod as u128 * num as u128;
            let (den_u, mut phase) = (den as u128, (prod % den) as usize);
            let (mut base, mut rem) = ((at / den_u) as i64, (at % den_u) as u64);
            while n < out.len() {
                let first = base + 1 - half;
                if first >= buf_start && base <= max_interior_base {
                    if den == 1 {
                        // The usual 48 kHz -> 16 kHz: one row, no phase to track.
                        let run = ((max_interior_base - base) / q_step + 1) as usize;
                        let run = run.min(out.len() - n);
                        let windows = slice[(first - buf_start) as usize..].windows(stride);
                        for (slot, window) in out[n..n + run]
                            .iter_mut()
                            .zip(windows.step_by(num as usize))
                        {
                            *slot = dot_padded(window, row(0));
                        }
                        n += run;
                        base += run as i64 * q_step;
                        continue;
                    }
                    while n < out.len() && base <= max_interior_base {
                        let off = (base + 1 - half - buf_start) as usize;
                        out[n] = dot_padded(&slice[off..off + stride], row(phase));
                        n += 1;
                        (phase, base, rem) = next((phase, base, rem));
                    }
                    continue;
                }
                if !ended && base + half >= fed {
                    break;
                }
                out[n] = edge(first, row(phase));
                n += 1;
                (phase, base, rem) = next((phase, base, rem));
            }
            *produced = prod + n as u64;
            return n;
        }

        // When `step` is close to a small integer (e.g. skew-corrected
        // 48 kHz -> 16 kHz where `step ≈ 3.00015`), batch 8 consecutive outputs
        // sharing phase index `q` so each weight row is read from L1 once per
        // 8 outputs instead of alternating two rows per sample.
        let nearest_step = self.step.round();
        let near_int_step = (self.step - nearest_step).abs() < 0.01 && nearest_step >= 1.0;
        let k_step = nearest_step as i64;
        while n < out.len() {
            let p = prod as f64 * self.step;
            let base = p.floor() as i64;
            let first = base + 1 - half;
            let interior = base <= max_interior_base && first >= buf_start;
            if !interior && !ended && base + half >= fed {
                break;
            }
            let u = ((1.0 - (p - base as f64)) * PHASES as f64).max(0.0);
            let q = (u as usize).min(PHASES);
            if interior && near_int_step && q < PHASES && n + 8 <= out.len() {
                let p7 = (prod + 7) as f64 * self.step;
                let base7 = p7.floor() as i64;
                let u7 = ((1.0 - (p7 - base7 as f64)) * PHASES as f64).max(0.0);
                if base7 <= max_interior_base
                    && base7 == base + 7 * k_step
                    && (u7 as usize).min(PHASES) == q
                {
                    let (w0, w1) = (row(q), row(q + 1));
                    let off0 = (first - buf_start) as usize;
                    let window = |k: usize| {
                        let off = off0 + k * k_step as usize;
                        &slice[off..off + stride]
                    };
                    let s0: [f32; 8] = std::array::from_fn(|k| dot_padded(window(k), w0));
                    for (k, &v0) in s0.iter().enumerate() {
                        let v1 = dot_padded(window(k), w1);
                        let pk = (prod + k as u64) as f64 * self.step;
                        let uk = ((1.0 - (pk - (base + k as i64 * k_step) as f64)) * PHASES as f64)
                            .max(0.0);
                        let f = (uk - q as f64) as f32;
                        out[n + k] = v0 * (1.0 - f) + v1 * f;
                    }
                    n += 8;
                    prod += 8;
                    continue;
                }
            }
            let one = |weights: &[f32]| {
                if interior {
                    let off = (first - buf_start) as usize;
                    dot_padded(&slice[off..off + stride], weights)
                } else {
                    edge(first, weights)
                }
            };
            out[n] = if q >= PHASES {
                one(row(PHASES))
            } else {
                let f = (u - q as f64) as f32;
                one(row(q)) * (1.0 - f) + one(row(q + 1)) * f
            };
            n += 1;
            prod += 1;
        }
        *produced = prod;
        n
    }

    /// Fills `out` with as many output samples as the input allows; returns
    /// the count.
    pub fn pull(&mut self, out: &mut [f32]) -> usize {
        if self.passthrough {
            let avail = self.buf.len() - self.head;
            let n = out.len().min(avail);
            out[..n].copy_from_slice(&self.buf[self.head..self.head + n]);
            self.head += n;
            self.buf_start += n as u64;
            self.produced += n as u64;
            self.compact();
            return n;
        }
        let buf_start = self.buf_start as i64;
        let mut produced = self.produced;
        let n = self.pull_from_slice(
            &self.buf[self.head..],
            buf_start,
            self.fed as i64,
            self.ended,
            &mut produced,
            out,
        );
        self.produced = produced;
        // Forget input no future output can reach.
        let keep_from = (self.produced as f64 * self.step).floor() as i64 - self.half as i64;
        if keep_from > buf_start {
            let drop = ((keep_from - buf_start) as usize).min(self.buf.len() - self.head);
            self.head += drop;
            self.buf_start += drop as u64;
            self.compact();
        }
        n
    }

    fn compact(&mut self) {
        if self.head == 0 {
            return;
        }
        if self.head >= self.buf.len() {
            self.buf.clear();
            self.head = 0;
        } else if self.head >= 4096 && self.head * 2 >= self.buf.len() {
            let rem = self.buf.len() - self.head;
            self.buf.copy_within(self.head.., 0);
            self.buf.truncate(rem);
            self.head = 0;
        }
    }
}

#[inline(always)]
fn fmadd(a: f32, b: f32, c: f32) -> f32 {
    // Only emit hardware FMA when supported; baseline x86_64 builds without
    // `+fma` otherwise lower `mul_add` to scalar `fmaf` calls.
    #[cfg(any(target_arch = "aarch64", target_feature = "fma"))]
    {
        a.mul_add(b, c)
    }
    #[cfg(not(any(target_arch = "aarch64", target_feature = "fma")))]
    {
        a * b + c
    }
}

#[inline]
fn dot_padded(samples: &[f32], weights: &[f32]) -> f32 {
    let (s_chunks, _) = samples.as_chunks::<16>();
    let (w_chunks, _) = weights.as_chunks::<16>();
    let mut acc = [0.0f32; 16];
    for (sc, wc) in s_chunks.iter().zip(w_chunks) {
        for lane in 0..16 {
            acc[lane] = fmadd(sc[lane], wc[lane], acc[lane]);
        }
    }
    let s0 = ((acc[0] + acc[1]) + (acc[2] + acc[3])) + ((acc[4] + acc[5]) + (acc[6] + acc[7]));
    let s1 =
        ((acc[8] + acc[9]) + (acc[10] + acc[11])) + ((acc[12] + acc[13]) + (acc[14] + acc[15]));
    s0 + s1
}

#[inline]
fn dot(samples: &[f32], weights: &[f32]) -> f32 {
    let n = samples.len().min(weights.len());
    let (s_chunks, s_rem) = samples[..n].as_chunks::<16>();
    let (w_chunks, w_rem) = weights[..n].as_chunks::<16>();
    let mut acc = [0.0f32; 16];
    for (sc, wc) in s_chunks.iter().zip(w_chunks) {
        for lane in 0..16 {
            acc[lane] = fmadd(sc[lane], wc[lane], acc[lane]);
        }
    }
    for (lane, (&s, &w)) in s_rem.iter().zip(w_rem).enumerate() {
        acc[lane] = fmadd(s, w, acc[lane]);
    }
    let s0 = ((acc[0] + acc[1]) + (acc[2] + acc[3])) + ((acc[4] + acc[5]) + (acc[6] + acc[7]));
    let s1 =
        ((acc[8] + acc[9]) + (acc[10] + acc[11])) + ((acc[12] + acc[13]) + (acc[14] + acc[15]));
    s0 + s1
}

/// Resamples a whole buffer. Converting many blocks at one rate, keep a
/// [`Resampler`] and use [`Resampler::process`] instead.
pub fn resample(input: &[f32], in_rate: f64, out_rate: f64) -> Vec<f32> {
    let mut out = Vec::new();
    Resampler::new(in_rate, out_rate).process(input, &mut out);
    out
}

/// Rate every speech model runs at (16 kHz mono).
pub const TARGET_RATE: u32 = 16_000;

/// Upper bound on input sample rates accepted by [`Resample16k`] so a malformed
/// media header cannot force a multi-gigabyte polyphase table.
const MAX_RESAMPLE_RATE: u32 = 768_000;

/// Cap on upfront `reserve_hint` pre-allocation (2 hours @ 16 kHz ≈ 440 MiB)
/// so a malformed duration header cannot trigger an OOM before decode starts,
/// while still avoiding Vec doubling on normal long meetings.
const MAX_RESERVE_16K_SAMPLES: usize = 2 * 3600 * TARGET_RATE as usize;

/// Streams decoded or captured mono audio through [`Resampler`] to 16 kHz
/// (pass-through when already 16 kHz). Shared by media decoding and live
/// dictation capture.
pub struct Resample16k {
    rate: Option<u32>,
    resampler: Option<Resampler>,
    scratch: Vec<f32>,
    /// Source-rate samples received in the current rate segment.
    received: u64,
    /// Duration of prior segments before a mid-stream sample-rate change.
    prior_emitted_s: f64,
    /// Samples converted before the current rate segment.
    segment_out_base: usize,
    /// Converted samples [`Self::discard_output`] forgot.
    discarded: usize,
    max_out_samples: Option<usize>,
    out: Vec<f32>,
}

impl Default for Resample16k {
    fn default() -> Self {
        Self::new()
    }
}

impl Resample16k {
    pub fn new() -> Self {
        Self {
            rate: None,
            resampler: None,
            scratch: Vec::new(),
            received: 0,
            prior_emitted_s: 0.0,
            segment_out_base: 0,
            discarded: 0,
            max_out_samples: None,
            out: Vec::new(),
        }
    }

    /// Caps emitted 16 kHz output to at most `max` samples; samples beyond the
    /// cap are discarded without growing the buffer or running further
    /// resampling work.
    pub fn set_max_out_samples(&mut self, max: usize) {
        self.max_out_samples = Some(max);
        if self.out.len() > max {
            self.out.truncate(max);
        }
    }

    /// Currently available 16 kHz mono samples.
    pub fn output(&self) -> &[f32] {
        &self.out
    }

    /// Forgets the samples converted so far: a sink that needs only parts of
    /// a long stream copies them from [`Self::output`] first. Not together
    /// with [`Self::set_max_out_samples`], which counts only what is held.
    pub fn discard_output(&mut self) {
        self.discarded += self.out.len();
        self.out.clear();
    }

    /// Takes the accumulated 16 kHz mono buffer without copying.
    pub fn take_samples(&mut self) -> Vec<f32> {
        std::mem::take(&mut self.out)
    }

    /// Restores a previously taken sample buffer (for deferred retry paths).
    pub fn set_samples(&mut self, samples: Vec<f32>) {
        self.out = samples;
    }

    /// Duration of source-rate audio received so far.
    pub fn emitted_s(&self) -> Option<f64> {
        let rate = self.rate.filter(|r| *r > 0)?;
        Some(self.prior_emitted_s + self.received as f64 / f64::from(rate))
    }

    fn drain_resampler(&mut self) {
        let Some(resampler) = self.resampler.as_mut() else {
            return;
        };
        if self.scratch.is_empty() {
            self.scratch.resize(4096, 0.0);
        }
        let mut hit_cap = false;
        loop {
            let n = resampler.pull(&mut self.scratch);
            if n == 0 {
                break;
            }
            if let Some(max) = self.max_out_samples {
                let room = max.saturating_sub(self.out.len());
                if room == 0 {
                    hit_cap = true;
                    break;
                }
                self.out.extend_from_slice(&self.scratch[..n.min(room)]);
                if self.out.len() >= max {
                    hit_cap = true;
                    break;
                }
            } else {
                self.out.extend_from_slice(&self.scratch[..n]);
            }
        }
        if hit_cap {
            self.resampler = None;
            self.scratch = Vec::new();
        }
    }

    /// Flushes the resampler's remaining filter tail into the output buffer
    /// (idempotent; safe to call once after capture ends).
    pub fn flush(&mut self) {
        if let Some(mut resampler) = self.resampler.take() {
            resampler.finish();
            let mut target = self
                .segment_out_base
                .saturating_add(resampler.output_len(self.received) as usize)
                .saturating_sub(self.discarded);
            if let Some(max) = self.max_out_samples {
                target = target.min(max);
            }
            if self.out.len() < target {
                let mut filled = self.out.len();
                self.out.resize(target, 0.0);
                while filled < target {
                    let n = resampler.pull(&mut self.out[filled..target]);
                    if n == 0 {
                        break;
                    }
                    filled += n;
                }
                self.out.truncate(filled);
            }
        }
    }

    /// Flushes the resampler's tail up to the exact converted output length and
    /// trims unused Vec growth capacity immediately.
    pub fn finish(mut self) -> Vec<f32> {
        self.flush();
        self.out.shrink_to_fit();
        self.out
    }
}

impl broscribe_platform::PcmSink for Resample16k {
    fn format(&mut self, sample_rate: u32) -> broscribe_core::Result<()> {
        if sample_rate == 0 || sample_rate > MAX_RESAMPLE_RATE {
            return Err(broscribe_core::Error::Decode(format!(
                "decoder reported an unsupported sample rate of {sample_rate} Hz"
            )));
        }
        if self.rate == Some(sample_rate) {
            return Ok(());
        }
        if let Some(prev_rate) = self.rate.filter(|r| *r > 0) {
            self.flush();
            self.prior_emitted_s += self.received as f64 / f64::from(prev_rate);
            self.received = 0;
            self.segment_out_base = self.discarded + self.out.len();
        }
        self.rate = Some(sample_rate);
        self.resampler = if sample_rate == TARGET_RATE {
            None
        } else {
            Some(Resampler::new(
                f64::from(sample_rate),
                f64::from(TARGET_RATE),
            ))
        };
        Ok(())
    }

    fn reserve_hint(&mut self, frames: usize) {
        let Some(rate) = self.rate.filter(|r| *r > 0) else {
            return;
        };
        let base = (frames as u128)
            .saturating_mul(u128::from(TARGET_RATE))
            .div_ceil(u128::from(rate));
        if base == 0 {
            return;
        }
        // Add 2% slack (at least 0.5 s) so container headers that slightly
        // under-report decoded length never trigger a late 2× Vec doubling
        // right before `finish()`.
        let slack = (base / 50).max(u128::from(TARGET_RATE / 2));
        let target = base
            .saturating_add(slack)
            .min(MAX_RESERVE_16K_SAMPLES as u128) as usize;
        let target = self.max_out_samples.map_or(target, |max| target.min(max));
        let additional = target.saturating_sub(self.out.len());
        if additional > 0 {
            let _ = self.out.try_reserve_exact(additional);
        }
    }

    fn samples(&mut self, mono: &[f32]) -> broscribe_core::Result<()> {
        if self.rate.is_none() {
            return Err(broscribe_core::Error::Internal(
                "samples before format".into(),
            ));
        }
        if let Some(max) = self.max_out_samples
            && self.out.len() >= max
        {
            return Ok(());
        }
        if let Some(resampler) = self.resampler.as_mut() {
            self.received += mono.len() as u64;
            resampler.push(mono);
            self.drain_resampler();
        } else if let Some(max) = self.max_out_samples {
            let room = max.saturating_sub(self.out.len());
            let take = mono.len().min(room);
            self.received += take as u64;
            self.out.extend_from_slice(&mono[..take]);
        } else {
            self.received += mono.len() as u64;
            self.out.extend_from_slice(mono);
        }
        Ok(())
    }
}

/// Places microphone chunks onto a fixed-length timeline starting at `epoch`
/// at `rate` Hz. Contiguous chunks at the same sample rate (including untimed
/// ones) are resampled together so fractional block ratios never drift,
/// pre-roll before `epoch` is trimmed cleanly, and timestamp gaps stay zero.
pub fn place_chunks(
    chunks: Vec<broscribe_platform::MicChunk>,
    epoch: std::time::Instant,
    length: usize,
    rate: u32,
) -> broscribe_core::Result<Vec<f32>> {
    if rate == 0 {
        return Err(broscribe_core::Error::InvalidInput(
            "unsupported audio check target rate".into(),
        ));
    }
    let mut recorded = vec![0.0; length];
    let mut cached: Option<(u32, Resampler)> = None;
    let mut samples = Vec::new();
    let mut run_start_s = 0.0f64;
    let mut run_rate: Option<u32> = None;
    let mut run_buf: Vec<f32> = Vec::new();
    let mut cursor_s = 0.0f64;

    let mut flush = |start_s: f64, in_rate: u32, buf: &mut Vec<f32>| {
        if buf.is_empty() || length == 0 {
            buf.clear();
            return;
        }
        let resampler = match &mut cached {
            Some((r, resampler)) if *r == in_rate => resampler,
            slot => {
                &mut slot
                    .insert((in_rate, Resampler::new(f64::from(in_rate), f64::from(rate))))
                    .1
            }
        };
        resampler.process(buf, &mut samples);
        buf.clear();
        let n = samples.len();
        let signed_start = (start_s * f64::from(rate)).round() as i64;
        if signed_start <= -(n as i64) || signed_start >= length as i64 {
            return;
        }
        let skip = (-signed_start).max(0) as usize;
        let start = signed_start.max(0) as usize;
        let take = (n - skip).min(length - start);
        recorded[start..start + take].copy_from_slice(&samples[skip..skip + take]);
    };

    for chunk in chunks {
        if !(8_000..=384_000).contains(&chunk.sample_rate) {
            return Err(broscribe_core::Error::InvalidInput(
                "unsupported audio check capture rate".into(),
            ));
        }
        if chunk.samples_mono_f32.is_empty() {
            continue;
        }
        let dur_s = chunk.samples_mono_f32.len() as f64 / f64::from(chunk.sample_rate);
        let host_s = chunk.host_time.map(|at| {
            if at >= epoch {
                at.duration_since(epoch).as_secs_f64()
            } else {
                -epoch.duration_since(at).as_secs_f64()
            }
        });
        let contiguous = run_rate == Some(chunk.sample_rate)
            && host_s.is_none_or(|s| (s - cursor_s).abs() * f64::from(rate) <= 0.5);
        if contiguous {
            run_buf.extend_from_slice(&chunk.samples_mono_f32);
            cursor_s += dur_s;
        } else {
            if let Some(in_rate) = run_rate {
                flush(run_start_s, in_rate, &mut run_buf);
            }
            let start_s = host_s.unwrap_or(cursor_s);
            run_start_s = start_s;
            run_rate = Some(chunk.sample_rate);
            run_buf.extend_from_slice(&chunk.samples_mono_f32);
            cursor_s = start_s + dur_s;
        }
    }
    if let Some(in_rate) = run_rate {
        flush(run_start_s, in_rate, &mut run_buf);
    }
    Ok(recorded)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(rate: f64, freq: f64, n: usize) -> Vec<f32> {
        (0..n)
            .map(|i| (2.0 * std::f64::consts::PI * freq * i as f64 / rate).sin() as f32)
            .collect()
    }

    #[test]
    fn identity_is_a_copy() {
        let x = sine(48_000.0, 440.0, 1000);
        assert_eq!(resample(&x, 48_000.0, 48_000.0), x);
    }

    /// A reused resampler gives every block exactly what a fresh one does,
    /// also after streaming a partial signal, so live anchors stay put.
    #[test]
    fn reused_resampler_matches_a_fresh_one_exactly() {
        let mut reused = Resampler::new(44_100.0, 16_000.0);
        reused.push(&sine(44_100.0, 300.0, 5_000));
        let mut partial = [0.0f32; 100];
        reused.pull(&mut partial);
        let mut out = Vec::new();
        for (n, freq) in [(220_500, 440.0), (1_234, 90.0), (7, 1_000.0), (0, 1.0)] {
            let block = sine(44_100.0, freq, n);
            reused.process(&block, &mut out);
            let fresh = resample(&block, 44_100.0, 16_000.0);
            assert_eq!(out.len() as u64, reused.output_len(n as u64));
            assert_eq!(out, fresh, "{n} samples");
        }
    }

    #[test]
    fn converts_rate_without_delay() {
        let x = sine(48_000.0, 440.0, 48_000);
        let y = resample(&x, 48_000.0, 16_000.0);
        assert_eq!(y.len(), 16_000);
        let want = sine(16_000.0, 440.0, 16_000);
        // Skip the edges, where the kernel sees the zero padding.
        let err = y[200..15_800]
            .iter()
            .zip(&want[200..15_800])
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f32, f32::max);
        assert!(err < 0.01, "max error {err}");
    }

    #[test]
    fn small_skew_stretches_exactly() {
        // 100 ppm faster device clock.
        let x = sine(48_004.8, 300.0, 480_048);
        let mut r = Resampler::new(48_004.8, 48_000.0);
        assert_eq!(r.output_len(480_048), 480_000);
        // Fed in uneven blocks, pulled in uneven blocks.
        let mut out = Vec::new();
        let mut buf = [0.0f32; 777];
        for block in x.chunks(1_013) {
            r.push(block);
            loop {
                let n = r.pull(&mut buf);
                if n == 0 {
                    break;
                }
                out.extend_from_slice(&buf[..n]);
            }
        }
        r.finish();
        while out.len() < 480_000 {
            let n = r.pull(&mut buf[..(480_000 - out.len()).min(777)]);
            out.extend_from_slice(&buf[..n]);
        }
        let want = sine(48_000.0, 300.0, 480_000);
        let err = out[100..479_900]
            .iter()
            .zip(&want[100..479_900])
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f32, f32::max);
        assert!(err < 0.01, "max error {err}");
    }

    /// Reference implementation of the original table-indexed windowed-sinc
    /// resampler, used to verify the polyphase slice loop keeps outputs identical.
    fn direct_reference(input: &[f32], in_rate: f64, out_rate: f64) -> Vec<f32> {
        let step = in_rate / out_rate;
        let fc = 0.95 * (1.0 / step).min(1.0);
        let half = (ZERO_CROSSINGS as f64 / fc).ceil() as usize;
        let table: Vec<f32> = (0..=2 * half * PHASES)
            .map(|k| {
                let t = k as f64 / PHASES as f64 - half as f64;
                let x = fc * t;
                let sinc = if x.abs() < 1e-12 {
                    1.0
                } else {
                    (std::f64::consts::PI * x).sin() / (std::f64::consts::PI * x)
                };
                let u = t / half as f64;
                let window = 0.42
                    + 0.5 * (std::f64::consts::PI * u).cos()
                    + 0.08 * (2.0 * std::f64::consts::PI * u).cos();
                (fc * sinc * window) as f32
            })
            .collect();
        let len = (input.len() as f64 / step).round() as usize;
        let half_i = half as i64;
        (0..len)
            .map(|n| {
                let p = n as f64 * step;
                let base = p.floor() as i64;
                let frac = p - base as f64;
                let mut acc = 0.0f32;
                for j in (1 - half_i)..=half_i {
                    let t = j as f64 - frac;
                    let x = (t + half as f64) * PHASES as f64;
                    if x >= 0.0 {
                        let i = x.floor() as usize;
                        if i + 1 < table.len() {
                            let f = (x - i as f64) as f32;
                            let w = table[i] * (1.0 - f) + table[i + 1] * f;
                            let idx = base + j;
                            if idx >= 0 && (idx as usize) < input.len() {
                                acc += w * input[idx as usize];
                            }
                        }
                    }
                }
                acc
            })
            .collect()
    }

    #[test]
    fn polyphase_matches_direct_sinc_across_ratios_and_bounded_streaming() {
        for (in_rate, out_rate, n) in [
            (48_000.0, 16_000.0, 4_800),
            (44_100.0, 16_000.0, 4_410),
            (48_004.8, 48_000.0, 4_800),
            (16_000.0, 48_000.0, 1_600),
            (48_000.0, 16_000.0, 7),
        ] {
            let x = sine(in_rate, 440.0, n);
            let got = resample(&x, in_rate, out_rate);
            let want = direct_reference(&x, in_rate, out_rate);
            assert_eq!(got.len(), want.len(), "{in_rate}->{out_rate} ({n})");
            let max_diff = got
                .iter()
                .zip(&want)
                .map(|(a, b)| (a - b).abs())
                .fold(0.0f32, f32::max);
            assert!(
                max_diff < 1e-6,
                "{in_rate}->{out_rate} ({n}): max_diff = {max_diff}"
            );
        }

        // Streaming across many compaction cycles matches one-shot bit-for-bit
        // and keeps the internal buffer bounded.
        let x = sine(48_000.0, 330.0, 96_000);
        let one_shot = resample(&x, 48_000.0, 16_000.0);
        let mut r = Resampler::new(48_000.0, 16_000.0);
        let mut streamed = Vec::with_capacity(one_shot.len());
        let mut scratch = [0.0f32; 173];
        for chunk in x.chunks(509) {
            r.push(chunk);
            loop {
                let n = r.pull(&mut scratch);
                if n == 0 {
                    break;
                }
                streamed.extend_from_slice(&scratch[..n]);
            }
            assert!(
                r.buf.len() < 10_000,
                "streaming buffer should stay bounded, got {}",
                r.buf.len()
            );
        }
        r.finish();
        while streamed.len() < one_shot.len() {
            let take = (one_shot.len() - streamed.len()).min(scratch.len());
            let n = r.pull(&mut scratch[..take]);
            assert!(n > 0);
            streamed.extend_from_slice(&scratch[..n]);
        }
        assert_eq!(streamed, one_shot);
    }

    #[test]
    fn reserve_hint_slack_absorbs_slightly_underreported_decode_without_realloc() {
        use broscribe_platform::PcmSink as _;

        let mut sink = Resample16k::new();
        sink.format(48_000).unwrap();
        // Hint 30 seconds at 48 kHz (base = 480_000 @ 16 kHz, 2% slack = 9_600 > 8_000 floor),
        // then feed 30.6 seconds (+2% under-report).
        sink.reserve_hint(48_000 * 30);
        let ptr_after_hint = sink.out.as_ptr();
        let cap_after_hint = sink.out.capacity();
        assert!(cap_after_hint >= 16_000 * 30 + 9_600);
        let chunk = vec![0.1f32; 4_800];
        for _ in 0..306 {
            sink.samples(&chunk).unwrap();
        }
        sink.flush();
        assert_eq!(sink.out.len(), 489_600);
        assert_eq!(
            sink.out.as_ptr(),
            ptr_after_hint,
            "2% slack should avoid late Vec reallocation"
        );
        assert_eq!(sink.out.capacity(), cap_after_hint);
    }

    #[test]
    fn a_clock_a_hair_off_a_whole_step_keeps_its_phase() {
        let mut input = vec![0.0f32; 48_128];
        input[48_003] = 1.0;
        let whole = resample(&input, 48_000.000_000_12, 16_000.0);
        // One row for every output, as at exactly 48 kHz, would give this.
        let one_row = resample(&input, 48_000.0, 16_000.0);
        assert_ne!(whole[16_000], one_row[16_000]);

        let mut r = Resampler::new(48_000.000_000_12, 16_000.0);
        let mut streamed = Vec::new();
        let mut buf = [0.0f32; 173];
        for block in input.chunks(509) {
            r.push(block);
            while let n @ 1.. = r.pull(&mut buf) {
                streamed.extend_from_slice(&buf[..n]);
            }
        }
        r.finish();
        while streamed.len() < whole.len() {
            let n = r.pull(&mut buf);
            streamed.extend_from_slice(&buf[..n]);
        }
        assert_eq!(streamed[..whole.len()], whole);
    }

    #[test]
    fn process_is_zero_copy_and_integer_step_table_is_compact() {
        let mut r = Resampler::new(48_000.0, 16_000.0);
        assert_eq!(r.rational, Some((3, 1)));
        assert_eq!(r.poly.len(), r.stride);
        let input = sine(48_000.0, 440.0, 48_000);
        let mut out = Vec::new();
        r.process(&input, &mut out);
        assert_eq!(r.buf.capacity(), 0, "process must not allocate ring buffer");
        let want = direct_reference(&input, 48_000.0, 16_000.0);
        assert_eq!(out.len(), want.len());
        let max_diff = out
            .iter()
            .zip(&want)
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f32, f32::max);
        assert!(max_diff < 1e-6, "max_diff={max_diff}");
    }

    #[test]
    fn resample16k_handles_midstream_rate_change_without_dropping_tail() {
        use broscribe_platform::PcmSink as _;

        let mut sink = Resample16k::new();
        sink.format(48_000).unwrap();
        sink.samples(&sine(48_000.0, 440.0, 48_000)).unwrap();
        // Repeated same-rate call is a no-op; switching to 32 kHz flushes first.
        sink.format(48_000).unwrap();
        sink.format(32_000).unwrap();
        sink.samples(&sine(32_000.0, 440.0, 32_000)).unwrap();
        let emitted = sink.emitted_s().unwrap();
        assert!((emitted - 2.0).abs() < 1e-6, "emitted_s={emitted}");
        let out = sink.finish();
        assert_eq!(out.len(), 32_000);
    }

    #[test]
    fn skewed_batched_and_parallel_process_match_direct_reference() {
        // Long enough (> 131,072 input, > 65,536 output) to exercise both the
        // 8-wide phase-shared SIMD path and multi-threaded `Resampler::process`.
        let input = sine(48_000.0, 440.0, 210_000);
        for in_rate in [48_002.4, 47_997.6] {
            let mut r = Resampler::new(in_rate, 16_000.0);
            let mut out = Vec::new();
            r.process(&input, &mut out);

            // Compare bit-for-bit against single-threaded streaming push/pull.
            let mut stream = Resampler::new(in_rate, 16_000.0);
            stream.push(&input);
            stream.finish();
            let mut streamed = vec![0.0f32; out.len()];
            let n = stream.pull(&mut streamed);
            assert_eq!(n, out.len());
            assert_eq!(out, streamed, "parallel process must match streaming");

            // Spot-check interior accuracy against direct trig reference.
            let sample_ref = direct_reference(&input[..12_000], in_rate, 16_000.0);
            let max_diff = out[200..3_600]
                .iter()
                .zip(&sample_ref[200..3_600])
                .map(|(a, b)| (a - b).abs())
                .fold(0.0f32, f32::max);
            assert!(max_diff < 1e-5, "in_rate={in_rate}: max_diff={max_diff}");
        }
    }

    #[test]
    fn kernel_cache_reuses_standard_rates_across_instances() {
        let a = Resampler::new(44_100.0, 16_000.0);
        let b = Resampler::new(44_100.0, 16_000.0);
        assert!(Arc::ptr_eq(&a.poly, &b.poly));
        let c = Resampler::new(48_000.0, 16_000.0);
        let d = Resampler::new(48_000.0, 16_000.0);
        assert!(Arc::ptr_eq(&c.poly, &d.poly));
    }

    #[test]
    fn place_chunks_handles_preroll_gaps_and_fractional_untimed_blocks() {
        use broscribe_platform::MicChunk;
        use std::time::{Duration, Instant};

        let epoch = Instant::now();
        // 1. Pre-roll before epoch + a 50 ms gap after 100 ms.
        let mut pre = MicChunk::new(vec![0.25; 4_800], 48_000); // 100 ms: [-50 ms, +50 ms)
        pre.host_time = Some(epoch - Duration::from_millis(50));
        let mut after_gap = MicChunk::new(vec![0.5; 4_800], 48_000); // 100 ms: [+100 ms, +200 ms)
        after_gap.host_time = Some(epoch + Duration::from_millis(100));
        let placed = place_chunks(vec![pre, after_gap], epoch, 4_000, 16_000).unwrap();
        assert!((placed[400] - 0.25).abs() < 0.02, "interior pre-roll tail");
        assert!(
            placed[900..1_500].iter().all(|s| *s == 0.0),
            "50 ms gap must stay silent"
        );
        assert!(
            (placed[2_400] - 0.5).abs() < 0.02,
            "interior post-gap chunk"
        );

        // 2. Untimed 48 kHz 512-sample chunks over 4 s must match exact 64,000 samples.
        let impulse_at_48k = 180_000usize; // 3.75 s -> sample 60,000 at 16 kHz
        let mut raw = vec![0.0f32; 192_000];
        for sample in &mut raw[impulse_at_48k..impulse_at_48k + 480] {
            *sample = 1.0;
        }
        let chunks: Vec<MicChunk> = raw
            .chunks(512)
            .map(|c| MicChunk::new(c.to_vec(), 48_000))
            .collect();
        let out = place_chunks(chunks, epoch, 64_000, 16_000).unwrap();
        let peak_idx = out
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.total_cmp(b.1))
            .unwrap()
            .0;
        assert!(
            (60_000..=60_160).contains(&peak_idx),
            "expected peak near 60,080 without drift, got {peak_idx}"
        );

        // 3. Invalid capture rate is refused.
        let bad = MicChunk::new(vec![0.0; 16], 1_000);
        assert_eq!(
            place_chunks(vec![bad], epoch, 160, 16_000)
                .unwrap_err()
                .code(),
            "invalid_input"
        );
    }
}
