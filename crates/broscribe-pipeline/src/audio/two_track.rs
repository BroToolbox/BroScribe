//! Checked clips of two tracks. Each decoder pushes the same size blocks of
//! meeting time, except its last. The caller mixes in track order to both EOFs.

use std::ops::Range;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::time::Duration;

use broscribe_core::{Error, Result};
use broscribe_platform::{DecoderChain, MediaDecoder, PcmSink};

use super::{CancelSink, Resample16k, clip_cancelled, clip_end, first_decode};

const BLOCK: usize = 16_384;

enum Message<'a> {
    Samples(Vec<f32>),
    Retry(&'a dyn MediaDecoder),
}

/// Do not forward reserve hints: the resampler only holds a chunk. A positive
/// offset contributes silence even if the decoder emits no samples.
struct Blocks<'a, 'd> {
    tx: &'a SyncSender<Result<Message<'d>>>,
    resample: Resample16k,
    max_input: usize,
    skip: usize,
    block: Vec<f32>,
}

impl Blocks<'_, '_> {
    fn send(&mut self) -> Result<()> {
        let block = std::mem::replace(&mut self.block, Vec::with_capacity(BLOCK));
        self.tx
            .send(Ok(Message::Samples(block)))
            .map_err(|_| clip_cancelled())
    }

    fn drain(&mut self) -> Result<()> {
        let skip = self.skip.min(self.resample.output().len());
        self.skip -= skip;
        let mut i = skip;
        while i < self.resample.output().len() {
            let end = (i + BLOCK - self.block.len()).min(self.resample.output().len());
            self.block
                .extend_from_slice(&self.resample.output()[i..end]);
            i = end;
            if self.block.len() == BLOCK {
                self.send()?;
            }
        }
        self.resample.discard_output();
        Ok(())
    }
}

impl PcmSink for Blocks<'_, '_> {
    fn format(&mut self, rate: u32) -> Result<()> {
        self.resample.format(rate)?;
        // Bound each conversion even for large packets at low rates.
        self.max_input = BLOCK.min(rate as usize);
        self.drain()
    }

    fn samples(&mut self, mono: &[f32]) -> Result<()> {
        for chunk in mono.chunks(self.max_input) {
            self.resample.samples(chunk)?;
            self.drain()?;
        }
        Ok(())
    }
}

fn stream<'d>(
    chain: &'d DecoderChain,
    (path, index, offset): (&Path, usize, i64),
    forced: Option<&'d dyn MediaDecoder>,
    abort: &AtomicBool,
    tx: &SyncSender<Result<Message<'d>>>,
) -> Result<()> {
    let (skip, start) = crate::multitrack::placement(offset, usize::MAX);
    let mut sink = CancelSink {
        stop: &|| abort.load(Ordering::Relaxed),
        inner: Blocks {
            tx,
            resample: Resample16k::new(),
            max_input: BLOCK,
            skip,
            block: vec![0.0; start % BLOCK],
        },
    };
    for _ in 0..start / BLOCK {
        tx.send(Ok(Message::Samples(vec![0.0; BLOCK])))
            .map_err(|_| clip_cancelled())?;
    }
    if let Some(ffmpeg) = forced {
        ffmpeg.decode_track(path, index, &mut sink)?;
    } else {
        let (_, retry, _) = first_decode(chain, path, Some(index), &mut sink, |s| {
            s.inner.resample.emitted_s()
        })?;
        if let Some(ffmpeg) = retry {
            return tx
                .send(Ok(Message::Retry(ffmpeg)))
                .map_err(|_| clip_cancelled());
        }
    }
    sink.inner.resample.flush();
    sink.inner.drain()?;
    if !sink.inner.block.is_empty() {
        sink.inner.send()?;
    }
    Ok(())
}

pub(super) fn clip(
    chain: &DecoderChain,
    tracks: [(&Path, usize, i64); 2],
    clip: Range<usize>,
    clamp: bool,
    stop: &dyn Fn() -> bool,
) -> Result<Option<Vec<f32>>> {
    let mut forced = [None, None];
    loop {
        // Only a previously unforced track can request a restart. Discard
        // the entire provisional mix, including its peak, on either retry.
        let mut retry = [None, None];
        let abort = AtomicBool::new(false);
        let samples = std::thread::scope(|scope| {
            let start = |track, decoder| {
                let (tx, rx) = mpsc::sync_channel(2);
                let abort = &abort;
                std::thread::Builder::new()
                    .spawn_scoped(scope, move || {
                        if let Err(e) = stream(chain, track, decoder, abort, &tx) {
                            let _ = tx.send(Err(e));
                        }
                    })
                    .map_err(|e| Error::io("starting clip decoder", e))?;
                Ok::<_, Error>(rx)
            };
            // Drop both receivers before scope joins the workers, including
            // on cancellation/error with a full queue. Also stop a decoder
            // trimming a long negative offset before it has sent anything.
            let result = (|| {
                let rx = [start(tracks[0], forced[0])?, start(tracks[1], forced[1])?];
                mix(rx, &clip, clamp, stop, &mut retry)
            })();
            abort.store(true, Ordering::Relaxed);
            result
        })?;
        if retry.iter().all(Option::is_none) {
            return Ok(samples);
        }
        for (chosen, retry) in forced.iter_mut().zip(retry) {
            *chosen = retry.or(*chosen);
        }
    }
}

fn mix<'d>(
    rx: [Receiver<Result<Message<'d>>>; 2],
    clip: &Range<usize>,
    clamp: bool,
    stop: &dyn Fn() -> bool,
    retry: &mut [Option<&'d dyn MediaDecoder>; 2],
) -> Result<Option<Vec<f32>>> {
    let mut kept = Vec::new();
    let mut peak = 1.0f32;
    let mut total = 0;
    let mut next = |i: usize| loop {
        if stop() {
            return Err(clip_cancelled());
        }
        match rx[i].recv_timeout(Duration::from_millis(20)) {
            Ok(Ok(Message::Samples(block))) => return Ok(block),
            Ok(Ok(Message::Retry(decoder))) => {
                retry[i] = Some(decoder);
                return Ok(Vec::new());
            }
            Ok(Err(e)) => return Err(e),
            Err(RecvTimeoutError::Disconnected) => return Ok(Vec::new()),
            Err(RecvTimeoutError::Timeout) => continue,
        }
    };
    loop {
        let mut mix = next(0)?;
        let other = next(1)?;
        mix.resize(mix.len().max(other.len()), 0.0);
        if mix.is_empty() {
            break;
        }
        for (a, b) in mix.iter_mut().zip(other) {
            *a += b;
        }
        peak = mix.iter().fold(peak, |a, b| a.max(b.abs()));
        let end = total + mix.len();
        let from = total.max(clip.start);
        let to = end.min(clip.end);
        if from < to {
            kept.extend_from_slice(&mix[from - total..to - total]);
        }
        total = end;
    }

    if retry.iter().any(Option::is_some) || clip_end(clip, total, clamp).is_none() {
        return Ok(None);
    }
    if peak > 1.0 {
        for sample in &mut kept {
            *sample /= peak;
        }
    }
    Ok(Some(kept))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::{file_sha256, playback_clip_checked, playback_mix};
    use crate::testutil::{Fixture, write_wav};
    use broscribe_core::{
        MeetingId, ops,
        schema::{self, Handling, Meeting, Recording, RecordingSource, RecordingState, Source},
    };
    use broscribe_platform::{MediaInfo, ffmpeg_decoder::FfmpegDecoder};
    use std::cell::Cell;

    fn meeting(fx: &Fixture) -> Meeting {
        let mut m = Meeting::new(
            MeetingId::parse("m-000001").unwrap(),
            Source::Import,
            schema::now(),
        );
        let sources = [(16_000, 55_137), (44_100, 139_001)].map(|(rate, len)| {
            let path = fx.input.join(format!("{rate}.wav"));
            let mut samples: Vec<_> = (0..len).map(|i| (i % 71) as f32 / 200.0 - 0.1).collect();
            // The common peak is well after the first two blocks.
            samples[rate as usize * 3..].fill(-0.9);
            write_wav(&path, rate, &samples);
            RecordingSource {
                sha256: file_sha256(&path).unwrap().0,
                path,
                track_index: 0,
                offset_s: 0.0,
            }
        });
        m.recording = Some(Recording {
            state: RecordingState::Available,
            handling: Handling::Reference,
            path: sources[0].path.clone(),
            original_path: None,
            sha256: sources[0].sha256.clone(),
            bytes: 0,
            source_sha256: None,
            sources: Vec::from(sources),
            retention_override: None,
            delete_after: None,
        });
        m
    }

    #[test]
    fn clips_match_the_whole_mix_across_block_boundaries_offsets_and_both_tails() {
        let fx = Fixture::new();
        let mut m = meeting(&fx);
        for offsets in [
            [0.0, 0.0],
            [-1.25, 2.750_04],
            [1.01, -0.01],
            [1.3, 1.3],
            [-9.0, -9.0],
        ] {
            for (s, offset) in m
                .recording
                .as_mut()
                .unwrap()
                .sources
                .iter_mut()
                .zip(offsets)
            {
                s.offset_s = offset;
            }
            let mix = playback_mix(&fx.lib, &fx.chain, &m).unwrap();
            let end = mix.len();
            let clipped = |part, clamp| {
                playback_clip_checked(&fx.lib, &fx.chain, &m, part, true, clamp, &|| false).unwrap()
            };
            for part in [
                0..end,
                BLOCK - 7..BLOCK + 9,
                end.saturating_sub(21)..end,
                end..end,
                end..end + 1,
            ] {
                assert_eq!(
                    clipped(part.clone(), false).as_deref(),
                    mix.get(part.clone()),
                    "{offsets:?} {part:?}"
                );
            }
            let tail = end.saturating_sub(17)..usize::MAX;
            assert_eq!(clipped(tail.clone(), false), None);
            assert_eq!(
                clipped(tail.clone(), true).as_deref(),
                (end > 0).then_some(&mix[tail.start..])
            );
            assert_eq!(clipped(end..end + 1, true), None);
            assert_eq!(clipped(0..0, true), None);
        }
    }

    struct Decoder(
        &'static str,
        fn(&Path, usize, &mut dyn PcmSink) -> Result<MediaInfo>,
    );

    impl MediaDecoder for Decoder {
        fn name(&self) -> &str {
            self.0
        }
        fn independent_track_reads(&self) -> bool {
            true
        }
        fn probe(&self, _: &Path) -> Result<MediaInfo> {
            unreachable!()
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
            (self.1)(path, index, sink)
        }
    }

    #[test]
    fn duration_retry_discards_provisional_samples_and_peak() {
        let chain = DecoderChain::new(vec![
            Box::new(Decoder("unsupported", |_, _, _| {
                Err(Error::Unsupported("try next".into()))
            })),
            Box::new(Decoder("short", |_, i, sink| {
                sink.format(16_000)?;
                sink.reserve_hint(usize::MAX);
                sink.samples(&vec![if i == 0 { 0.25 } else { 5.0 }; 2 * BLOCK])?;
                Ok(MediaInfo {
                    duration_s: (i == 1).then_some(10.0),
                    ..Default::default()
                })
            })),
            Box::new(Decoder(FfmpegDecoder::NAME, |_, i, sink| {
                assert_eq!(i, 1);
                sink.format(16_000)?;
                sink.samples(&vec![0.5; 2 * BLOCK + 3])?;
                Ok(MediaInfo {
                    duration_s: Some(10.0),
                    ..Default::default()
                })
            })),
        ]);
        let path = Path::new("synthetic");
        let tracks = [(path, 0, 0), (path, 1, 0)];
        assert_eq!(
            clip(&chain, tracks, 2 * BLOCK - 2..usize::MAX, true, &|| false)
                .unwrap()
                .unwrap(),
            [0.75, 0.75, 0.5, 0.5, 0.5]
        );
        // Both readers can request the duration retry in the same pass.
        assert_eq!(
            clip(&chain, [tracks[1]; 2], 2 * BLOCK..usize::MAX, true, &|| {
                false
            })
            .unwrap()
            .unwrap(),
            [1.0; 3]
        );
    }

    #[test]
    fn cancellation_and_late_errors_release_the_other_producer() {
        let chain = DecoderChain::new(vec![
            Box::new(Decoder("late failure", |_, i, sink| {
                sink.format(16_000)?;
                for _ in 0..if i == 0 { 20 } else { 5 } {
                    sink.samples(&[0.5; BLOCK])?;
                }
                Err(Error::Decode(format!("track {i} failed")))
            })),
            Box::new(Decoder("must not retry", |_, _, _| unreachable!())),
        ]);
        let path = Path::new("synthetic");
        let tracks = [(path, 0, 0), (path, 1, 0)];
        let calls = Cell::new(0);
        let err = clip(&chain, tracks, 0..1, true, &|| {
            calls.set(calls.get() + 1);
            calls.get() == 6
        })
        .unwrap_err();
        assert_eq!(err.code(), "cancelled");
        let err = clip(&chain, tracks, 0..1, true, &|| false).unwrap_err();
        assert!(matches!(err, Error::Decode(msg) if msg == "track 1 failed"));
    }

    #[test]
    fn a_decoder_that_does_not_opt_in_keeps_the_serial_path() {
        struct Serial(std::thread::ThreadId);

        impl MediaDecoder for Serial {
            fn name(&self) -> &str {
                "serial"
            }
            fn probe(&self, _: &Path) -> Result<MediaInfo> {
                unreachable!()
            }
            fn decode(&self, _: &Path, sink: &mut dyn PcmSink) -> Result<MediaInfo> {
                assert_eq!(std::thread::current().id(), self.0);
                sink.format(16_000)?;
                sink.samples(&[0.5, 1.0])?;
                Ok(MediaInfo::default())
            }
        }

        let fx = Fixture::new();
        let chain = DecoderChain::new(vec![Box::new(Serial(std::thread::current().id()))]);
        let result =
            playback_clip_checked(&fx.lib, &chain, &meeting(&fx), 0..1, true, true, &|| false);
        assert_eq!(result.unwrap().unwrap(), [0.5]);
    }

    #[test]
    fn checks_both_references_and_the_owned_version_after_reading() {
        let fx = Fixture::new();
        let chain = DecoderChain::new(vec![Box::new(Decoder("replace", |path, i, sink| {
            sink.format(16_000)?;
            sink.samples(&[0.5])?;
            if i == 1 {
                std::fs::write(path, b"changed").unwrap();
            }
            Ok(MediaInfo::default())
        }))]);
        let check = |m: &Meeting| {
            let err = playback_clip_checked(&fx.lib, &chain, m, 0..1, true, false, &|| false)
                .unwrap_err();
            assert!(ops::is_recording_changed(&err));
        };
        for changed in [0, 1] {
            let mut m = meeting(&fx);
            m.recording.as_mut().unwrap().sources[changed].track_index = 1;
            check(&m);
        }

        let mut m = meeting(&fx);
        let rec = m.recording.as_mut().unwrap();
        rec.handling = Handling::Copy;
        let original = std::mem::replace(&mut rec.path, "audio.m4a".into());
        rec.sources.clear();
        m.tracks = [schema::TrackRole::Mic, schema::TrackRole::System]
            .into_iter()
            .enumerate()
            .map(|(i, role)| schema::Track {
                id: format!("t{i}"),
                role,
            })
            .collect();
        let dir = fx
            .lib
            .write(|tx| {
                let dir = tx.create_meeting_dir(&m)?;
                tx.save_meeting(&m)?;
                Ok(dir)
            })
            .unwrap();
        let path = dir.join("audio.m4a");
        std::fs::copy(original, &path).unwrap();
        check(&m);
        assert_eq!(std::fs::read(path).unwrap(), b"changed");
    }
}
