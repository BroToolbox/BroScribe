//! Final audio (plan M4 §12.5): the journal's common timeline encoded as one
//! file with two tracks (`mic`, `system`), verified by decoding each track
//! back. The journal is deleted by the caller only after the meeting that
//! references the file is committed ([`crate::journal::remove`]).

use std::path::{Path, PathBuf};

use broscribe_platform::{
    AudioEncoder, DecoderChain, EncodeSettings, EncodedTrack, EncoderTrack, PcmSink, PcmSource,
};

use crate::journal::Track;
use crate::timeline::{Timeline, TrackStream};
use crate::{Error, Result};

/// Number of temporal RMS buckets kept per track for shift-tolerant envelope
/// verification. 64 bins over a 2 s clip gives 31.25 ms resolution so codec
/// priming shifts (typically 1024–2112 samples) align cleanly across bins.
const ENVELOPE_BINS: usize = 64;

/// Minimum encoded RMS required to enforce spectral and temporal content
/// fingerprints (~-46 dBFS). Below this level lossy codec quantization and
/// priming silence dominate; track count, sample rate, length, zero lost
/// frames and overall RMS still apply.
const FINGERPRINT_MIN_RMS: f64 = 5e-3;

/// Cheap, shift- and phase-tolerant per-track content fingerprint computed in a
/// single O(1)-memory streaming pass during encode and decode verification.
/// Each track is checked only against its own encoded fingerprint, so two
/// legitimately identical or silent tracks always verify.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TrackFingerprint {
    /// First-difference RMS divided by signal RMS on a ~16 kHz box-averaged
    /// stream (`None` when too silent or too short for reliable evidence).
    /// Distinguishes tracks with different spectral content even at identical
    /// overall RMS while remaining invariant to AAC priming delay and
    /// high-frequency rolloff above 8 kHz.
    pub diff_ratio: Option<f64>,
    /// L2-normalized RMS across up to 64 equal-length temporal buckets (empty
    /// when the recording is shorter than 1 s or too silent). Compared with
    /// local 3-tap smoothing and bounded shift search to tolerate codec
    /// priming delay (such as Symphonia keeping AAC priming frames).
    pub envelope: Vec<f64>,
}

/// What was encoded for one track.
#[derive(Clone, Debug, PartialEq)]
pub struct TrackLevel {
    pub track: Track,
    pub frames: u64,
    pub rms: f64,
    pub fingerprint: TrackFingerprint,
}

#[derive(Clone, Debug, PartialEq)]
pub struct EncodeReport {
    pub path: PathBuf,
    pub sample_rate: u32,
    /// Frames of every track.
    pub frames: u64,
    /// Mic, then system (the file's track order).
    pub tracks: Vec<TrackLevel>,
}

/// What decoding the file back found for one track.
#[derive(Clone, Debug, PartialEq)]
pub struct TrackVerification {
    pub track: Track,
    pub sample_rate: u32,
    pub frames: u64,
    pub rms: f64,
}

/// Minimum encoded track duration (250 ms or 4096 frames) required to enforce
/// isolated spectral first-difference verification. Shorter clips are dominated
/// by AAC priming/padding frame boundaries (1024–2112 samples per packet),
/// where track count, sample rate, length, zero lost frames and overall RMS
/// still apply.
const SPECTRAL_MIN_FRAMES: u64 = 4096;

/// Single-pass streaming statistics for one track (RMS, band-limited spectral
/// first-difference ratio at ~16 kHz, and coarse temporal energy envelope).
struct TrackAccumulator {
    frames: u64,
    sum_sq: f64,
    expected_frames: u64,
    base_bins: usize,
    decimate: usize,
    lpf_b0: f64,
    lpf_b1: f64,
    lpf_b2: f64,
    lpf_a1: f64,
    lpf_a2: f64,
    lpf_z1: f64,
    lpf_z2: f64,
    box_acc: f64,
    box_count: usize,
    prev_dec: Option<f64>,
    dec_count: u64,
    dec_sum_sq: f64,
    diff_sum_sq: f64,
    bin_sum_sq: Vec<f64>,
}

impl TrackAccumulator {
    fn new(sample_rate: u32, expected_frames: u64, allow_tail_bins: bool) -> Self {
        let decimate = (sample_rate / 16_000).max(1) as usize;
        // 2nd-order Butterworth LPF at min(3200 Hz, 0.35 * fs) keeps the
        // spectral statistic inside the AAC-preserved voice band, rejecting
        // ultrasonic energy (e.g. 16–21 kHz at 48 kHz) that lossy AAC strips
        // and that a plain boxcar would alias into the passband.
        let (lpf_b0, lpf_b1, lpf_b2, lpf_a1, lpf_a2) = if sample_rate > 0 {
            let fs = f64::from(sample_rate);
            let fc = (0.35 * fs).min(3_200.0);
            let k = (std::f64::consts::PI * fc / fs).tan();
            let k2 = k * k;
            let norm = 1.0 / (1.0 + std::f64::consts::SQRT_2 * k + k2);
            let b0 = k2 * norm;
            (
                b0,
                2.0 * b0,
                b0,
                2.0 * (k2 - 1.0) * norm,
                (1.0 - std::f64::consts::SQRT_2 * k + k2) * norm,
            )
        } else {
            (1.0, 0.0, 0.0, 0.0, 0.0)
        };
        // Populate 64-bin temporal envelope once the recording is at least 1 s
        // (and has at least 64 samples), so short clips skip envelope checks.
        let base_bins = if sample_rate > 0
            && expected_frames >= u64::from(sample_rate)
            && expected_frames >= ENVELOPE_BINS as u64
        {
            ENVELOPE_BINS
        } else {
            0
        };
        // During decode verification, allocate extra same-width tail bins for
        // up to 4096 frames of untrimmed AAC priming/padding (matching
        // `decoded_length_ok`) so late speech is shifted into tail bins rather
        // than collapsed into the single last bin.
        let extra_bins = if allow_tail_bins && base_bins >= 2 && expected_frames > 0 {
            usize::try_from((4096u128 * base_bins as u128).div_ceil(expected_frames as u128))
                .unwrap_or(base_bins)
                .min(base_bins)
        } else {
            0
        };
        Self {
            frames: 0,
            sum_sq: 0.0,
            expected_frames,
            base_bins,
            decimate,
            lpf_b0,
            lpf_b1,
            lpf_b2,
            lpf_a1,
            lpf_a2,
            lpf_z1: 0.0,
            lpf_z2: 0.0,
            box_acc: 0.0,
            box_count: 0,
            prev_dec: None,
            dec_count: 0,
            dec_sum_sq: 0.0,
            diff_sum_sq: 0.0,
            bin_sum_sq: vec![0.0; base_bins + extra_bins],
        }
    }

    #[inline]
    fn filter_sample(&mut self, x: f64) -> f64 {
        let y = self.lpf_b0 * x + self.lpf_z1;
        self.lpf_z1 = self.lpf_b1 * x - self.lpf_a1 * y + self.lpf_z2;
        self.lpf_z2 = self.lpf_b2 * x - self.lpf_a2 * y;
        y
    }

    fn push(&mut self, samples: &[f32]) {
        if samples.is_empty() {
            return;
        }
        let start_frame = self.frames;
        self.frames += samples.len() as u64;
        self.sum_sq += sum_squares(samples);

        // Coarse temporal envelope (slice-wise accumulation per fixed-width bin).
        let total_bins = self.bin_sum_sq.len();
        if self.base_bins >= 2 && total_bins >= self.base_bins && self.expected_frames > 0 {
            let mut offset = 0usize;
            while offset < samples.len() {
                let pos = start_frame + offset as u64;
                let bin = (((pos as u128) * (self.base_bins as u128))
                    / (self.expected_frames as u128))
                    .min((total_bins - 1) as u128) as usize;
                let next_boundary = if bin + 1 >= total_bins {
                    u64::MAX
                } else {
                    (((bin as u128 + 1) * (self.expected_frames as u128))
                        .div_ceil(self.base_bins as u128)) as u64
                };
                let take = usize::try_from(next_boundary.saturating_sub(pos))
                    .unwrap_or(usize::MAX)
                    .min(samples.len() - offset)
                    .max(1);
                self.bin_sum_sq[bin] += sum_squares(&samples[offset..offset + take]);
                offset += take;
            }
        }

        // Band-limited ~16 kHz box-averaged first-difference ratio.
        if self.decimate == 1 {
            for &s in samples {
                let v = self.filter_sample(f64::from(s));
                self.dec_sum_sq += v * v;
                if let Some(prev) = self.prev_dec {
                    let d = v - prev;
                    self.diff_sum_sq += d * d;
                }
                self.prev_dec = Some(v);
                self.dec_count += 1;
            }
        } else {
            let inv = 1.0 / self.decimate as f64;
            for &s in samples {
                let y = self.filter_sample(f64::from(s));
                self.box_acc += y;
                self.box_count += 1;
                if self.box_count == self.decimate {
                    let v = self.box_acc * inv;
                    self.box_acc = 0.0;
                    self.box_count = 0;
                    self.dec_sum_sq += v * v;
                    if let Some(prev) = self.prev_dec {
                        let d = v - prev;
                        self.diff_sum_sq += d * d;
                    }
                    self.prev_dec = Some(v);
                    self.dec_count += 1;
                }
            }
        }
    }

    fn rms(&self) -> f64 {
        rms(self.sum_sq, self.frames)
    }

    fn fingerprint(&self) -> TrackFingerprint {
        let level = self.rms();
        if !level.is_finite() || self.frames == 0 {
            return TrackFingerprint::default();
        }
        // Compute spectral ratio whenever measurable energy exists (never
        // dropping to empty at a hard 1e-3 cliff when AAC attenuation dips
        // slightly below it).
        let diff_ratio = (self.dec_count >= 16 && self.dec_sum_sq > 1e-12)
            .then(|| (self.diff_sum_sq / self.dec_sum_sq).sqrt());
        let envelope = if self.bin_sum_sq.len() >= 2 && self.sum_sq > 1e-12 {
            let mut env: Vec<f64> = self.bin_sum_sq.iter().map(|&sq| sq.sqrt()).collect();
            let norm = env.iter().map(|&v| v * v).sum::<f64>().sqrt();
            if norm > 0.0 {
                for v in &mut env {
                    *v /= norm;
                }
                env
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        };
        TrackFingerprint {
            diff_ratio,
            envelope,
        }
    }
}

/// Applies 3-tap `[0.25, 0.5, 0.25]` smoothing and re-normalizes to unit L2 norm
/// so a short pulse landing on a fractional bin boundary aligns cleanly.
fn smooth_normalized(v: &[f64]) -> Vec<f64> {
    let n = v.len();
    let mut out = vec![0.0; n];
    for i in 0..n {
        let prev = if i > 0 { v[i - 1] } else { 0.0 };
        let next = if i + 1 < n { v[i + 1] } else { 0.0 };
        out[i] = 0.25 * prev + 0.5 * v[i] + 0.25 * next;
    }
    let norm = out.iter().map(|&x| x * x).sum::<f64>().sqrt();
    if norm > 0.0 {
        for x in &mut out {
            *x /= norm;
        }
    }
    out
}

/// Best cosine similarity between two unit-norm temporal envelopes allowing
/// bounded shifts `[-max_neg_shift, +max_pos_shift]` bins, where `actual` may
/// carry extra same-width tail bins for untrimmed AAC priming/padding frames.
fn best_shifted_envelope_cosine(
    expected: &[f64],
    actual: &[f64],
    max_neg_shift: usize,
    max_pos_shift: usize,
) -> f64 {
    let exp = smooth_normalized(expected);
    let act = smooth_normalized(actual);
    let n_act = act.len();
    let neg = max_neg_shift as isize;
    let pos = max_pos_shift as isize;
    let mut best = 0.0f64;
    for shift in -neg..=pos {
        let mut dot = 0.0;
        for (i, &e) in exp.iter().enumerate() {
            let j = i as isize + shift;
            if j >= 0 && (j as usize) < n_act {
                dot += e * act[j as usize];
            }
        }
        if dot > best {
            best = dot;
        }
    }
    best
}

/// Measures what flows through a source.
struct Measured<S> {
    inner: S,
    acc: TrackAccumulator,
}

#[inline]
fn sum_squares(samples: &[f32]) -> f64 {
    let (chunks, rem) = samples.as_chunks::<4>();
    let mut acc = [0.0f64; 4];
    for c in chunks {
        let a = f64::from(c[0]);
        let b = f64::from(c[1]);
        let d = f64::from(c[2]);
        let e = f64::from(c[3]);
        acc[0] += a * a;
        acc[1] += b * b;
        acc[2] += d * d;
        acc[3] += e * e;
    }
    let mut sum = (acc[0] + acc[1]) + (acc[2] + acc[3]);
    for &s in rem {
        let v = f64::from(s);
        sum += v * v;
    }
    sum
}

impl<S: PcmSource> PcmSource for Measured<S> {
    fn read(&mut self, out: &mut [f32]) -> Result<usize> {
        let n = self.inner.read(out)?;
        self.acc.push(&out[..n]);
        Ok(n)
    }
}

fn rms(sum_sq: f64, frames: u64) -> f64 {
    if frames == 0 {
        0.0
    } else {
        (sum_sq / frames as f64).sqrt()
    }
}

/// Encodes both tracks of `timeline` into `out` (mic first, then system).
pub fn encode(timeline: &Timeline, out: &Path, encoder: &dyn AudioEncoder) -> Result<EncodeReport> {
    let measure = |s: TrackStream| Measured {
        inner: s,
        acc: TrackAccumulator::new(timeline.sample_rate, timeline.frames, false),
    };
    let mut mic = measure(timeline.stream(Track::Mic));
    let mut system = measure(timeline.stream(Track::System));
    let settings = EncodeSettings::speech(timeline.sample_rate);
    let written: Vec<EncodedTrack> = encoder.encode(
        out,
        &settings,
        &mut [
            EncoderTrack {
                title: Track::Mic.as_str(),
                source: &mut mic,
            },
            EncoderTrack {
                title: Track::System.as_str(),
                source: &mut system,
            },
        ],
    )?;
    let frames = timeline.frames;
    if written.len() != 2
        || mic.acc.frames != frames
        || system.acc.frames != frames
        || written.iter().any(|t| t.frames != frames)
    {
        let _ = std::fs::remove_file(out);
        return Err(Error::Internal(format!(
            "{} did not encode the whole recording: read {} mic and {} system frames, \
             wrote {:?}, expected 2 tracks of {frames}",
            encoder.name(),
            mic.acc.frames,
            system.acc.frames,
            written.iter().map(|t| t.frames).collect::<Vec<_>>(),
        )));
    }
    Ok(EncodeReport {
        path: out.to_path_buf(),
        sample_rate: timeline.sample_rate,
        frames: timeline.frames,
        tracks: vec![
            TrackLevel {
                track: Track::Mic,
                frames: mic.acc.frames,
                rms: mic.acc.rms(),
                fingerprint: mic.acc.fingerprint(),
            },
            TrackLevel {
                track: Track::System,
                frames: system.acc.frames,
                rms: system.acc.rms(),
                fingerprint: system.acc.fingerprint(),
            },
        ],
    })
}

struct MeasureSink {
    rate: Option<u32>,
    lost: u64,
    acc: TrackAccumulator,
}

impl MeasureSink {
    fn new(sample_rate: u32, expected_frames: u64) -> Self {
        Self {
            rate: None,
            lost: 0,
            acc: TrackAccumulator::new(sample_rate, expected_frames, true),
        }
    }
}

impl PcmSink for MeasureSink {
    fn format(&mut self, sample_rate: u32) -> Result<()> {
        self.rate = Some(sample_rate);
        Ok(())
    }

    fn lost(&mut self, frames: u64) {
        self.lost += frames;
    }

    fn samples(&mut self, mono: &[f32]) -> Result<()> {
        self.acc.push(mono);
        Ok(())
    }
}

/// Whether a decoded track is as long as the `encoded` one. The slack never
/// grows with the recording: a decoder may drop up to 0.1 s (counted at 16 kHz
/// or more: AVFoundation can drop just over one AAC packet, 1,037 frames seen)
/// and may keep the codec's priming and last-packet padding.
pub fn decoded_length_ok(decoded: u64, encoded: u64, sample_rate: u32) -> bool {
    let dropped = u64::from(sample_rate.max(16_000) / 10);
    encoded.saturating_sub(decoded) <= dropped && decoded.saturating_sub(encoded) <= 4096
}

fn verify_one_track(
    decoders: &DecoderChain,
    report: &EncodeReport,
    index: usize,
    expected: &TrackLevel,
) -> Result<TrackVerification> {
    let mut sink = MeasureSink::new(report.sample_rate, expected.frames);
    let info = decoders.decode_track(&report.path, index, &mut sink)?;
    let fail = |why: String| {
        Err(Error::Decode(format!(
            "{}: {} track does not verify: {why}",
            report.path.display(),
            expected.track.as_str()
        )))
    };
    if info.audio_tracks as usize != report.tracks.len() {
        return fail(format!(
            "the file has {} audio tracks, expected {}",
            info.audio_tracks,
            report.tracks.len()
        ));
    }
    let rate = sink.rate.unwrap_or(info.sample_rate);
    if rate != report.sample_rate {
        return fail(format!(
            "decoded at {rate} Hz, encoded at {} Hz",
            report.sample_rate
        ));
    }
    if !decoded_length_ok(sink.acc.frames, expected.frames, rate) {
        return fail(format!(
            "decoded {} frames, encoded {}",
            sink.acc.frames, expected.frames
        ));
    }
    if sink.lost > 0 {
        return fail(format!("{} frames could not be decoded", sink.lost));
    }
    let decoded_rms = sink.acc.rms();
    let level_ok = if expected.rms > 1e-3 {
        (0.5..=2.0).contains(&(decoded_rms / expected.rms))
    } else {
        decoded_rms < 1e-2
    };
    if !expected.rms.is_finite() || !level_ok {
        return fail(format!(
            "decoded level {decoded_rms:.5}, encoded {:.5}",
            expected.rms
        ));
    }
    if expected.rms >= FINGERPRINT_MIN_RMS {
        let actual_fp = sink.acc.fingerprint();
        // Treat missing decoded fingerprint evidence or clips short enough to
        // be dominated by AAC packet priming/padding (< 250 ms or < 4096
        // frames) as inconclusive rather than false-rejecting valid audio.
        let spectral_duration_ok =
            expected.frames >= SPECTRAL_MIN_FRAMES && expected.frames >= u64::from(rate) / 4;
        if spectral_duration_ok
            && let (Some(expected_diff), Some(decoded_diff)) =
                (expected.fingerprint.diff_ratio, actual_fp.diff_ratio)
        {
            let spectral_ok = if expected_diff > 0.02 {
                (0.60..=1.65).contains(&(decoded_diff / expected_diff))
            } else {
                decoded_diff <= 0.08
            };
            if !expected_diff.is_finite() || !spectral_ok {
                return fail(format!(
                    "decoded spectral ratio {decoded_diff:.4}, encoded {expected_diff:.4}"
                ));
            }
        }
        let n_exp = expected.fingerprint.envelope.len();
        let n_act = actual_fp.envelope.len();
        if n_exp >= 2 && n_act >= n_exp {
            let bin_frames = (expected.frames / n_exp as u64).max(1);
            let drop_frames = u64::from(rate.max(16_000) / 10);
            let max_neg_shift = usize::try_from(drop_frames.div_ceil(bin_frames))
                .unwrap_or(n_exp / 4)
                .clamp(1, n_exp / 4);
            let extra_decoded = sink.acc.frames.saturating_sub(expected.frames).min(4096);
            // Tolerate AAC priming (1024 FFmpeg / 2112 AVAssetWriter -> 2560+
            // frames, expanding into the allocated tail bins when the decoder
            // kept untrimmed priming frames) without hiding half-clip swaps.
            let priming_frames = 2560u64.max(drop_frames).max(extra_decoded);
            let pos_cap = if extra_decoded > 0 {
                n_act.saturating_sub(n_exp).max(n_exp / 4)
            } else {
                n_exp / 4
            };
            let max_pos_shift = usize::try_from(priming_frames.div_ceil(bin_frames))
                .unwrap_or(pos_cap)
                .clamp(1, pos_cap);
            let cosine = best_shifted_envelope_cosine(
                &expected.fingerprint.envelope,
                &actual_fp.envelope,
                max_neg_shift,
                max_pos_shift,
            );
            if !cosine.is_finite() || cosine < 0.70 {
                return fail(format!(
                    "decoded temporal envelope diverged from encoded track (cosine {cosine:.3})"
                ));
            }
        }
    }
    Ok(TrackVerification {
        track: expected.track,
        sample_rate: rate,
        frames: sink.acc.frames,
        rms: decoded_rms,
    })
}

/// Decodes each track of the encoded file and checks rate, length (codec
/// priming/padding allowed) and level against what was encoded, which also
/// catches swapped or mixed tracks when their levels differ.
pub fn verify(decoders: &DecoderChain, report: &EncodeReport) -> Result<Vec<TrackVerification>> {
    if report.tracks.len() <= 1 {
        return report
            .tracks
            .iter()
            .enumerate()
            .map(|(index, expected)| verify_one_track(decoders, report, index, expected))
            .collect();
    }
    let mut results: Vec<Option<Result<TrackVerification>>> =
        (0..report.tracks.len()).map(|_| None).collect();
    std::thread::scope(|s| {
        for ((index, expected), slot) in report.tracks.iter().enumerate().zip(&mut results) {
            s.spawn(move || {
                *slot = Some(verify_one_track(decoders, report, index, expected));
            });
        }
    });
    results
        .into_iter()
        .map(|r| r.expect("track verification thread finished"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::journal::{JournalWriter, SessionMeta, load_manifest};
    use crate::timeline::TimelineOptions;
    use broscribe_platform::encoder::{FakeEncodedDecoder, FakeEncoder};

    fn stopped_journal(root: &Path) -> PathBuf {
        let mut w = JournalWriter::create(root, "f", SessionMeta::default(), 1.0, 1).unwrap();
        w.begin_segment(Track::Mic, 0, None, 1000, 0).unwrap();
        w.begin_segment(Track::System, 0, None, 1000, 0).unwrap();
        w.append(Track::Mic, 0, &vec![0.5; 2500]).unwrap();
        w.append(Track::System, 0, &vec![-0.1; 2000]).unwrap();
        let dir = w.dir().to_path_buf();
        w.finish(2_500_000_000, "user").unwrap();
        dir
    }

    fn timeline(dir: &Path) -> Timeline {
        let manifest = load_manifest(dir).unwrap();
        Timeline::plan(dir, &manifest, &TimelineOptions::default()).unwrap()
    }

    #[test]
    fn encodes_two_tracks_and_verifies_each() {
        let root = tempfile::tempdir().unwrap();
        let dir = stopped_journal(root.path());
        let out = root.path().join("audio.json");
        let encoder = FakeEncoder::default();
        let decoders = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
        let encoded = encode(&timeline(&dir), &out, &encoder).unwrap();
        let verified = verify(&decoders, &encoded).unwrap();
        assert_eq!(encoded.frames, 2500);
        assert_eq!(verified.len(), 2);
        assert_eq!(verified[0].track, Track::Mic);
        assert!((verified[0].rms - 0.5).abs() < 1e-6);
        assert_eq!(verified[1].frames, 2500, "system padded to the mic length");
        assert_eq!(
            encoder.calls.lock().unwrap()[0],
            vec!["mic".to_string(), "system".to_string()]
        );
    }

    #[test]
    fn swapped_tracks_fail_verification() {
        let root = tempfile::tempdir().unwrap();
        let dir = stopped_journal(root.path());
        let out = root.path().join("audio.json");
        let mut report = encode(&timeline(&dir), &out, &FakeEncoder::default()).unwrap();
        report.tracks.swap(0, 1);
        let decoders = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
        assert_eq!(verify(&decoders, &report).unwrap_err().code(), "decode");
    }

    /// Passes on at most `left` frames of a source.
    struct Prefix<'a> {
        source: &'a mut dyn PcmSource,
        left: usize,
    }

    impl PcmSource for Prefix<'_> {
        fn read(&mut self, out: &mut [f32]) -> Result<usize> {
            let n = out.len().min(self.left);
            let n = self.source.read(&mut out[..n])?;
            self.left -= n;
            Ok(n)
        }
    }

    /// Stops after `read` frames of each track, and reports `reported`.
    struct ShortEncoder {
        read: usize,
        reported: u64,
    }

    impl AudioEncoder for ShortEncoder {
        fn name(&self) -> &str {
            "short"
        }

        fn extension(&self) -> &str {
            "json"
        }

        fn encode(
            &self,
            out: &Path,
            settings: &EncodeSettings,
            tracks: &mut [EncoderTrack<'_>],
        ) -> Result<Vec<EncodedTrack>> {
            let mut sources: Vec<_> = tracks
                .iter_mut()
                .map(|t| Prefix {
                    source: &mut *t.source,
                    left: self.read,
                })
                .collect();
            let mut tracks: Vec<_> = sources
                .iter_mut()
                .map(|source| EncoderTrack { title: "t", source })
                .collect();
            let mut written = FakeEncoder::default().encode(out, settings, &mut tracks)?;
            for track in &mut written {
                track.frames = self.reported;
            }
            Ok(written)
        }
    }

    #[test]
    fn an_encoder_that_stops_early_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let dir = stopped_journal(root.path());
        let out = root.path().join("audio.json");
        // Each count alone gives it away: what it read, then what it reports.
        for (read, reported) in [(2000, 2500), (2500, 2499)] {
            let encoder = ShortEncoder { read, reported };
            encode(&timeline(&dir), &out, &encoder).unwrap_err();
            assert!(!out.exists(), "the short file is removed");
        }
    }

    #[test]
    fn decoded_length_allows_codec_padding_but_not_lost_seconds() {
        let two_hours = 2 * 3600 * 48_000;
        assert!(decoded_length_ok(two_hours - 4_800, two_hours, 48_000));
        assert!(!decoded_length_ok(two_hours - 4_801, two_hours, 48_000));
        assert!(decoded_length_ok(two_hours + 4_096, two_hours, 48_000));
        assert!(!decoded_length_ok(two_hours + 4_097, two_hours, 48_000));
        // The floor holds a dropped AAC packet at low rates.
        assert!(decoded_length_ok(two_hours - 1_600, two_hours, 8_000));
        assert!(!decoded_length_ok(two_hours - 1_601, two_hours, 8_000));
    }

    #[test]
    fn verification_refuses_short_lost_and_unmeasurable_audio() {
        use broscribe_platform::fakes::FakeDecoder;
        // Verifies 1,000 silent decoded frames, `lost` of them reported lost.
        let check = |lost, frames, rms| {
            let report = EncodeReport {
                path: PathBuf::from("synthetic.m4a"),
                sample_rate: 16_000,
                frames,
                tracks: vec![TrackLevel {
                    track: Track::Mic,
                    frames,
                    rms,
                    fingerprint: TrackFingerprint::default(),
                }],
            };
            let decoder = FakeDecoder::new("t", 16_000, vec![0.0; 1_000]).losing(lost);
            verify(&DecoderChain::new(vec![Box::new(decoder)]), &report)
        };
        check(0, 1_000, 0.0).unwrap();
        check(0, 1_000 + 1_601, 0.0).unwrap_err();
        check(1, 1_000, 0.0).unwrap_err();
        check(0, 1_000, f64::NAN).unwrap_err();
    }

    fn sine_track(rate: u32, frames: usize, hz: f64, amp: f32) -> Vec<f32> {
        (0..frames)
            .map(|i| amp * (std::f64::consts::TAU * hz * i as f64 / f64::from(rate)).sin() as f32)
            .collect()
    }

    fn journal_with_tracks(root: &Path, rate: u32, mic: &[f32], system: &[f32]) -> PathBuf {
        let mut w = JournalWriter::create(root, "fp", SessionMeta::default(), 2.0, 1).unwrap();
        w.begin_segment(Track::Mic, 0, None, rate, 0).unwrap();
        w.begin_segment(Track::System, 0, None, rate, 0).unwrap();
        w.append(Track::Mic, 0, mic).unwrap();
        w.append(Track::System, 0, system).unwrap();
        let dir = w.dir().to_path_buf();
        let ns = (mic.len().max(system.len()) as u64 * 1_000_000_000) / u64::from(rate);
        w.finish(ns, "user").unwrap();
        dir
    }

    struct DuplicateMicIntoSystem;

    impl AudioEncoder for DuplicateMicIntoSystem {
        fn name(&self) -> &str {
            "duplicate-mic"
        }
        fn extension(&self) -> &str {
            "json"
        }
        fn encode(
            &self,
            out: &Path,
            settings: &EncodeSettings,
            tracks: &mut [EncoderTrack<'_>],
        ) -> Result<Vec<EncodedTrack>> {
            let written = FakeEncoder::default().encode(out, settings, tracks)?;
            let mut payload: serde_json::Value =
                serde_json::from_slice(&std::fs::read(out).unwrap()).unwrap();
            payload["tracks"][1]["samples"] = payload["tracks"][0]["samples"].clone();
            std::fs::write(out, payload.to_string()).unwrap();
            Ok(written)
        }
    }

    #[test]
    fn equal_level_duplicated_tracks_fail_verification_on_spectrum_and_timing() {
        let decoders = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);

        // 1. Equal overall RMS, distinct frequencies (350 Hz vs 1000 Hz) -> spectral ratio catches it.
        let root1 = tempfile::tempdir().unwrap();
        let mic = sine_track(16_000, 32_000, 350.0, 0.25);
        let sys = sine_track(16_000, 32_000, 1000.0, 0.25);
        let dir1 = journal_with_tracks(root1.path(), 16_000, &mic, &sys);
        let out1 = root1.path().join("dup-spec.json");
        let report1 = encode(&timeline(&dir1), &out1, &DuplicateMicIntoSystem).unwrap();
        assert_eq!(verify(&decoders, &report1).unwrap_err().code(), "decode");

        // 2. Equal overall RMS and identical frequency, active in opposite halves -> envelope catches it.
        let root2 = tempfile::tempdir().unwrap();
        let mut mic_t = sine_track(16_000, 16_000, 440.0, 0.25);
        mic_t.extend(std::iter::repeat_n(0.0, 16_000));
        let mut sys_t = vec![0.0; 16_000];
        sys_t.extend(sine_track(16_000, 16_000, 440.0, 0.25));
        let dir2 = journal_with_tracks(root2.path(), 16_000, &mic_t, &sys_t);
        let out2 = root2.path().join("dup-time.json");
        let report2 = encode(&timeline(&dir2), &out2, &DuplicateMicIntoSystem).unwrap();
        assert_eq!(verify(&decoders, &report2).unwrap_err().code(), "decode");
    }

    #[test]
    fn legitimately_identical_and_silent_tracks_pass_verification() {
        let decoders = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);

        // 1. Two genuinely identical tracks pass because each verifies against its own source.
        let root1 = tempfile::tempdir().unwrap();
        let same = sine_track(16_000, 32_000, 440.0, 0.25);
        let dir1 = journal_with_tracks(root1.path(), 16_000, &same, &same);
        let out1 = root1.path().join("same.json");
        let report1 = encode(&timeline(&dir1), &out1, &FakeEncoder::default()).unwrap();
        verify(&decoders, &report1).unwrap();

        // 2. Two silent tracks pass.
        let root2 = tempfile::tempdir().unwrap();
        let silent = vec![0.0; 32_000];
        let dir2 = journal_with_tracks(root2.path(), 16_000, &silent, &silent);
        let out2 = root2.path().join("silent.json");
        let report2 = encode(&timeline(&dir2), &out2, &FakeEncoder::default()).unwrap();
        verify(&decoders, &report2).unwrap();
    }

    #[test]
    fn real_aac_quiet_levels_and_boundary_pulses_verify_on_symphonia_and_ffmpeg() {
        let encoder = broscribe_platform::ffmpeg_encoder::FfmpegEncoder::locate();
        if !encoder.is_available() {
            return;
        }
        let normal = DecoderChain::new(vec![
            Box::new(broscribe_platform::symphonia_decoder::SymphoniaDecoder::new()),
            Box::new(broscribe_platform::ffmpeg_decoder::FfmpegDecoder::locate()),
        ]);
        let ff = DecoderChain::new(vec![Box::new(
            broscribe_platform::ffmpeg_decoder::FfmpegDecoder::locate(),
        )]);
        let root = tempfile::tempdir().unwrap();

        // 1. Quiet below guard, just above guard (5e-3), normal, silence, and
        //    mic boundary pulses across 16 and 48 kHz.
        for rate in [16_000u32, 48_000] {
            for (k, level) in [0.0010005, 0.0051, 0.1, 0.0, 0.1, 0.1]
                .into_iter()
                .enumerate()
            {
                let frames = (rate * 2) as usize;
                let name = format!("case-{rate}-{k}");
                let mut w =
                    JournalWriter::create(root.path(), &name, SessionMeta::default(), 1.0, 1)
                        .unwrap();
                for (track, hz, vol) in [(Track::Mic, 300.0, level), (Track::System, 711.0, 0.17)] {
                    let v: Vec<f32> = (0..frames)
                        .map(|i| {
                            let t = i as f64 / f64::from(rate);
                            let scale = if track == Track::Mic && k >= 4 {
                                let start = if k == 4 { 0.477 } else { 0.490 };
                                if (start..0.500).contains(&t) {
                                    1.0
                                } else {
                                    0.0
                                }
                            } else {
                                1.0
                            };
                            (scale
                                * vol
                                * std::f64::consts::SQRT_2
                                * (std::f64::consts::TAU * hz * t).sin())
                                as f32
                        })
                        .collect();
                    w.begin_segment(track, 0, None, rate, 0).unwrap();
                    w.append(track, 0, &v).unwrap();
                }
                let dir = w.dir().to_owned();
                w.finish(2_000_000_000, "user").unwrap();
                let report = encode(&timeline(&dir), &dir.join("audio.m4a"), &encoder).unwrap();
                verify(&normal, &report)
                    .unwrap_or_else(|e| panic!("rate={rate} case={k} normal chain failed: {e}"));
                verify(&ff, &report)
                    .unwrap_or_else(|e| panic!("rate={rate} case={k} ffmpeg chain failed: {e}"));
            }
        }

        // 2. Short low-frequency clips (50–100 ms at 48 kHz), 21 kHz ultrasonic
        //    component stripped by AAC, and tail speech at 8/16/48 kHz (both
        //    1 s 0.92–1.00 s and 2 s 1.85–2.00 s).
        for (idx, (rate, millis, freq, hi, tail_start_s)) in [
            (48_000u32, 100u64, 60.0f64, 0.0f64, None),
            (48_000, 50, 80.0, 0.0, None),
            (48_000, 2000, 60.0, 0.13, None),
            (16_000, 1000, 440.0, 0.0, Some(0.92)),
            (8_000, 1000, 440.0, 0.0, Some(0.92)),
            (8_000, 2000, 440.0, 0.0, Some(1.85)),
        ]
        .into_iter()
        .enumerate()
        {
            let frames = (u64::from(rate) * millis / 1000) as usize;
            let name = format!("edge-{idx}-{rate}");
            let mut w =
                JournalWriter::create(root.path(), &name, SessionMeta::default(), 1.0, 1).unwrap();
            for track in Track::ALL {
                let v: Vec<f32> = (0..frames)
                    .map(|i| {
                        let t = i as f64 / f64::from(rate);
                        let w_rad = std::f64::consts::TAU * t;
                        if track == Track::Mic {
                            if let Some(start) = tail_start_s {
                                if t >= start {
                                    (0.1 * (freq * w_rad).sin()) as f32
                                } else {
                                    0.0
                                }
                            } else {
                                (0.01 * ((freq * w_rad).cos() + hi * (21_000.0 * w_rad).sin()))
                                    as f32
                            }
                        } else {
                            (0.17 * (711.0 * w_rad).sin()) as f32
                        }
                    })
                    .collect();
                w.begin_segment(track, 0, None, rate, 0).unwrap();
                w.append(track, 0, &v).unwrap();
            }
            let dir = w.dir().to_owned();
            w.finish(millis * 1_000_000, "user").unwrap();
            let report = encode(&timeline(&dir), &dir.join("audio.m4a"), &encoder).unwrap();
            verify(&normal, &report)
                .unwrap_or_else(|e| panic!("edge {idx} ({rate} Hz) normal failed: {e}"));
            verify(&ff, &report)
                .unwrap_or_else(|e| panic!("edge {idx} ({rate} Hz) ffmpeg failed: {e}"));
        }

        // 3. System-track boundary burst, quiet, identical and silence across 16/44.1/48 kHz.
        for rate in [16_000u32, 44_100, 48_000] {
            let len = (rate * 2) as usize;
            let width = len / 100; // 20 ms
            let end = rate as usize / 2; // 500 ms boundary
            for profile in ["boundary", "quiet", "identical", "silence"] {
                let mut mic = vec![0.0f32; len];
                let mut sys = vec![0.0f32; len];
                for i in 0..len {
                    let t = i as f64 / f64::from(rate);
                    let tone = |hz: f64| (std::f64::consts::TAU * hz * t).sin() as f32;
                    mic[i] = 0.18 * tone(440.0);
                    sys[i] = match profile {
                        "boundary" if (end - width..end).contains(&i) => {
                            let env = (std::f64::consts::PI * (i + width - end) as f64
                                / width as f64)
                                .sin();
                            0.25 * tone(900.0) * (env * env) as f32
                        }
                        "quiet" => 0.00143 * tone(900.0),
                        "identical" => mic[i],
                        _ => 0.0,
                    };
                }
                let name = format!("sys-{rate}-{profile}");
                let mut w =
                    JournalWriter::create(root.path(), &name, SessionMeta::default(), 2.0, 1)
                        .unwrap();
                for (track, samples) in [(Track::Mic, &mic), (Track::System, &sys)] {
                    w.begin_segment(track, 0, None, rate, 0).unwrap();
                    w.append(track, 0, samples).unwrap();
                }
                let dir = w.dir().to_owned();
                w.finish(2_000_000_000, "user").unwrap();
                let report = encode(&timeline(&dir), &dir.join("audio.m4a"), &encoder).unwrap();
                verify(&normal, &report).unwrap_or_else(|e| {
                    panic!("rate={rate} profile={profile} normal chain failed: {e}")
                });
                verify(&ff, &report).unwrap_or_else(|e| {
                    panic!("rate={rate} profile={profile} ffmpeg chain failed: {e}")
                });
            }
        }
    }

    #[test]
    fn simulated_avassetwriter_2112_priming_tail_verifies_while_truncation_and_swap_fail() {
        // Simulate untrimmed 2,112-frame AVAssetWriter priming on 1.0 s 8 kHz
        // and 16 kHz tail speech (0.92..1.00 s): extra tail bins align cleanly,
        // while half-clip swaps and truncated/silenced tails still fail.
        struct PrimedDecoder {
            priming: usize,
            drop_tail: usize,
            swap_tracks: bool,
        }
        impl broscribe_platform::MediaDecoder for PrimedDecoder {
            fn name(&self) -> &str {
                "primed-decoder"
            }
            fn probe(&self, path: &Path) -> Result<broscribe_platform::MediaInfo> {
                FakeEncodedDecoder.probe(path)
            }
            fn decode(
                &self,
                path: &Path,
                sink: &mut dyn PcmSink,
            ) -> Result<broscribe_platform::MediaInfo> {
                self.decode_track(path, 0, sink)
            }
            fn decode_track(
                &self,
                path: &Path,
                track_index: usize,
                sink: &mut dyn PcmSink,
            ) -> Result<broscribe_platform::MediaInfo> {
                let mut inner = broscribe_platform::fakes::CollectSink::default();
                let idx = if self.swap_tracks {
                    1 - track_index
                } else {
                    track_index
                };
                let info = FakeEncodedDecoder.decode_track(path, idx, &mut inner)?;
                sink.format(inner.sample_rate.unwrap_or(info.sample_rate))?;
                let mut out = vec![0.0f32; self.priming];
                let keep = inner.samples.len().saturating_sub(self.drop_tail);
                out.extend_from_slice(&inner.samples[..keep]);
                sink.samples(&out)?;
                Ok(info)
            }
        }

        for rate in [8_000u32, 16_000] {
            let frames = rate as usize;
            let start = (frames * 92) / 100;
            let mut mic = vec![0.0f32; frames];
            for (i, s) in mic.iter_mut().enumerate().skip(start) {
                let t = i as f64 / f64::from(rate);
                *s = 0.1 * (std::f64::consts::TAU * 440.0 * t).sin() as f32;
            }
            let sys = sine_track(rate, frames, 711.0, 0.17);
            let root = tempfile::tempdir().unwrap();
            let dir = journal_with_tracks(root.path(), rate, &mic, &sys);
            let out = root.path().join("tail.json");
            let report = encode(&timeline(&dir), &out, &FakeEncoder::default()).unwrap();

            let primed = DecoderChain::new(vec![Box::new(PrimedDecoder {
                priming: 2112,
                drop_tail: 0,
                swap_tracks: false,
            })]);
            verify(&primed, &report).unwrap_or_else(|e| panic!("rate={rate} primed failed: {e}"));

            let truncated = DecoderChain::new(vec![Box::new(PrimedDecoder {
                priming: 0,
                drop_tail: frames / 4,
                swap_tracks: false,
            })]);
            assert_eq!(verify(&truncated, &report).unwrap_err().code(), "decode");

            let swapped = DecoderChain::new(vec![Box::new(PrimedDecoder {
                priming: 0,
                drop_tail: 0,
                swap_tracks: true,
            })]);
            assert_eq!(verify(&swapped, &report).unwrap_err().code(), "decode");
        }
    }
}
