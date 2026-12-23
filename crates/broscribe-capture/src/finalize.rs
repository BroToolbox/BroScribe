//! Final audio (plan M4 §12.5): the journal's common timeline encoded as one
//! file with two tracks (`mic`, `system`), verified by decoding each track
//! back. The journal is deleted by the caller only after the meeting that
//! references the file is committed ([`crate::journal::remove`]).

use std::path::{Path, PathBuf};

use broscribe_platform::{
    AudioEncoder, DecoderChain, EncodeSettings, EncodedTrack, EncoderTrack, PcmSink, PcmSource,
};

use crate::journal::{SessionManifest, SessionState, Track, load_manifest};
use crate::timeline::{Timeline, TimelineOptions, TrackStream};
use crate::{Error, Result};

/// What was encoded for one track.
#[derive(Clone, Debug, PartialEq)]
pub struct TrackLevel {
    pub track: Track,
    pub frames: u64,
    pub rms: f64,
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

#[derive(Clone, Debug, PartialEq)]
pub struct FinalizeReport {
    pub manifest: SessionManifest,
    pub timeline: Timeline,
    pub encoded: EncodeReport,
    pub verified: Vec<TrackVerification>,
}

/// Measures what flows through a source.
struct Measured<S> {
    inner: S,
    frames: u64,
    sum_sq: f64,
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
        self.frames += n as u64;
        self.sum_sq += sum_squares(&out[..n]);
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
        frames: 0,
        sum_sq: 0.0,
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
        || mic.frames != frames
        || system.frames != frames
        || written.iter().any(|t| t.frames != frames)
    {
        let _ = std::fs::remove_file(out);
        return Err(Error::Internal(format!(
            "{} did not encode the whole recording: read {} mic and {} system frames, \
             wrote {:?}, expected 2 tracks of {frames}",
            encoder.name(),
            mic.frames,
            system.frames,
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
                frames: mic.frames,
                rms: rms(mic.sum_sq, mic.frames),
            },
            TrackLevel {
                track: Track::System,
                frames: system.frames,
                rms: rms(system.sum_sq, system.frames),
            },
        ],
    })
}

#[derive(Default)]
struct MeasureSink {
    rate: Option<u32>,
    frames: u64,
    sum_sq: f64,
}

impl PcmSink for MeasureSink {
    fn format(&mut self, sample_rate: u32) -> Result<()> {
        self.rate = Some(sample_rate);
        Ok(())
    }

    fn samples(&mut self, mono: &[f32]) -> Result<()> {
        self.frames += mono.len() as u64;
        self.sum_sq += sum_squares(mono);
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
    let mut sink = MeasureSink::default();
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
    if !decoded_length_ok(sink.frames, expected.frames, rate) {
        return fail(format!(
            "decoded {} frames, encoded {}",
            sink.frames, expected.frames
        ));
    }
    let decoded_rms = rms(sink.sum_sq, sink.frames);
    let level_ok = if expected.rms > 1e-3 {
        (0.5..=2.0).contains(&(decoded_rms / expected.rms))
    } else {
        decoded_rms < 1e-2
    };
    if !level_ok {
        return fail(format!(
            "decoded level {decoded_rms:.5}, encoded {:.5}",
            expected.rms
        ));
    }
    Ok(TrackVerification {
        track: expected.track,
        sample_rate: rate,
        frames: sink.frames,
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

/// Plans the timeline of the stopped journal in `dir`, encodes it to `out`
/// and verifies the result; a file that fails verification is removed.
/// The journal is left in place.
pub fn finalize(
    dir: &Path,
    out: &Path,
    encoder: &dyn AudioEncoder,
    decoders: &DecoderChain,
    options: &TimelineOptions,
) -> Result<FinalizeReport> {
    let manifest = load_manifest(dir)?;
    if manifest.state != SessionState::Stopped {
        return Err(Error::InvalidInput(format!(
            "recording session {} has not stopped (recover it first)",
            manifest.session_id
        )));
    }
    if options.cutoff.is_some() {
        return Err(Error::InvalidInput(
            "final audio covers the whole journal; a cutoff is for process-now jobs".into(),
        ));
    }
    let timeline = Timeline::plan(dir, &manifest, options)?;
    if timeline.frames == 0 {
        return Err(Error::InvalidInput(format!(
            "recording session {} captured no audio",
            manifest.session_id
        )));
    }
    let encoded = encode(&timeline, out, encoder)?;
    let verified = match verify(decoders, &encoded) {
        Ok(v) => v,
        Err(e) => {
            let _ = std::fs::remove_file(out);
            return Err(e);
        }
    };
    Ok(FinalizeReport {
        manifest,
        timeline,
        encoded,
        verified,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::journal::{JournalWriter, SessionMeta};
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

    #[test]
    fn encodes_two_tracks_and_verifies_each() {
        let root = tempfile::tempdir().unwrap();
        let dir = stopped_journal(root.path());
        let out = root.path().join("audio.json");
        let encoder = FakeEncoder::default();
        let decoders = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
        let report =
            finalize(&dir, &out, &encoder, &decoders, &TimelineOptions::default()).unwrap();
        assert_eq!(report.encoded.frames, 2500);
        assert_eq!(report.verified.len(), 2);
        assert_eq!(report.verified[0].track, Track::Mic);
        assert!((report.verified[0].rms - 0.5).abs() < 1e-6);
        assert_eq!(
            report.verified[1].frames, 2500,
            "system padded to the mic length"
        );
        assert_eq!(
            encoder.calls.lock().unwrap()[0],
            vec!["mic".to_string(), "system".to_string()]
        );
        // The journal stays until the caller removes it.
        assert!(dir.exists());
        crate::journal::remove(&dir).unwrap();
    }

    #[test]
    fn swapped_tracks_fail_verification() {
        let root = tempfile::tempdir().unwrap();
        let dir = stopped_journal(root.path());
        let out = root.path().join("audio.json");
        let manifest = load_manifest(&dir).unwrap();
        let timeline = Timeline::plan(&dir, &manifest, &TimelineOptions::default()).unwrap();
        let mut report = encode(&timeline, &out, &FakeEncoder::default()).unwrap();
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

    /// Stops after `read` frames of each track, and reports `lost` fewer
    /// frames than it read.
    struct ShortEncoder {
        read: usize,
        lost: u64,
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
                track.frames -= self.lost;
            }
            Ok(written)
        }
    }

    #[test]
    fn an_encoder_that_stops_early_is_refused_and_the_journal_stays() {
        let root = tempfile::tempdir().unwrap();
        let dir = stopped_journal(root.path());
        let out = root.path().join("audio.json");
        let decoders = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
        let options = TimelineOptions::default();
        // Consistent about the prefix it read, then reading all but writing less.
        for (read, lost) in [(2000, 0), (2500, 1)] {
            let encoder = ShortEncoder { read, lost };
            finalize(&dir, &out, &encoder, &decoders, &options).unwrap_err();
            assert!(!out.exists(), "the short file is removed");
        }
        // The same journal still finalizes whole.
        let report = finalize(&dir, &out, &FakeEncoder::default(), &decoders, &options).unwrap();
        assert_eq!(report.verified[0].frames, 2500);
    }

    /// Decodes two tracks of `frames` steady samples, without storing them.
    struct Counted {
        rate: u32,
        frames: u64,
    }

    impl broscribe_platform::MediaDecoder for Counted {
        fn name(&self) -> &str {
            "counted"
        }

        fn probe(&self, _: &Path) -> Result<broscribe_platform::MediaInfo> {
            Ok(broscribe_platform::MediaInfo {
                sample_rate: self.rate,
                audio_tracks: 2,
                ..Default::default()
            })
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
            _: usize,
            sink: &mut dyn PcmSink,
        ) -> Result<broscribe_platform::MediaInfo> {
            sink.format(self.rate)?;
            let chunk = [0.25f32; 4096];
            let mut left = self.frames;
            while left > 0 {
                let n = left.min(chunk.len() as u64);
                sink.samples(&chunk[..n as usize])?;
                left -= n;
            }
            self.probe(path)
        }
    }

    #[test]
    fn a_long_recording_allows_codec_padding_but_not_lost_seconds() {
        // Two hours; the low rate only keeps the test fast.
        let rate = 2_000;
        let frames = 2 * 3600 * u64::from(rate);
        let report = EncodeReport {
            path: PathBuf::from("synthetic.m4a"),
            sample_rate: rate,
            frames,
            tracks: Track::ALL
                .map(|track| TrackLevel {
                    track,
                    frames,
                    rms: 0.25,
                })
                .into(),
        };
        let check = |frames| {
            verify(
                &DecoderChain::new(vec![Box::new(Counted { rate, frames })]),
                &report,
            )
        };
        // Trimmed exactly, trimmed by a packet too many, and with AAC priming
        // plus last-packet padding kept.
        check(frames).unwrap();
        check(frames - 1037).unwrap();
        check(frames + 2112 + 1023).unwrap();
        // Five seconds missing, or five seconds of something else.
        let seconds = 5 * u64::from(rate);
        assert_eq!(check(frames - seconds).unwrap_err().code(), "decode");
        assert_eq!(check(frames + seconds).unwrap_err().code(), "decode");
    }

    #[test]
    fn refuses_a_running_session() {
        let root = tempfile::tempdir().unwrap();
        let w = JournalWriter::create(root.path(), "r", SessionMeta::default(), 1.0, 1).unwrap();
        let decoders = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
        let err = finalize(
            w.dir(),
            &root.path().join("a.json"),
            &FakeEncoder::default(),
            &decoders,
            &TimelineOptions::default(),
        )
        .unwrap_err();
        assert_eq!(err.code(), "invalid_input");
    }
}
