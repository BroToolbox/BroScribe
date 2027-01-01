//! On-demand, read-only speech evidence for a saved meeting.

use std::collections::BTreeMap;

use broscribe_core::schema::{Meeting, TrackRole};
use broscribe_core::{Error, Library, Result, ops};
use broscribe_models::Vad;
use broscribe_platform::{DecoderChain, PcmSink};

use crate::audio::{self, CheckedFiles, Resample16k, TARGET_RATE};
use crate::{multitrack, ranges};

mod reading;
pub use reading::{ReadingRequest, reread_passage};
mod report;
pub use report::review_passages;

fn possible_echo(meeting: &Meeting, role: TrackRole) -> bool {
    role == TrackRole::Mic && meeting.tracks.iter().any(|t| t.role == TrackRole::System)
}

/// Unpadded speech in meeting seconds, keyed by track ID. An absent key
/// means the track was not evaluated. An empty list means no speech detected.
/// The raw microphone in a pair may contain remote speech removed by echo
/// handling and voice checks in the original analysis. Never label that echo
/// as missing text by running a detector alone on that microphone.
pub fn check_audio(
    lib: &Library,
    decoders: &DecoderChain,
    meeting: &Meeting,
    vad: &mut dyn Vad,
) -> Result<BTreeMap<String, Vec<[f64; 2]>>> {
    let mut tracks = BTreeMap::new();
    if !ops::recording_available(lib, meeting) {
        return Ok(tracks);
    }
    let sources = audio::meeting_tracks(meeting);
    if sources.len() != meeting.tracks.len().max(1) {
        return Err(Error::InvalidInput(
            "recording track mapping changed".into(),
        ));
    }
    let mut checked = CheckedFiles::default();
    for source in sources {
        if possible_echo(
            meeting,
            crate::reprocess::track_role(meeting, &source.track),
        ) {
            continue;
        }
        if source.sha256.is_empty() || tracks.contains_key(&source.track) {
            return Err(ops::recording_changed(&source.path));
        }
        let offset = multitrack::offset_frames(source.offset_s)?;
        let speech =
            audio::read_track_with(lib, meeting, &source, &mut checked, true, |path, _| {
                let index = source.track_index;
                let mut sink = SpeechSink::new(vad, offset);
                let (_, retry, _) =
                    audio::first_decode(decoders, path, Some(index), &mut sink, |s| {
                        s.resample.emitted_s()
                    })?;
                if let Some(ffmpeg) = retry {
                    // A duration retry must also discard every provisional detection.
                    sink = SpeechSink::new(sink.vad, offset);
                    ffmpeg.decode_track(path, index, &mut sink)?;
                }
                sink.finish()
            })?;
        if let Some(speech) = speech {
            tracks.insert(source.track, speech);
        }
    }
    Ok(tracks)
}

// Bound PCM memory independently of recording length. Revisit four seconds
// across each seam so a short reply need not survive two detector cutoffs.
const STEP: usize = 60 * TARGET_RATE as usize;
const WINDOW: usize = STEP + 4 * TARGET_RATE as usize;

struct SpeechSink<'a> {
    vad: &'a mut dyn Vad,
    resample: Resample16k,
    max_input: usize,
    skip: usize,
    start: usize,
    window: Vec<f32>,
    speech: Vec<ranges::Range>,
    lost: bool,
}

impl<'a> SpeechSink<'a> {
    fn new(vad: &'a mut dyn Vad, offset: i64) -> Self {
        let (skip, start) = multitrack::placement(offset, usize::MAX);
        Self {
            vad,
            resample: Resample16k::new(),
            max_input: TARGET_RATE as usize,
            skip,
            start,
            window: Vec::new(),
            speech: Vec::new(),
            lost: false,
        }
    }

    fn detect(&mut self, len: usize) -> Result<()> {
        for span in self.vad.voice_segments(&self.window[..len])? {
            let part = audio::part_s(len, span.start_s, span.end_s);
            let time = |i: usize| (self.start + i) as f64 / f64::from(TARGET_RATE);
            self.speech.push((time(part.start), time(part.end)));
        }
        Ok(())
    }

    fn drain(&mut self) -> Result<()> {
        let out = self.resample.output();
        let skipped = self.skip.min(out.len());
        self.skip -= skipped;
        self.window.extend_from_slice(&out[skipped..]);
        self.resample.discard_output();
        while self.window.len() > WINDOW {
            self.detect(WINDOW)?;
            self.window.drain(..STEP);
            self.start += STEP;
        }
        Ok(())
    }

    fn finish(mut self) -> Result<Option<Vec<[f64; 2]>>> {
        self.resample.flush();
        self.drain()?;
        if self.lost || self.window.is_empty() {
            return Ok(None);
        }
        self.detect(self.window.len())?;
        Ok(Some(
            ranges::union(self.speech)
                .into_iter()
                .map(Into::into)
                .collect(),
        ))
    }
}

impl PcmSink for SpeechSink<'_> {
    fn format(&mut self, rate: u32) -> Result<()> {
        self.resample.format(rate)?;
        self.max_input = rate as usize;
        self.drain()
    }

    fn lost(&mut self, frames: u64) {
        self.lost |= frames != 0;
    }

    fn samples(&mut self, mono: &[f32]) -> Result<()> {
        for chunk in mono.chunks(self.max_input) {
            self.resample.samples(chunk)?;
            self.drain()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{Fixture, ReplacedOnRead, models};
    use crate::{ImportOptions, import_file};
    use broscribe_core::schema::{Handling, RecordingSource, Track};
    use broscribe_models::SpeechSegment;
    use broscribe_models::fakes::EnergyVad;

    #[test]
    fn stored_track_keeps_only_unpadded_speech_and_rejects_replaced_audio() {
        struct VoiceOnly;
        impl Vad for VoiceOnly {
            fn segments(&mut self, _: &[f32]) -> Result<Vec<SpeechSegment>> {
                panic!("unexpected recognition context")
            }

            fn voice_segments(&mut self, _: &[f32]) -> Result<Vec<SpeechSegment>> {
                Ok(vec![SpeechSegment {
                    start_s: 0.5,
                    end_s: 1.75,
                }])
            }
        }

        let fx = Fixture::new();
        let wav = fx.wav("one.wav", &[(Some(0), 2.0)]);
        let id = import_file(
            &fx.env(),
            &mut models(),
            &wav,
            &ImportOptions {
                handling: Some(Handling::Copy),
                ..Default::default()
            },
        )
        .unwrap()
        .meeting_id;
        let m = fx.lib.load_meeting(&id).unwrap();
        let evidence = check_audio(&fx.lib, &fx.chain, &m, &mut VoiceOnly).unwrap();
        assert_eq!(evidence[&m.tracks[0].id], [[0.5, 1.75]]);
        assert_eq!(fx.lib.load_meeting(&id).unwrap(), m);
        let other = fx.wav("other.wav", &[(Some(1), 2.0)]);
        let swapped = DecoderChain::new(vec![Box::new(ReplacedOnRead(other))]);
        let error = check_audio(&fx.lib, &swapped, &m, &mut VoiceOnly).unwrap_err();
        assert!(ops::is_recording_changed(&error));
    }

    #[test]
    fn reference_offsets_trim_before_detection_and_paired_mic_is_not_evidence() {
        let fx = Fixture::new();
        let file = fx.wav("remote.wav", &[(Some(0), 4.0)]);
        let id = import_file(
            &fx.env(),
            &mut models(),
            &file,
            &ImportOptions {
                handling: Some(Handling::Reference),
                ..Default::default()
            },
        )
        .unwrap()
        .meeting_id;
        let mut m = fx.lib.load_meeting(&id).unwrap();
        m.duration_s = 6.0;
        m.tracks = vec![
            Track {
                id: "local".into(),
                role: TrackRole::Mic,
            },
            Track {
                id: "remote".into(),
                role: TrackRole::System,
            },
        ];
        let recording = m.recording.as_mut().unwrap();
        let source = RecordingSource {
            path: file.clone(),
            track_index: 0,
            offset_s: 2.0,
            sha256: audio::file_sha256(&file).unwrap().0,
        };
        recording.sources = vec![source.clone(), source];
        let detect = |m: &Meeting| check_audio(&fx.lib, &fx.chain, m, &mut EnergyVad::default());
        let evidence = detect(&m).unwrap();
        assert_eq!(evidence.len(), 1);
        assert_eq!(evidence["remote"], [[2., 6.]]);
        m.recording.as_mut().unwrap().sources[1].offset_s = -2.;
        assert_eq!(detect(&m).unwrap()["remote"], [[0., 2.]]);
        fx.wav("remote.wav", &[(Some(1), 4.0)]);
        assert!(ops::is_recording_changed(&detect(&m).unwrap_err()));
        std::fs::remove_file(file).unwrap();
        assert!(detect(&m).unwrap().is_empty());
    }

    #[test]
    fn short_reply_crossing_the_window_seam_is_counted_once() {
        let mut vad = EnergyVad::default();
        let mut sink = SpeechSink::new(&mut vad, 0);
        sink.format(TARGET_RATE).unwrap();
        let mut input = vec![0.0; WINDOW + TARGET_RATE as usize];
        input[WINDOW - 1024..WINDOW + 1024].fill(0.5);
        sink.samples(&input).unwrap();
        assert!(sink.window.len() <= WINDOW);
        assert_eq!(sink.finish().unwrap().unwrap(), [[63.936, 64.064]]);
    }
}
