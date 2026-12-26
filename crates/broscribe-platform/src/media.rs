//! Media decoding: every decoder emits mono f32 PCM at the stream's decoded
//! sample rate. Resampling to 16 kHz happens in the pipeline.

use std::path::Path;

use chrono::{DateTime, FixedOffset};

use crate::{Error, Result};

/// Metadata for one audio track, indexed independently of video streams.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TrackInfo {
    pub index: usize,
    pub channels: u16,
    pub sample_rate: u32,
    pub language: Option<String>,
    pub title: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct MediaInfo {
    /// Rate of the decoded (mono) output.
    pub sample_rate: u32,
    /// Channels in the source before downmixing.
    pub channels: u16,
    pub duration_s: Option<f64>,
    /// Container creation time, when the file records one.
    pub created_at: Option<DateTime<FixedOffset>>,
    pub audio_tracks: u32,
    /// Audio tracks in the same order accepted by `decode_track`.
    pub tracks: Vec<TrackInfo>,
    /// Container format name, e.g. `mp4`, `wav`.
    pub container: String,
}

/// Receives decoded audio. `format` is called exactly once, before any `samples`.
pub trait PcmSink {
    fn format(&mut self, sample_rate: u32) -> Result<()>;
    /// Optional hint of total source-rate mono frames about to be emitted
    /// (called after `format`), letting sinks pre-reserve output capacity once
    /// instead of repeatedly reallocating during long decodes.
    fn reserve_hint(&mut self, _frames: usize) {}
    /// `frames` of the silence sent to `samples` stand in for audio the
    /// decoder could not read or found missing. Codec priming and padding are
    /// not lost audio.
    fn lost(&mut self, _frames: u64) {}
    fn samples(&mut self, mono: &[f32]) -> Result<()>;
}

/// Converts a timestamp (`value / timescale` seconds) to the nearest frame
/// index at `rate` using symmetric integer rounding, preventing 1-frame
/// truncation drift on non-integer packet durations (such as 1024-sample AAC
/// packets expressed in 100 ns Media Foundation units).
pub fn frame_position_rounded(value: i64, timescale: u32, rate: u32) -> Option<i128> {
    if timescale == 0 || rate == 0 {
        return None;
    }
    let scaled = i128::from(value) * i128::from(rate);
    let denom = i128::from(timescale);
    let half = denom / 2;
    Some(if scaled >= 0 {
        (scaled + half) / denom
    } else {
        -((-scaled + half) / denom)
    })
}

/// Emits `frames` zero samples to `sink` in bounded chunks, reusing `scratch`,
/// and records them via [`PcmSink::lost`].
pub fn emit_silence(sink: &mut dyn PcmSink, frames: u64, scratch: &mut Vec<f32>) -> Result<u64> {
    const CHUNK: u64 = 8_192;
    if frames == 0 {
        return Ok(0);
    }
    sink.lost(frames);
    let mut left = frames;
    while left > 0 {
        let n = left.min(CHUNK) as usize;
        scratch.clear();
        scratch.resize(n, 0.0);
        sink.samples(scratch)?;
        left -= n as u64;
    }
    Ok(frames)
}

/// Maximum cumulative silence synthesized for internal timestamp gaps when
/// container duration is absent or implausibly large (5 minutes). Bounds
/// memory against corrupt timestamps without limiting valid continuous
/// recordings.
pub const MAX_INJECTED_SILENCE_S: f64 = 300.0;
/// Hard output safety ceiling (24 hours) for decoded audio, bounding both
/// total decoded frames and the maximum silence budget even when a container
/// declares a multi-day duration.
pub const MAX_DECODE_OUTPUT_S: f64 = 24.0 * 3600.0;
/// Upper bound on plausible container track duration (7 days) used when
/// turning floating-point seconds into frame counts without integer overflow.
pub const MAX_PLAUSIBLE_DURATION_S: f64 = 7.0 * 24.0 * 3600.0;

/// Upper bound on plausible declared track frames (+ 1 s), guarded against
/// non-finite, negative, or implausibly large `duration_s` values.
pub(crate) fn declared_max_frames(duration_s: Option<f64>, rate: u32) -> Option<u64> {
    let dur =
        duration_s.filter(|d| d.is_finite() && *d >= 0.0 && *d <= MAX_PLAUSIBLE_DURATION_S)?;
    let max = (dur * f64::from(rate)).ceil() + f64::from(rate);
    (max.is_finite() && max <= u64::MAX as f64).then_some(max as u64)
}

/// Tracks decoded sample positions in output frames so native decoders share
/// one gap-filling policy with the FFmpeg fallback:
/// - Leading offsets before the first audio sample are never padded.
/// - Internal gaps larger than 1 ms (absorbing container timestamp rounding
///   without missing real packets) are filled with silence + [`PcmSink::lost`].
/// - Overlaps are never padded.
/// - Cumulative injected silence is bounded by
///   `min(duration_s + 1 s, MAX_DECODE_OUTPUT_S)` when a plausible declared
///   duration exists (allowing real gaps such as a long muted participant track
///   while rejecting corrupt jumps), or [`MAX_INJECTED_SILENCE_S`] (5 minutes)
///   when declared duration is absent or implausible.
/// - Total emitted decoded output is bounded by [`MAX_DECODE_OUTPUT_S`] (24 h),
///   so continuous audio and in-budget gaps in short-header recordings stay
///   allowed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DecodeTimeline {
    next: Option<i128>,
    min_gap_frames: i128,
    injected_frames: u64,
    emitted_frames: u64,
    silence_budget: u64,
    hard_limit: u64,
}

impl DecodeTimeline {
    pub fn new(duration_s: Option<f64>, rate: u32) -> Self {
        let hard_limit = (MAX_DECODE_OUTPUT_S as u64).saturating_mul(u64::from(rate));
        let fallback_budget = (MAX_INJECTED_SILENCE_S as u64).saturating_mul(u64::from(rate));
        let silence_budget =
            declared_max_frames(duration_s, rate).map_or(fallback_budget, |d| d.min(hard_limit));
        Self {
            next: None,
            min_gap_frames: i128::from(rate / 1000),
            injected_frames: 0,
            emitted_frames: 0,
            silence_budget,
            hard_limit,
        }
    }

    /// Frames of silence for a confirmed internal hole before `pts`; `0` before
    /// the first audio sample, for overlaps, for sub-millisecond container
    /// rounding jitter, or when `pts` is unknown.
    pub fn gap_before(&self, pts: Option<i128>) -> Result<u64> {
        if self.emitted_frames > self.hard_limit {
            return Err(Error::Decode(
                "decoded audio exceeds safe output frame bound".into(),
            ));
        }
        let (Some(next), Some(pts)) = (self.next, pts) else {
            return Ok(0);
        };
        let delta = pts.saturating_sub(next);
        if delta <= self.min_gap_frames {
            return Ok(0);
        }
        let gap = u64::try_from(delta)
            .map_err(|_| Error::Decode("decoded audio jumps too far".into()))?;
        if self.injected_frames.saturating_add(gap) > self.silence_budget {
            return Err(Error::Decode(format!(
                "decoded audio discontinuity ({gap} frames) exceeds silence budget"
            )));
        }
        if self.emitted_frames.saturating_add(gap) > self.hard_limit {
            return Err(Error::Decode(
                "decoded audio exceeds safe output frame bound".into(),
            ));
        }
        Ok(gap)
    }

    /// Advances past `gap` frames of emitted silence and `frames` decoded at
    /// `pts` (or right after the previous sample when `pts` is unknown).
    ///
    /// When `self.next` is already anchored and a small positive delta was
    /// suppressed (`gap == 0` with `pts > next`), `next` advances by `frames`
    /// only so genuine cumulative sub-1 ms gaps accumulate until they cross
    /// `min_gap_frames` and get padded cleanly.
    pub fn advance(&mut self, pts: Option<i128>, gap: u64, frames: usize) {
        self.injected_frames = self.injected_frames.saturating_add(gap);
        self.emitted_frames = self
            .emitted_frames
            .saturating_add(gap)
            .saturating_add(frames as u64);
        let frames = frames as i128;
        self.next = match (pts, self.next) {
            (Some(pts), Some(_)) if gap > 0 => Some(pts.saturating_add(frames)),
            (Some(pts), Some(next)) if pts > next => Some(next.saturating_add(frames)),
            (Some(pts), Some(next)) => Some(next.max(pts.saturating_add(frames))),
            (Some(pts), None) => Some(pts.saturating_add(frames)),
            (None, next) => next.map(|next| next.saturating_add(frames)),
        };
    }
}

pub trait MediaDecoder: Send + Sync {
    fn name(&self) -> &str;
    /// Whether this decoder's backing runtime/binaries are available.
    fn is_available(&self) -> bool {
        true
    }
    /// Reads metadata without decoding the audio.
    fn probe(&self, path: &Path) -> Result<MediaInfo>;
    /// Reads metadata for the `index`-th audio track (0-based, in container
    /// order) without decoding the audio. Decoders that inspect one stream at
    /// a time override this; the default probes the container and verifies
    /// that track `index` exists.
    fn probe_track(&self, path: &Path, index: usize) -> Result<MediaInfo> {
        let info = self.probe(path)?;
        let tracks = info.tracks.len().max(info.audio_tracks as usize);
        if index < tracks {
            Ok(info)
        } else {
            Err(Error::Decode(format!(
                "{}: no audio track {index}",
                path.display()
            )))
        }
    }
    /// Decodes the first audio track, downmixed to mono, into `sink`. Errors
    /// returned by the sink are passed through unchanged.
    fn decode(&self, path: &Path, sink: &mut dyn PcmSink) -> Result<MediaInfo>;
    /// Decodes the `index`-th audio track (0-based, in container order),
    /// downmixed to mono, into `sink` (plan M4 §12.4). Decoders that read only
    /// one track report `unsupported` for `index > 0`.
    fn decode_track(&self, path: &Path, index: usize, sink: &mut dyn PcmSink) -> Result<MediaInfo> {
        if index == 0 {
            self.decode(path, sink)
        } else {
            Err(Error::Unsupported(format!(
                "{}: decoder {} reads only the first audio track",
                path.display(),
                self.name()
            )))
        }
    }
}

/// Decoders tried in order (macOS M1: symphonia, then ffmpeg).
#[derive(Default)]
pub struct DecoderChain(pub Vec<Box<dyn MediaDecoder>>);

impl DecoderChain {
    pub fn new(decoders: Vec<Box<dyn MediaDecoder>>) -> Self {
        Self(decoders)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn names(&self) -> Vec<&str> {
        self.0
            .iter()
            .filter(|d| d.is_available())
            .map(|d| d.name())
            .collect()
    }

    /// The first successful probe; the last error otherwise.
    pub fn probe(&self, path: &Path) -> Result<MediaInfo> {
        let mut last = None;
        for d in &self.0 {
            if !d.is_available() {
                continue;
            }
            match d.probe(path) {
                Ok(info) => return Ok(info),
                Err(e) => last = Some(e),
            }
        }
        Err(last.unwrap_or_else(|| no_decoder(path)))
    }

    /// The first successful track probe; the last error otherwise.
    pub fn probe_track(&self, path: &Path, index: usize) -> Result<MediaInfo> {
        let mut last = None;
        for d in &self.0 {
            if !d.is_available() {
                continue;
            }
            match d.probe_track(path, index) {
                Ok(info) => return Ok(info),
                Err(e) => last = Some(e),
            }
        }
        Err(last.unwrap_or_else(|| no_decoder(path)))
    }

    /// Decodes with the first decoder that works. Falls back to the next one
    /// only while nothing has reached `sink`; after the first `format` or
    /// `samples` call, and for any error returned by the sink, the error is final.
    pub fn decode(&self, path: &Path, sink: &mut dyn PcmSink) -> Result<MediaInfo> {
        self.decode_with_name(path, sink).map(|(info, _)| info)
    }

    /// Like [`decode`](Self::decode), also returning the name of the decoder
    /// that produced the audio.
    pub fn decode_with_name(
        &self,
        path: &Path,
        sink: &mut dyn PcmSink,
    ) -> Result<(MediaInfo, &str)> {
        self.decode_with(path, sink, |d, sink| d.decode(path, sink))
    }

    /// [`decode`](Self::decode) for the `index`-th audio track, with the same
    /// fallback rules.
    pub fn decode_track(
        &self,
        path: &Path,
        index: usize,
        sink: &mut dyn PcmSink,
    ) -> Result<MediaInfo> {
        self.decode_track_with_name(path, index, sink)
            .map(|(info, _)| info)
    }

    /// Like [`decode_track`](Self::decode_track), also returning the name of
    /// the decoder that produced the audio.
    pub fn decode_track_with_name(
        &self,
        path: &Path,
        index: usize,
        sink: &mut dyn PcmSink,
    ) -> Result<(MediaInfo, &str)> {
        self.decode_with(path, sink, |d, sink| d.decode_track(path, index, sink))
    }

    fn decode_with(
        &self,
        path: &Path,
        sink: &mut dyn PcmSink,
        run: impl Fn(&dyn MediaDecoder, &mut dyn PcmSink) -> Result<MediaInfo>,
    ) -> Result<(MediaInfo, &str)> {
        let mut last = None;
        for d in &self.0 {
            if !d.is_available() {
                continue;
            }
            let mut tracked = TrackingSink {
                inner: &mut *sink,
                emitted: false,
                sink_failed: false,
            };
            match run(d.as_ref(), &mut tracked) {
                Ok(info) => return Ok((info, d.name())),
                Err(e) if tracked.emitted || tracked.sink_failed => return Err(e),
                Err(e) => last = Some(e),
            }
        }
        Err(last.unwrap_or_else(|| no_decoder(path)))
    }
}

fn no_decoder(path: &Path) -> Error {
    Error::Unsupported(format!("no media decoder available for {}", path.display()))
}

struct TrackingSink<'a> {
    inner: &'a mut dyn PcmSink,
    emitted: bool,
    sink_failed: bool,
}

impl PcmSink for TrackingSink<'_> {
    fn format(&mut self, sample_rate: u32) -> Result<()> {
        self.emitted = true;
        self.inner
            .format(sample_rate)
            .inspect_err(|_| self.sink_failed = true)
    }

    fn reserve_hint(&mut self, frames: usize) {
        self.inner.reserve_hint(frames);
    }

    fn lost(&mut self, frames: u64) {
        self.inner.lost(frames);
    }

    fn samples(&mut self, mono: &[f32]) -> Result<()> {
        self.emitted = true;
        self.inner
            .samples(mono)
            .inspect_err(|_| self.sink_failed = true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fakes::{CollectSink, FakeDecoder};

    #[test]
    fn falls_back_only_before_emission() {
        let path = Path::new("/tmp/fake.wav");

        // Fails before emitting: the next decoder is used.
        let chain = DecoderChain::new(vec![
            Box::new(FakeDecoder::failing("broken", 0)),
            Box::new(FakeDecoder::new("good", 8000, vec![0.5; 100])),
        ]);
        let mut sink = CollectSink::default();
        let info = chain.decode(path, &mut sink).unwrap();
        assert_eq!(info.sample_rate, 8000);
        assert_eq!(sink.sample_rate, Some(8000));
        assert_eq!(sink.samples.len(), 100);

        // Emits one chunk then fails: the error is final, no second decode.
        let chain = DecoderChain::new(vec![
            Box::new(FakeDecoder::failing("partial", 1)),
            Box::new(FakeDecoder::new("good", 8000, vec![0.5; 100])),
        ]);
        let mut sink = CollectSink::default();
        let err = chain.decode(path, &mut sink).unwrap_err();
        assert_eq!(err.code(), "decode");
        assert_eq!(sink.format_calls, 1);
        assert_eq!(sink.samples.len(), FakeDecoder::CHUNK);
    }

    #[test]
    fn sink_errors_propagate_without_fallback() {
        struct Refuse;
        impl PcmSink for Refuse {
            fn format(&mut self, _: u32) -> Result<()> {
                Err(Error::Internal("stop".into()))
            }
            fn samples(&mut self, _: &[f32]) -> Result<()> {
                unreachable!()
            }
        }
        let chain = DecoderChain::new(vec![
            Box::new(FakeDecoder::new("a", 16000, vec![0.0; 10])),
            Box::new(FakeDecoder::new("b", 16000, vec![0.0; 10])),
        ]);
        assert_eq!(
            chain
                .decode(Path::new("x"), &mut Refuse)
                .unwrap_err()
                .code(),
            "internal"
        );
    }

    #[test]
    fn empty_chain_is_unsupported() {
        let chain = DecoderChain::default();
        let mut sink = CollectSink::default();
        assert_eq!(
            chain.decode(Path::new("x"), &mut sink).unwrap_err().code(),
            "unsupported"
        );
        assert_eq!(
            chain.probe(Path::new("x")).unwrap_err().code(),
            "unsupported"
        );
    }

    #[test]
    fn decoder_chain_forwards_reserve_hint_for_decode_and_decode_track() {
        struct HintingDecoder;
        impl MediaDecoder for HintingDecoder {
            fn name(&self) -> &str {
                "hinting"
            }
            fn probe(&self, _: &Path) -> Result<MediaInfo> {
                Ok(MediaInfo {
                    sample_rate: 48_000,
                    channels: 1,
                    duration_s: Some(2.0),
                    audio_tracks: 2,
                    ..Default::default()
                })
            }
            fn decode(&self, path: &Path, sink: &mut dyn PcmSink) -> Result<MediaInfo> {
                self.decode_track(path, 0, sink)
            }
            fn decode_track(
                &self,
                path: &Path,
                index: usize,
                sink: &mut dyn PcmSink,
            ) -> Result<MediaInfo> {
                sink.format(48_000)?;
                sink.reserve_hint(48_000 * (index + 1));
                sink.samples(&[0.25; 16])?;
                self.probe(path)
            }
        }
        #[derive(Default)]
        struct RecordingSink {
            hints: Vec<usize>,
            samples: usize,
        }
        impl PcmSink for RecordingSink {
            fn format(&mut self, _: u32) -> Result<()> {
                Ok(())
            }
            fn reserve_hint(&mut self, frames: usize) {
                self.hints.push(frames);
            }
            fn samples(&mut self, mono: &[f32]) -> Result<()> {
                self.samples += mono.len();
                Ok(())
            }
        }

        let chain = DecoderChain::new(vec![Box::new(HintingDecoder)]);
        let mut sink = RecordingSink::default();
        chain.decode(Path::new("a.wav"), &mut sink).unwrap();
        assert_eq!(sink.hints, vec![48_000]);
        assert_eq!(sink.samples, 16);

        let mut track_sink = RecordingSink::default();
        chain
            .decode_track(Path::new("a.wav"), 1, &mut track_sink)
            .unwrap();
        assert_eq!(track_sink.hints, vec![96_000]);
        assert_eq!(track_sink.samples, 16);
    }

    #[test]
    fn decode_timeline_handles_hns_timestamps_gaps_leading_offsets_and_malformed_jumps() {
        const HNS: u32 = 10_000_000;
        const RATE: u32 = 48_000;

        // Normal 48 kHz AAC frames expressed in truncated 100 ns MF ticks must
        // never trigger spurious 1-frame gaps.
        let mut normal = DecodeTimeline::new(Some(4.0), RATE);
        for packet in 0..10i64 {
            let hns = (packet * 1024 * i64::from(HNS)) / i64::from(RATE);
            let pts = frame_position_rounded(hns, HNS, RATE);
            let gap = normal.gap_before(pts).unwrap();
            assert_eq!(gap, 0, "packet {packet}");
            normal.advance(pts, gap, 1024);
        }

        // Leading offset (5 s) is NOT padded; internal 1 s hole IS padded;
        // overlaps are ignored; corrupt jump past track end is rejected.
        let mut gapped = DecodeTimeline::new(Some(4.0), RATE);
        let t0 = frame_position_rounded(50_000_000, HNS, RATE); // 5.0 s
        let g0 = gapped.gap_before(t0).unwrap();
        assert_eq!(g0, 0);
        gapped.advance(t0, g0, RATE as usize); // covers 5.0..6.0 s

        let overlap = frame_position_rounded(55_000_000, HNS, RATE); // 5.5 s
        let go = gapped.gap_before(overlap).unwrap();
        assert_eq!(go, 0);

        let after_hole = frame_position_rounded(70_000_000, HNS, RATE); // 7.0 s (1 s gap)
        let gh = gapped.gap_before(after_hole).unwrap();
        assert_eq!(gh, u64::from(RATE));
        gapped.advance(after_hole, gh, RATE as usize); // covers 7.0..8.0 s

        // Jump to 20.0 s (> 5.0 + 4.0 + 1.0 = 10.0 s) is rejected.
        let corrupt = frame_position_rounded(200_000_000, HNS, RATE);
        assert_eq!(gapped.gap_before(corrupt).unwrap_err().code(), "decode");

        // Cumulative sub-1 ms positive gaps (+20 frames/packet at 48 kHz where
        // min_gap_frames = 48) must accumulate until they cross 1 ms and get
        // padded cleanly rather than silently drifting.
        let mut drifting = DecodeTimeline::new(Some(10.0), RATE);
        let mut emitted = 0u64;
        let mut padded = 0u64;
        for packet in 0..4i128 {
            let pts = Some(packet * (1024 + 20));
            let gap = drifting.gap_before(pts).unwrap();
            padded += gap;
            emitted += gap + 1024;
            drifting.advance(pts, gap, 1024);
        }
        assert_eq!(padded, 60, "3x20-frame drift should pad once it exceeds 48");
        assert_eq!(emitted, 4 * 1024 + 60);

        // Short declared header (10 s -> 11 s silence budget) with 10.5 s of
        // real audio and a 1 s gap (whether early OR trailing) stays allowed
        // under the unified silence-budget policy, while a 12 s jump exceeds
        // the 11 s budget and is rejected.
        let mut short_early = DecodeTimeline::new(Some(10.0), RATE);
        short_early.advance(Some(0), 0, RATE as usize); // 0..1 s
        let early_gap = short_early.gap_before(Some(i128::from(RATE) * 2)).unwrap(); // 1..2 s gap
        assert_eq!(early_gap, u64::from(RATE));
        short_early.advance(
            Some(i128::from(RATE) * 2),
            early_gap,
            (RATE as usize * 19) / 2, // 9.5 s -> 10.5 s audio, 11.5 s total
        );
        assert_eq!(
            short_early
                .gap_before(Some(i128::from(RATE) * 23 / 2))
                .unwrap(),
            0
        );

        let mut short_trailing = DecodeTimeline::new(Some(10.0), RATE);
        short_trailing.advance(Some(0), 0, (RATE as usize * 19) / 2); // 0..9.5 s
        let trailing_gap = short_trailing
            .gap_before(Some(i128::from(RATE) * 21 / 2))
            .unwrap(); // 9.5..10.5 s gap
        assert_eq!(trailing_gap, u64::from(RATE));
        short_trailing.advance(
            Some(i128::from(RATE) * 21 / 2),
            trailing_gap,
            RATE as usize, // 10.5..11.5 s -> 10.5 s audio, 11.5 s total
        );

        let mut short_corrupt = DecodeTimeline::new(Some(10.0), RATE);
        short_corrupt.advance(Some(0), 0, RATE as usize);
        assert_eq!(
            short_corrupt
                .gap_before(Some(i128::from(RATE) * 13))
                .unwrap_err()
                .code(),
            "decode"
        );

        // A real 6-minute muted gap inside a 1-hour declared recording must be
        // allowed, while a jump exceeding the 3601 s silence budget is rejected.
        let mut long_call = DecodeTimeline::new(Some(3600.0), RATE);
        long_call.advance(Some(0), 0, RATE as usize);
        let six_min_gap_pts = Some(i128::from(RATE) * (1 + 360));
        let six_min_gap = long_call.gap_before(six_min_gap_pts).unwrap();
        assert_eq!(six_min_gap, u64::from(RATE) * 360);
        long_call.advance(six_min_gap_pts, six_min_gap, RATE as usize);
        let past_hour = Some(i128::from(RATE) * 3700);
        assert_eq!(
            long_call.gap_before(past_hour).unwrap_err().code(),
            "decode"
        );

        // Multi-day plausible header (7 days) still clamps its silence budget
        // to the 24-hour output ceiling.
        let mut seven_day = DecodeTimeline::new(Some(MAX_PLAUSIBLE_DURATION_S), RATE);
        seven_day.advance(Some(0), 0, RATE as usize);
        let twenty_five_hours = Some(i128::from(RATE) * (1 + 25 * 3600));
        assert_eq!(
            seven_day.gap_before(twenty_five_hours).unwrap_err().code(),
            "decode"
        );

        // Missing duration_s and huge finite duration_s (1e40, no i128 overflow)
        // must still enforce the finite silence budget on a huge timestamp jump,
        // while allowing long continuous recordings without gaps.
        for bad_duration in [None, Some(1e40)] {
            let mut bounded = DecodeTimeline::new(bad_duration, RATE);
            bounded.advance(Some(0), 0, 1024);
            let one_day = Some(i128::from(RATE) * 86_400);
            assert_eq!(bounded.gap_before(one_day).unwrap_err().code(), "decode");

            // Continuous long stream (> MAX_INJECTED_SILENCE_S) stays valid.
            let mut continuous = DecodeTimeline::new(bad_duration, RATE);
            let ten_min_packets = (600 * usize::try_from(RATE).unwrap()) / 1024;
            for i in 0..ten_min_packets {
                let pts = Some((i * 1024) as i128);
                let gap = continuous.gap_before(pts).unwrap();
                assert_eq!(gap, 0);
                continuous.advance(pts, gap, 1024);
            }
        }

        // Silence emission reports lost frames and chunks large fills.
        let mut sink = crate::fakes::CollectSink::default();
        sink.format(RATE).unwrap();
        let mut scratch = Vec::new();
        assert_eq!(emit_silence(&mut sink, 0, &mut scratch).unwrap(), 0);
        assert_eq!(sink.lost, 0);
        assert_eq!(
            emit_silence(&mut sink, u64::from(RATE), &mut scratch).unwrap(),
            u64::from(RATE)
        );
        assert_eq!(sink.lost, u64::from(RATE));
        assert_eq!(sink.samples.len(), RATE as usize);
        assert!(sink.samples.iter().all(|s| *s == 0.0));
        assert!(scratch.len() <= 8_192);
    }
}
