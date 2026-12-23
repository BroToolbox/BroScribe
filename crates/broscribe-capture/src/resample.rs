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
    int_step: Option<u64>,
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
    let rounded = step.round();
    let int_step =
        (!passthrough && (2.0..=1e6).contains(&rounded) && (step - rounded).abs() < 1e-12)
            .then_some(rounded as u64);
    let rational = (!passthrough && int_step.is_none())
        .then(|| exact_rational(step))
        .flatten();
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
    } else if int_step.is_some() {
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
        int_step,
        rational,
        half,
        stride,
        poly,
    });
    // Cache exact/standard rate pairs (`passthrough`, integer, or small rational
    // ratios) so arbitrary skew-corrected fractional rates never evict them.
    if passthrough || int_step.is_some() || rational.is_some() {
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
    /// Exact integer decimation factor (`>= 2`, e.g. 3 for 48 kHz -> 16 kHz):
    /// every output falls on an integer input sample (`q == PHASES`), so `poly`
    /// stores only a single 1D row of `stride` weights (~416 B vs ~105 KiB).
    int_step: Option<u64>,
    /// Exact rational ratio `num / den` with `2 <= den <= PHASES` (e.g.
    /// `441 / 160` for 44.1 kHz -> 16 kHz): `poly` stores `den` pre-interpolated
    /// rows of length `stride`, halving FMAs and eliminating per-sample lerp.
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

/// Finds an exact rational `num / den` matching `step` with `2 <= den <= PHASES`
/// (e.g. `441 / 160` for 44.1 kHz -> 16 kHz, `1 / 3` for 16 kHz -> 48 kHz).
fn exact_rational(step: f64) -> Option<(u64, u64)> {
    if !step.is_finite() || step <= 0.0 || step > 1e6 {
        return None;
    }
    for den in 2..=(PHASES as u64) {
        let scaled = step * den as f64;
        let num = scaled.round();
        if num >= 1.0 && (scaled - num).abs() < 1e-11 {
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
            int_step: kernel.int_step,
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

        #[inline(always)]
        fn edge_dot(
            slice: &[f32],
            buf_start: i64,
            buf_end: i64,
            first: i64,
            weights: &[f32],
        ) -> f32 {
            let taps = weights.len() as i64;
            let lo = (buf_start - first).clamp(0, taps) as usize;
            let hi = (buf_end - first).clamp(0, taps) as usize;
            if lo < hi {
                let off = (first + lo as i64 - buf_start) as usize;
                dot(&slice[off..off + (hi - lo)], &weights[lo..hi])
            } else {
                0.0
            }
        }

        if let Some(int_step) = self.int_step {
            let weights_padded = &self.poly[..stride];
            let weights_exact = &self.poly[..taps];
            let pad = (stride - taps) as i64;
            let mut n = 0;
            let mut prod = *produced;
            // Leading edge where `first < buf_start` (zero-padded left side).
            while n < out.len() {
                let base = (prod * int_step) as i64;
                if !ended && base + half >= fed {
                    *produced = prod;
                    return n;
                }
                let first = base + 1 - half;
                if first >= buf_start {
                    break;
                }
                out[n] = edge_dot(slice, buf_start, buf_end, first, weights_exact);
                n += 1;
                prod += 1;
            }
            // Branchless padded interior: full `stride` window fits inside `slice`.
            let max_interior_base = if ended {
                buf_end - half - 1 - pad
            } else {
                (buf_end - half - 1 - pad).min(fed - half - 1)
            };
            while n < out.len() {
                let base = (prod * int_step) as i64;
                if base > max_interior_base {
                    break;
                }
                let off = (base + 1 - half - buf_start) as usize;
                out[n] = dot_padded(&slice[off..off + stride], weights_padded);
                n += 1;
                prod += 1;
            }
            // Trailing edge (only reached when `ended` or window hits `buf_end`).
            while n < out.len() {
                let base = (prod * int_step) as i64;
                if !ended && base + half >= fed {
                    break;
                }
                out[n] = edge_dot(slice, buf_start, buf_end, base + 1 - half, weights_exact);
                n += 1;
                prod += 1;
            }
            *produced = prod;
            return n;
        }

        if let Some((num, den)) = self.rational {
            let pad = (stride - taps) as i64;
            let max_interior_base = if ended {
                buf_end - half - 1 - pad
            } else {
                (buf_end - half - 1 - pad).min(fed - half - 1)
            };
            let mut n = 0;
            let mut prod = *produced;
            let mut phase = (prod % den) as usize;
            let den_usize = den as usize;
            // Incremental integer step replaces per-sample `u128` division
            // (`___udivti3`) while remaining bit-for-bit identical for all
            // `prod >= 0` (`rem < den <= 256` never overflows).
            let q_step = (num / den) as i64;
            let r_step = num % den;
            let prod_num = prod as u128 * num as u128;
            let mut base = (prod_num / den as u128) as i64;
            let mut rem = (prod_num % den as u128) as u64;
            // Leading edge
            while n < out.len() {
                if !ended && base + half >= fed {
                    *produced = prod;
                    return n;
                }
                let first = base + 1 - half;
                if first >= buf_start {
                    break;
                }
                let row = &self.poly[phase * stride..phase * stride + taps];
                out[n] = edge_dot(slice, buf_start, buf_end, first, row);
                n += 1;
                prod += 1;
                phase += 1;
                if phase == den_usize {
                    phase = 0;
                }
                base += q_step;
                rem += r_step;
                if rem >= den {
                    rem -= den;
                    base += 1;
                }
            }
            // Branchless padded interior: single `dot_padded` per output sample.
            assert!(self.poly.len() >= den_usize * stride);
            while n < out.len() {
                if base > max_interior_base {
                    break;
                }
                let off = (base + 1 - half - buf_start) as usize;
                let row = &self.poly[phase * stride..(phase + 1) * stride];
                out[n] = dot_padded(&slice[off..off + stride], row);
                n += 1;
                prod += 1;
                phase += 1;
                if phase == den_usize {
                    phase = 0;
                }
                base += q_step;
                rem += r_step;
                if rem >= den {
                    rem -= den;
                    base += 1;
                }
            }
            // Trailing edge
            while n < out.len() {
                if !ended && base + half >= fed {
                    break;
                }
                let row = &self.poly[phase * stride..phase * stride + taps];
                out[n] = edge_dot(slice, buf_start, buf_end, base + 1 - half, row);
                n += 1;
                prod += 1;
                phase += 1;
                if phase == den_usize {
                    phase = 0;
                }
                base += q_step;
                rem += r_step;
                if rem >= den {
                    rem -= den;
                    base += 1;
                }
            }
            *produced = prod;
            return n;
        }

        let pad = (stride - taps) as i64;
        let max_interior_base = if ended {
            buf_end - half - 1 - pad
        } else {
            (buf_end - half - 1 - pad).min(fed - half - 1)
        };
        let mut n = 0;
        let mut prod = *produced;
        // Leading edge
        while n < out.len() {
            let p = prod as f64 * self.step;
            let base = p.floor() as i64;
            if !ended && base + half >= fed {
                *produced = prod;
                return n;
            }
            let first = base + 1 - half;
            if first >= buf_start {
                break;
            }
            let frac = p - base as f64;
            let u = ((1.0 - frac) * PHASES as f64).clamp(0.0, PHASES as f64);
            let q = u.floor() as usize;
            let lo = (buf_start - first).clamp(0, taps as i64) as usize;
            let hi = (buf_end - first).clamp(0, taps as i64) as usize;
            out[n] = if lo < hi {
                let off = (first + lo as i64 - buf_start) as usize;
                let window = &slice[off..off + (hi - lo)];
                if q >= PHASES {
                    dot(
                        window,
                        &self.poly[PHASES * stride + lo..PHASES * stride + hi],
                    )
                } else {
                    let f = (u - q as f64) as f32;
                    dot_lerp(
                        window,
                        &self.poly[q * stride + lo..q * stride + hi],
                        &self.poly[(q + 1) * stride + lo..(q + 1) * stride + hi],
                        f,
                    )
                }
            } else {
                0.0
            };
            n += 1;
            prod += 1;
        }
        // Branchless padded interior (pure 16-lane FMA SIMD, zero remainder).
        // When `step` is close to a small integer (e.g. skew-corrected
        // 48 kHz -> 16 kHz where `step ≈ 3.00015`), batch 8 consecutive outputs
        // sharing phase index `q` so each weight row is read from L1 once per
        // 8 outputs instead of alternating two rows per sample.
        assert!(self.poly.len() >= (PHASES + 1) * stride);
        let nearest_step = self.step.round();
        let near_int_step = (self.step - nearest_step).abs() < 0.01 && nearest_step >= 1.0;
        let k_step = nearest_step as i64;
        while n < out.len() {
            if near_int_step && n + 8 <= out.len() {
                let p0 = prod as f64 * self.step;
                let p7 = (prod + 7) as f64 * self.step;
                let base0 = p0.floor() as i64;
                let base7 = p7.floor() as i64;
                if base7 <= max_interior_base && base7 == base0 + 7 * k_step {
                    let u0 = ((1.0 - (p0 - base0 as f64)) * PHASES as f64).max(0.0);
                    let u7 = ((1.0 - (p7 - base7 as f64)) * PHASES as f64).max(0.0);
                    let q0 = (u0 as usize).min(PHASES);
                    let q7 = (u7 as usize).min(PHASES);
                    if q0 == q7 && q0 < PHASES {
                        let w0 = &self.poly[q0 * stride..(q0 + 1) * stride];
                        let w1 = &self.poly[(q0 + 1) * stride..(q0 + 2) * stride];
                        let off0 = (base0 + 1 - half - buf_start) as usize;
                        let step_u = k_step as usize;
                        let mut s0 = [0.0f32; 8];
                        for (k, slot) in s0.iter_mut().enumerate() {
                            let off = off0 + k * step_u;
                            *slot = dot_padded(&slice[off..off + stride], w0);
                        }
                        for (k, &v0) in s0.iter().enumerate() {
                            let off = off0 + k * step_u;
                            let v1 = dot_padded(&slice[off..off + stride], w1);
                            let pk = (prod + k as u64) as f64 * self.step;
                            let uk = ((1.0 - (pk - (base0 + k as i64 * k_step) as f64))
                                * PHASES as f64)
                                .max(0.0);
                            let f = (uk - q0 as f64) as f32;
                            out[n + k] = v0 * (1.0 - f) + v1 * f;
                        }
                        n += 8;
                        prod += 8;
                        continue;
                    }
                }
            }
            let p = prod as f64 * self.step;
            let base = p.floor() as i64;
            if base > max_interior_base {
                break;
            }
            let frac = p - base as f64;
            let u = ((1.0 - frac) * PHASES as f64).max(0.0);
            let q = (u as usize).min(PHASES);
            let off = (base + 1 - half - buf_start) as usize;
            let window = &slice[off..off + stride];
            out[n] = if q >= PHASES {
                dot_padded(window, &self.poly[PHASES * stride..(PHASES + 1) * stride])
            } else {
                let f = (u - q as f64) as f32;
                dot_lerp_padded(
                    window,
                    &self.poly[q * stride..(q + 1) * stride],
                    &self.poly[(q + 1) * stride..(q + 2) * stride],
                    f,
                )
            };
            n += 1;
            prod += 1;
        }
        // Trailing edge
        while n < out.len() {
            let p = prod as f64 * self.step;
            let base = p.floor() as i64;
            if !ended && base + half >= fed {
                break;
            }
            let frac = p - base as f64;
            let u = ((1.0 - frac) * PHASES as f64).clamp(0.0, PHASES as f64);
            let q = u.floor() as usize;
            let first = base + 1 - half;
            let lo = (buf_start - first).clamp(0, taps as i64) as usize;
            let hi = (buf_end - first).clamp(0, taps as i64) as usize;
            out[n] = if lo < hi {
                let off = (first + lo as i64 - buf_start) as usize;
                let window = &slice[off..off + (hi - lo)];
                if q >= PHASES {
                    dot(
                        window,
                        &self.poly[PHASES * stride + lo..PHASES * stride + hi],
                    )
                } else {
                    let f = (u - q as f64) as f32;
                    dot_lerp(
                        window,
                        &self.poly[q * stride + lo..q * stride + hi],
                        &self.poly[(q + 1) * stride + lo..(q + 1) * stride + hi],
                        f,
                    )
                }
            } else {
                0.0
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
        let keep_from = match self.int_step {
            Some(int_step) => (self.produced * int_step) as i64 - self.half as i64,
            None => (self.produced as f64 * self.step).floor() as i64 - self.half as i64,
        };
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

/// Expressed as two independent [`dot_padded`] passes so LLVM vectorizes
/// cleanly instead of degrading to 2-lane SLP on dual-accumulator loops.
#[inline]
fn dot_lerp_padded(samples: &[f32], w0: &[f32], w1: &[f32], f: f32) -> f32 {
    let s0 = dot_padded(samples, w0);
    let s1 = dot_padded(samples, w1);
    s0 * (1.0 - f) + s1 * f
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

#[inline]
fn dot_lerp(samples: &[f32], w0: &[f32], w1: &[f32], f: f32) -> f32 {
    let s0 = dot(samples, w0);
    let s1 = dot(samples, w1);
    s0 * (1.0 - f) + s1 * f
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
    fn process_is_zero_copy_and_integer_step_table_is_compact() {
        let mut r = Resampler::new(48_000.0, 16_000.0);
        assert_eq!(r.int_step, Some(3));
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
}
