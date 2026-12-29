//! Pure-Rust built-in WebRTC RNN VAD (`sonora-agc2`), configured from the
//! registry's `params` without any external model download.

use broscribe_core::{Error, Result};
use sonora_agc2::vad_wrapper::VoiceActivityDetectorWrapper;
use sonora_simd::SimdBackend;

use crate::adapters::{OfflineSpeech, SpeechSegment, Vad};
use crate::registry::ModelEntry;
use crate::sherpa::{MAX_SEGMENT_S, SAMPLE_RATE, pad_and_merge, split_long};

/// 10 ms at 16 kHz, matching `VoiceActivityDetectorWrapper`'s frame size.
const FRAME_10MS: usize = 160;
const FRAMES_PER_S: f64 = 100.0;
const SPLIT_FRAME: usize = 512;
const FLOAT_S16_SCALE: f32 = 32_768.0;
const FLOAT_S16_MIN: f32 = -32_768.0;
const FLOAT_S16_MAX: f32 = 32_767.0;

/// Built-in pure-Rust WebRTC RNN VAD adapter.
#[derive(Clone, Debug)]
pub struct WebRtcVad {
    backend: SimdBackend,
    threshold: f32,
    min_speech_s: f64,
    min_silence_s: f64,
    max_speech_s: f64,
    speech_pad_s: f64,
}

impl WebRtcVad {
    /// Constructs the adapter from a registry entry's parameters.
    pub fn from_entry(entry: &ModelEntry) -> Result<Self> {
        let threshold = validated_param(
            entry,
            "threshold",
            0.5,
            |v| {
                let threshold = v as f32;
                threshold > 0.0 && threshold < 1.0
            },
            "strictly between 0 and 1",
        )?;
        let min_speech_s = validated_param(
            entry,
            "min_speech_duration",
            0.25,
            |v| v >= 0.0,
            "finite and non-negative",
        )?;
        let min_silence_s = validated_param(
            entry,
            "min_silence_duration",
            0.5,
            |v| v >= 0.0,
            "finite and non-negative",
        )?;
        let max_speech_s = validated_param(
            entry,
            "max_speech_duration",
            28.0,
            |v| v > 0.0,
            "finite and positive",
        )?;
        let speech_pad_s = validated_param(
            entry,
            "speech_pad_ms",
            30.0,
            |v| v >= 0.0,
            "finite and non-negative",
        )? / 1000.0;
        Ok(Self {
            backend: sonora_simd::detect_backend(),
            threshold: threshold as f32,
            min_speech_s,
            min_silence_s,
            max_speech_s,
            speech_pad_s,
        })
    }
}

impl Vad for WebRtcVad {
    fn segments(&mut self, samples_16k: &[f32]) -> Result<Vec<SpeechSegment>> {
        Ok(self.offline_segments(samples_16k)?.regions)
    }

    fn voice_segments(&mut self, samples_16k: &[f32]) -> Result<Vec<SpeechSegment>> {
        Ok(self.detect(samples_16k, 0).regions)
    }

    fn offline_segments(&mut self, samples_16k: &[f32]) -> Result<OfflineSpeech> {
        let pad_samples = (self.speech_pad_s * f64::from(SAMPLE_RATE)).round() as usize;
        Ok(self.detect(samples_16k, pad_samples))
    }
}

impl WebRtcVad {
    fn detect(&self, samples_16k: &[f32], pad_samples: usize) -> OfflineSpeech {
        if samples_16k.is_empty() {
            return OfflineSpeech::default();
        }
        let mut detector = VoiceActivityDetectorWrapper::new(self.backend, SAMPLE_RATE);
        let min_silence_frames = ((self.min_silence_s * FRAMES_PER_S).round() as usize).max(1);
        let min_speech_frames = (self.min_speech_s * FRAMES_PER_S).round() as usize;

        let mut frame_buf = [0.0_f32; FRAME_10MS];
        let mut spans = Vec::new();
        let mut start_frame: Option<usize> = None;
        let mut last_speech_frame = 0usize;
        let mut silence_frames = 0usize;

        for (frame_idx, chunk) in samples_16k.chunks(FRAME_10MS).enumerate() {
            frame_buf.fill(0.0);
            for (dst, &sample) in frame_buf.iter_mut().zip(chunk) {
                *dst = if sample.is_finite() {
                    (sample * FLOAT_S16_SCALE).clamp(FLOAT_S16_MIN, FLOAT_S16_MAX)
                } else {
                    0.0
                };
            }
            let prob = detector.analyze(&frame_buf);
            if prob >= self.threshold {
                if start_frame.is_none() {
                    start_frame = Some(frame_idx);
                }
                last_speech_frame = frame_idx;
                silence_frames = 0;
            } else if let Some(start) = start_frame {
                silence_frames += 1;
                if silence_frames >= min_silence_frames {
                    let end = last_speech_frame + 1;
                    if end - start >= min_speech_frames {
                        spans.push((start * FRAME_10MS, end * FRAME_10MS));
                    }
                    start_frame = None;
                    silence_frames = 0;
                }
            }
        }
        if let Some(start) = start_frame {
            let end = last_speech_frame + 1;
            if end - start >= min_speech_frames {
                spans.push((
                    start * FRAME_10MS,
                    (end * FRAME_10MS).min(samples_16k.len()),
                ));
            }
        }
        if spans.is_empty() {
            return OfflineSpeech::default();
        }

        let merged = pad_and_merge(spans.iter().copied(), pad_samples, samples_16k.len());

        let max_len = ((self.max_speech_s.min(MAX_SEGMENT_S)) * f64::from(SAMPLE_RATE)) as usize;
        let sr = f64::from(SAMPLE_RATE);
        let regions = split_long(samples_16k, &merged, max_len, SPLIT_FRAME, 0)
            .into_iter()
            .map(|(start, end)| SpeechSegment {
                start_s: start as f64 / sr,
                end_s: end as f64 / sr,
            })
            .collect();
        OfflineSpeech {
            regions,
            detected_samples: (pad_samples > 0).then_some(spans),
        }
    }
}

fn validated_param(
    entry: &ModelEntry,
    key: &str,
    default: f64,
    valid: impl FnOnce(f64) -> bool,
    requirement: &str,
) -> Result<f64> {
    let val = entry.param_f64(key)?.unwrap_or(default);
    if !val.is_finite() || !valid(val) {
        return Err(Error::InvalidInput(format!(
            "model {}: parameter `{key}` must be {requirement}",
            entry.id
        )));
    }
    Ok(val)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_entry() -> ModelEntry {
        crate::Registry::builtin()
            .unwrap()
            .get("webrtc-vad")
            .unwrap()
            .clone()
    }

    #[test]
    fn empty_and_silence_produce_no_speech_segments() {
        let mut vad = WebRtcVad::from_entry(&test_entry()).unwrap();
        assert!(vad.segments(&[]).unwrap().is_empty());
        let silence = vec![0.0_f32; 3 * SAMPLE_RATE as usize];
        assert!(vad.segments(&silence).unwrap().is_empty());

        // Non-finite samples count as silence even past the minimum speech duration.
        let non_finite = [f32::NAN, f32::INFINITY, f32::NEG_INFINITY];
        assert!(vad.segments(&non_finite).unwrap().is_empty());
        let sustained = non_finite.repeat(SAMPLE_RATE as usize);
        assert!(vad.segments(&sustained).unwrap().is_empty());
    }

    #[test]
    fn detects_speech_in_sample_clip_and_trims_surrounding_silence() {
        let mut vad = WebRtcVad::from_entry(&test_entry()).unwrap();
        let clip = crate::sample_clip_5s_pcm16k();
        let clip_segs = vad.segments(&clip).unwrap();
        assert!(!clip_segs.is_empty(), "expected speech in sample clip");
        assert!(
            clip_segs
                .iter()
                .all(|s| s.start_s >= 0.0 && s.end_s <= 5.0 && s.end_s > s.start_s),
            "{clip_segs:?}"
        );

        // Calling segments() again must produce bit-exact results (no state bleed).
        assert_eq!(vad.segments(&clip).unwrap(), clip_segs);

        // Surrounded by 1 s of silence before and after: leading/trailing silence is trimmed.
        let mut padded = vec![0.0_f32; SAMPLE_RATE as usize];
        padded.extend(&clip);
        padded.extend(std::iter::repeat_n(0.0_f32, SAMPLE_RATE as usize));
        let padded_segs = vad.segments(&padded).unwrap();
        assert!(!padded_segs.is_empty());
        assert!(padded_segs[0].start_s >= 0.9, "{padded_segs:?}");
        assert!(padded_segs.last().unwrap().end_s <= 6.2, "{padded_segs:?}");
        let offline = vad.offline_segments(&padded).unwrap();
        let detected = offline.detected_samples.unwrap();
        let voice = vad.voice_segments(&padded).unwrap();
        assert_eq!(
            voice[0].start_s,
            detected[0].0 as f64 / f64::from(SAMPLE_RATE)
        );
        assert!(voice[0].start_s > padded_segs[0].start_s);
        assert_eq!(vad.segments(&padded).unwrap(), padded_segs);
    }

    #[test]
    fn splits_long_speech_and_filters_short_bursts() {
        let clip = crate::sample_clip_5s_pcm16k();
        let voiced = &clip[9_600..32_000];
        let mut unsplit_vad = WebRtcVad::from_entry(&test_entry()).unwrap();
        let unsplit_segs = unsplit_vad.segments(voiced).unwrap();
        assert_eq!(
            unsplit_segs.len(),
            1,
            "expected single voiced span: {unsplit_segs:?}"
        );
        let unsplit_total: f64 = unsplit_segs.iter().map(|s| s.end_s - s.start_s).sum();
        assert!(
            unsplit_total > 0.75,
            "expected span > 0.75 s: {unsplit_segs:?}"
        );

        let mut split_entry = test_entry();
        split_entry
            .params
            .insert("max_speech_duration".into(), toml::Value::Float(0.75));
        let mut split_vad = WebRtcVad::from_entry(&split_entry).unwrap();
        let split_segs = split_vad.segments(voiced).unwrap();
        assert!(
            split_segs.len() >= 2,
            "expected split into >= 2 segments: {split_segs:?}"
        );
        assert!(
            split_segs
                .iter()
                .all(|s| s.end_s - s.start_s <= 0.75 + 1e-6),
            "expected split <= 0.75 s: {split_segs:?}"
        );
        let split_total: f64 = split_segs.iter().map(|s| s.end_s - s.start_s).sum();
        assert!(
            (split_total - unsplit_total).abs() < 0.05,
            "splitting should preserve speech duration: unsplit={unsplit_total} split={split_total}"
        );

        // Non-finite samples inside the first candidate split frame must not
        // distort quietest-frame selection when splitting.
        let mut voiced_nan = voiced.to_vec();
        let first_candidate = ((unsplit_segs[0].start_s * f64::from(SAMPLE_RATE)).round() as usize
            + SPLIT_FRAME)
            .min(voiced_nan.len().saturating_sub(2));
        voiced_nan[512] = f32::NAN;
        voiced_nan[513] = f32::NAN;
        voiced_nan[first_candidate] = f32::NAN;
        voiced_nan[first_candidate + 1] = f32::NAN;
        let nan_split_segs = split_vad.segments(&voiced_nan).unwrap();
        assert!(
            nan_split_segs.len() >= 2,
            "expected NaN-contaminated voiced stretch to split into >= 2 segments: {nan_split_segs:?}"
        );
        assert!(
            nan_split_segs.iter().all(|s| s.start_s.is_finite()
                && s.end_s.is_finite()
                && s.end_s - s.start_s <= 0.75 + 1e-6),
            "expected finite split segments <= 0.75 s: {nan_split_segs:?}"
        );

        // Short-burst filtering: a genuinely voiced 40 ms slice (samples at 0.70-0.74 s)
        // is detected when min_speech_duration = 0.0, and filtered out by default (0.25 s).
        let burst: Vec<f32> = std::iter::repeat_n(0.0_f32, SAMPLE_RATE as usize)
            .chain(clip[11_200..11_840].iter().copied())
            .chain(std::iter::repeat_n(0.0_f32, SAMPLE_RATE as usize))
            .collect();
        let mut allow_short_entry = test_entry();
        allow_short_entry
            .params
            .insert("min_speech_duration".into(), toml::Value::Float(0.0));
        let mut allow_short_vad = WebRtcVad::from_entry(&allow_short_entry).unwrap();
        let short_segs = allow_short_vad.segments(&burst).unwrap();
        assert!(
            !short_segs.is_empty(),
            "expected control min_speech_duration=0.0 to detect the voiced 40 ms slice"
        );
        assert!(unsplit_vad.segments(&burst).unwrap().is_empty());
    }

    #[test]
    fn invalid_vad_parameters_are_rejected() {
        for (key, value) in [
            ("threshold", toml::Value::Float(0.0)),
            ("threshold", toml::Value::Float(1e-50)),
            ("threshold", toml::Value::Float(0.999_999_999)),
            ("threshold", toml::Value::Float(1.0)),
            ("min_speech_duration", toml::Value::Float(-0.1)),
            ("min_silence_duration", toml::Value::Float(-0.5)),
            ("max_speech_duration", toml::Value::Float(0.0)),
            ("speech_pad_ms", toml::Value::Float(-1.0)),
        ] {
            let mut entry = test_entry();
            entry.params.insert(key.into(), value);
            assert_eq!(
                WebRtcVad::from_entry(&entry).unwrap_err().code(),
                "invalid_input",
                "key={key}"
            );
        }
    }
}
