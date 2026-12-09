//! Streaming band-limited resampler with an arbitrary ratio, used to bring
//! each journal segment from its (skew-corrected) device rate to the common
//! timeline rate, and by the daemon to feed 16 kHz to the live preview.
//!
//! Windowed sinc (Blackman) read from an oversampled polyphase table with
//! linear interpolation between phases. The kernel is centred on each output
//! instant, so resampling adds no delay. An exact 1:1 ratio is a copy.

/// Zero crossings of the sinc on each side.
const ZERO_CROSSINGS: usize = 16;
/// Table entries per input sample.
const PHASES: usize = 256;

pub struct Resampler {
    /// Input samples per output sample.
    step: f64,
    passthrough: bool,
    /// Kernel half-width in input samples (`taps = 2 * half`).
    half: usize,
    /// Polyphase kernel rows of length `2 * half`: row `q` (`0..=PHASES`)
    /// holds the weights for fractional sample offset `1 - q / PHASES`, so
    /// every output sample runs a contiguous multiply-accumulate over slices.
    poly: Vec<f32>,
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

impl Resampler {
    /// Converts from `in_rate` to `out_rate` (both in Hz, may be fractional
    /// for skew-corrected rates).
    pub fn new(in_rate: f64, out_rate: f64) -> Self {
        let step = in_rate / out_rate;
        let passthrough = (step - 1.0).abs() < 1e-12;
        // Cut-off as a fraction of the input Nyquist frequency.
        let fc = 0.95 * (1.0 / step).min(1.0);
        let half = if passthrough {
            0
        } else {
            (ZERO_CROSSINGS as f64 / fc).ceil() as usize
        };
        let taps = 2 * half;
        let poly = if passthrough {
            Vec::new()
        } else {
            let max_idx = taps * PHASES;
            let mut poly = vec![0.0f32; (PHASES + 1) * taps];
            for k in 0..taps {
                for q in 0..=PHASES {
                    let idx = k * PHASES + q;
                    if idx >= max_idx {
                        continue;
                    }
                    let t = idx as f64 / PHASES as f64 - half as f64;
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
                    poly[q * taps + k] = (fc * sinc * window) as f32;
                }
            }
            poly
        };
        Self {
            step,
            passthrough,
            half,
            poly,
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
    /// anchored at the first input sample. Reuses this resampler's kernel and
    /// buffers, so callers converting many blocks at one rate build it once.
    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        self.reset();
        let len = self.output_len(input.len() as u64) as usize;
        out.clear();
        out.resize(len, 0.0);
        self.push(input);
        self.finish();
        let mut filled = 0;
        while filled < len {
            let n = self.pull(&mut out[filled..]);
            if n == 0 {
                break;
            }
            filled += n;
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
        let half = self.half as i64;
        let taps = 2 * self.half;
        let slice = &self.buf[self.head..];
        let buf_start = self.buf_start as i64;
        let buf_end = buf_start + slice.len() as i64;
        let fed = self.fed as i64;
        let mut n = 0;
        while n < out.len() {
            let p = self.produced as f64 * self.step;
            let base = p.floor() as i64;
            if !self.ended && base + half >= fed {
                break;
            }
            let frac = p - base as f64;
            let u = ((1.0 - frac) * PHASES as f64).clamp(0.0, PHASES as f64);
            let q = u.floor() as usize;
            let first = base + 1 - half;
            let (lo, hi) = if first >= buf_start && first + taps as i64 <= buf_end {
                (0, taps)
            } else {
                (
                    (buf_start - first).clamp(0, taps as i64) as usize,
                    (buf_end - first).clamp(0, taps as i64) as usize,
                )
            };
            let acc = if lo < hi {
                let off = (first + lo as i64 - buf_start) as usize;
                let window = &slice[off..off + (hi - lo)];
                if q >= PHASES {
                    dot(window, &self.poly[PHASES * taps + lo..PHASES * taps + hi])
                } else {
                    let f = (u - q as f64) as f32;
                    dot_lerp(
                        window,
                        &self.poly[q * taps + lo..q * taps + hi],
                        &self.poly[(q + 1) * taps + lo..(q + 1) * taps + hi],
                        f,
                    )
                }
            } else {
                0.0
            };
            out[n] = acc;
            n += 1;
            self.produced += 1;
        }
        // Forget input no future output can reach.
        let keep_from = (self.produced as f64 * self.step).floor() as i64 - half;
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

#[inline]
fn dot(samples: &[f32], weights: &[f32]) -> f32 {
    let mut acc = 0.0f32;
    for (&s, &w) in samples.iter().zip(weights) {
        acc += s * w;
    }
    acc
}

#[inline]
fn dot_lerp(samples: &[f32], w0: &[f32], w1: &[f32], f: f32) -> f32 {
    let mut a0 = 0.0f32;
    let mut a1 = 0.0f32;
    for ((&s, &c0), &c1) in samples.iter().zip(w0).zip(w1) {
        a0 += s * c0;
        a1 += s * c1;
    }
    a0 * (1.0 - f) + a1 * f
}

/// Resamples a whole buffer. Converting many blocks at one rate, keep a
/// [`Resampler`] and use [`Resampler::process`] instead.
pub fn resample(input: &[f32], in_rate: f64, out_rate: f64) -> Vec<f32> {
    let mut out = Vec::new();
    Resampler::new(in_rate, out_rate).process(input, &mut out);
    out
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
}
