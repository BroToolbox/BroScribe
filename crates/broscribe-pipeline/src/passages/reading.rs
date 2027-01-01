//! A second opinion about one track. Never run the publication, speaker
//! identification or retention stages of reprocessing for this operation.
use broscribe_core::passages::{PassageReading, PassageReport, ReadingTiming, reading_window};
use broscribe_core::schema::Meeting;
use broscribe_core::{Error, Library, Result, ops};
use broscribe_models::ModelProvider;
use broscribe_platform::DecoderChain;

use crate::audio::{self, CheckedFiles, TARGET_RATE};
use crate::{analyze, multitrack, ranges::Range};

pub struct ReadingRequest<'a> {
    pub track: &'a str,
    pub range: Range,
    pub model: &'a str,
    /// None keeps the meeting's language spans. "auto" clears hints for this read.
    pub language: Option<&'a str>,
    pub timing: bool,
}

/// The caller checks the report revision against the open library before and
/// after this call. Keep the file checks around inference too, so a change
/// during a slow model load cannot yield a comparison for a different file.
pub fn reread_passage(
    lib: &Library,
    decoders: &DecoderChain,
    models: &dyn ModelProvider,
    meeting: &Meeting,
    report: &PassageReport,
    request: ReadingRequest<'_>,
) -> Result<PassageReading> {
    let ReadingRequest {
        track,
        range: (from, to),
        model,
        language,
        timing,
    } = request;
    let (a, b) = reading_window(meeting, track, from, to).ok_or_else(|| {
        Error::InvalidInput(
            "Choose up to 25 seconds of available audio on an independent track.".into(),
        )
    })?;
    let unavailable = || Error::InvalidInput("The selected passage has no verified audio.".into());
    let sources = audio::meeting_tracks(meeting);
    if !report.audio_available || sources.len() != meeting.tracks.len().max(1) {
        return Err(unavailable());
    }
    let source = sources
        .iter()
        .find(|s| s.track == track)
        .ok_or_else(unavailable)?;
    if source.sha256.is_empty() {
        return Err(ops::recording_changed(&source.path));
    }
    let rate = f64::from(TARGET_RATE);
    let offset = multitrack::offset_frames(source.offset_s)? as f64 / rate;
    let part = audio::part_s(usize::MAX, a - offset, b - offset);
    let start = offset + part.start as f64 / rate;
    if part.is_empty() || start > from + 0.5 / rate {
        return Err(unavailable());
    }
    audio::read_track_with(
        lib,
        meeting,
        source,
        &mut CheckedFiles::default(),
        true,
        |path, _| {
            let samples = audio::decode_passage(decoders, path, source.track_index, part)?;
            let end = start + samples.len() as f64 / rate;
            if samples.is_empty() || end + 0.5 / rate < to {
                return Err(unavailable());
            }
            let started = std::time::Instant::now();
            let asr = models.load_asr(model)?;
            // Do not gate a possible omission on the detector that may have missed it.
            let pieces = match language {
                None => analyze::split_at_languages((start, end), &meeting.languages),
                Some(lang) => vec![((start, end), (lang != "auto").then_some(lang))],
            };
            let mut words = Vec::new();
            for ((left, right), hint) in pieces {
                let pcm = audio::slice_s(&samples, left - start, right - start);
                if pcm.iter().any(|&v| v != 0.) {
                    let out = asr.transcribe_with(pcm, hint)?;
                    if !out.text.trim().is_empty() {
                        words.push(out.text.trim().to_owned());
                    }
                }
            }
            let timing = timing.then(|| {
                let elapsed_s = started.elapsed().as_secs_f64();
                ReadingTiming {
                    elapsed_s,
                    rtf: elapsed_s / (samples.len() as f64 / rate),
                }
            });
            let original = meeting
                .segments
                .iter()
                .filter(|s| s.track == track && s.start < end && start < s.end)
                .map(|s| s.text.trim())
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("\n");
            Ok(PassageReading {
                revision: report.revision.clone(),
                track: track.to_owned(),
                start,
                end,
                model: model.to_owned(),
                original,
                text: words.join(" "),
                timing,
            })
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{Fixture, models};
    use crate::{ImportOptions, import_file};
    use broscribe_core::schema::{Handling, RecordingSource, Track, TrackPause, TrackRole};
    use broscribe_models::fakes::FakeModelProvider;

    #[test]
    fn only_selected_system_audio_reaches_asr_at_its_meeting_time() {
        let fx = Fixture::new();
        let local = fx.wav("local.wav", &[(Some(0), 10.)]);
        let remote = fx.wav("remote.wav", &[(None, 4.), (Some(1), 2.)]);
        let id = import_file(
            &fx.env(),
            &mut models(),
            &local,
            &ImportOptions {
                handling: Some(Handling::Reference),
                ..Default::default()
            },
        )
        .unwrap()
        .meeting_id;
        let mut m = fx.lib.load_meeting(&id).unwrap();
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
        for s in &mut m.segments {
            s.track = "local".into();
        }
        m.recording.as_mut().unwrap().sources = [(local, 0.), (remote, 2.)]
            .into_iter()
            .map(|(path, offset_s)| RecordingSource {
                sha256: audio::file_sha256(&path).unwrap().0,
                path,
                offset_s,
                track_index: 0,
            })
            .collect();
        let read = |m: &Meeting, track, range| {
            let report = PassageReport::new(fx.lib.root(), m, true).unwrap();
            reread_passage(
                &fx.lib,
                &fx.chain,
                &FakeModelProvider::default(),
                m,
                &report,
                ReadingRequest {
                    track,
                    range,
                    model: "fake",
                    language: None,
                    timing: true,
                },
            )
        };
        assert!(read(&m, "local", (2., 3.)).is_err());
        assert!(read(&m, "remote", (0., 1.)).is_err());
        let silence = read(&m, "remote", (2., 3.)).unwrap();
        assert_eq!((silence.start, silence.end), (2., 5.));
        assert!(silence.text.is_empty() && silence.original.is_empty());
        let reply = read(&m, "remote", (6., 7.)).unwrap();
        assert_eq!((reply.start, reply.end), (4., 8.));
        assert_eq!(reply.text, "hello world");
        let timing = reply.timing.unwrap();
        assert_eq!(timing.rtf, timing.elapsed_s / 4.);
        m.recording.as_mut().unwrap().sources[1].offset_s = -2.;
        m.track_pauses.push(TrackPause {
            track: TrackRole::System,
            from_s: 0.,
            to_s: Some(2.),
        });
        assert!(read(&m, "remote", (1., 3.)).is_err());
        let reply = read(&m, "remote", (2., 3.)).unwrap();
        assert_eq!((reply.start, reply.end), (2., 4.));
        assert_eq!(reply.text, "hello world");
    }
}
