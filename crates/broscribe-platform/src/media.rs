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

/// Tracks decoded sample positions in output frames so native decoders share
/// one gap-filling policy:
/// - Leading offsets before the first audio sample are never padded.
/// - Internal gaps larger than 1 ms (absorbing container timestamp rounding
///   without missing real packets) are filled with silence + [`PcmSink::lost`].
/// - Overlaps are never padded.
/// - Jumps past the track's declared duration (+ 1 s) relative to the first
///   observed timestamp are rejected as corrupt timestamps.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DecodeTimeline {
    next: Option<i128>,
    end: Option<i128>,
    duration_frames: Option<i128>,
    min_gap_frames: i128,
}

impl DecodeTimeline {
    pub fn new(duration_s: Option<f64>, rate: u32) -> Self {
        let duration_frames = duration_s
            .filter(|d| d.is_finite() && *d >= 0.0)
            .map(|d| (d * f64::from(rate)).ceil() as i128 + i128::from(rate));
        Self {
            next: None,
            end: None,
            duration_frames,
            min_gap_frames: i128::from(rate / 1000),
        }
    }

    /// Frames of silence for a confirmed internal hole before `pts`; `0` before
    /// the first audio sample, for overlaps, for sub-millisecond container
    /// rounding jitter, or when `pts` is unknown.
    pub fn gap_before(&self, pts: Option<i128>) -> Result<u64> {
        let (Some(next), Some(pts)) = (self.next, pts) else {
            return Ok(0);
        };
        let delta = pts - next;
        if delta <= self.min_gap_frames {
            return Ok(0);
        }
        if self.end.is_some_and(|end| pts > end) {
            return Err(Error::Decode(format!(
                "decoded audio jumps {delta} frames, past the end of the track"
            )));
        }
        u64::try_from(delta).map_err(|_| Error::Decode("decoded audio jumps too far".into()))
    }

    /// Advances past `frames` decoded at `pts` (or right after the previous
    /// sample when `pts` is unknown). Anchors the plausible end bound to the
    /// first observed timestamp so tracks with a leading offset stay valid.
    pub fn advance(&mut self, pts: Option<i128>, frames: usize) {
        if self.next.is_none()
            && let (Some(pts), Some(duration)) = (pts, self.duration_frames)
        {
            self.end = pts.checked_add(duration);
        }
        let frames = frames as i128;
        self.next = match (pts, self.next) {
            (Some(pts), Some(next)) => Some(next.max(pts + frames)),
            (Some(pts), None) => Some(pts + frames),
            (None, next) => next.map(|next| next + frames),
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
        self.decode_with(path, sink, |d, sink| d.decode_track(path, index, sink))
    }

    fn decode_with(
        &self,
        path: &Path,
        sink: &mut dyn PcmSink,
        run: impl Fn(&dyn MediaDecoder, &mut dyn PcmSink) -> Result<MediaInfo>,
    ) -> Result<MediaInfo> {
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
                Ok(info) => return Ok(info),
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
            assert_eq!(normal.gap_before(pts).unwrap(), 0, "packet {packet}");
            normal.advance(pts, 1024);
        }

        // Leading offset (5 s) is NOT padded; internal 1 s hole IS padded;
        // overlaps are ignored; corrupt jump past track end is rejected.
        let mut gapped = DecodeTimeline::new(Some(4.0), RATE);
        let t0 = frame_position_rounded(50_000_000, HNS, RATE); // 5.0 s
        assert_eq!(gapped.gap_before(t0).unwrap(), 0);
        gapped.advance(t0, RATE as usize); // covers 5.0..6.0 s

        let overlap = frame_position_rounded(55_000_000, HNS, RATE); // 5.5 s
        assert_eq!(gapped.gap_before(overlap).unwrap(), 0);

        let after_hole = frame_position_rounded(70_000_000, HNS, RATE); // 7.0 s (1 s gap)
        assert_eq!(gapped.gap_before(after_hole).unwrap(), u64::from(RATE));
        gapped.advance(after_hole, RATE as usize); // covers 7.0..8.0 s

        // Jump to 20.0 s (> 5.0 + 4.0 + 1.0 = 10.0 s) is rejected.
        let corrupt = frame_position_rounded(200_000_000, HNS, RATE);
        assert_eq!(gapped.gap_before(corrupt).unwrap_err().code(), "decode");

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
