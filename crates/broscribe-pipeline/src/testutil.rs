//! Test helpers: synthetic WAV files and fake models (no real data).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use broscribe_core::config::{Config, Profile};
use broscribe_core::queue::{JobState, Queue};
use broscribe_core::{Library, Result};
use broscribe_models::fakes::{FakeModelProvider, ToneEmbedder, sine};
use broscribe_models::{DiarSegment, Diarizer, ExecutionContext, ModelProvider, ModelSet};
use broscribe_platform::fakes::{FakeProcessProbe, FakeProcessTreeControl, FakeTrustStore};
use broscribe_platform::symphonia_decoder::SymphoniaDecoder;
use broscribe_platform::{DecoderChain, MediaDecoder, MediaInfo, PcmSink};

use crate::Env;

/// A model execution context of explicit fakes: synthetic process-tree
/// control and a trust store without roots (HTTPS refused before
/// connecting; loopback, agent CLIs and local models unaffected).
pub fn execution() -> ExecutionContext {
    execution_trusting(Arc::default())
}

/// [`execution`] reading its roots from `trust` (shared so a test can count
/// reads or provide roots).
pub fn execution_trusting(trust: Arc<FakeTrustStore>) -> ExecutionContext {
    ExecutionContext::new(Arc::new(FakeProcessTreeControl::default()), trust)
}

/// Writes 16-bit PCM mono WAV.
pub fn write_wav(path: &Path, rate: u32, samples: &[f32]) {
    let data_len = u32::try_from(samples.len() * 2).unwrap();
    let mut b = Vec::with_capacity(44 + data_len as usize);
    b.extend_from_slice(b"RIFF");
    b.extend_from_slice(&(36 + data_len).to_le_bytes());
    b.extend_from_slice(b"WAVEfmt ");
    b.extend_from_slice(&16u32.to_le_bytes());
    b.extend_from_slice(&1u16.to_le_bytes()); // PCM
    b.extend_from_slice(&1u16.to_le_bytes()); // mono
    b.extend_from_slice(&rate.to_le_bytes());
    b.extend_from_slice(&(rate * 2).to_le_bytes());
    b.extend_from_slice(&2u16.to_le_bytes());
    b.extend_from_slice(&16u16.to_le_bytes());
    b.extend_from_slice(b"data");
    b.extend_from_slice(&data_len.to_le_bytes());
    for &x in samples {
        let v = (x.clamp(-1.0, 1.0) * f32::from(i16::MAX)) as i16;
        b.extend_from_slice(&v.to_le_bytes());
    }
    std::fs::write(path, b).unwrap();
}

/// Saves the file `from` over `to`, always at a later time however coarse the
/// file system's clock is.
pub fn replace_file(from: &Path, to: &Path) {
    std::fs::copy(from, to).unwrap();
    let file = std::fs::File::options().write(true).open(to).unwrap();
    let later = std::time::SystemTime::now() + std::time::Duration::from_secs(2);
    file.set_modified(later).unwrap();
}

/// Another program saves this file over the one being read.
pub struct ReplacedOnRead(pub PathBuf);

impl MediaDecoder for ReplacedOnRead {
    fn name(&self) -> &str {
        "replaced-on-read"
    }
    fn probe(&self, path: &Path) -> Result<MediaInfo> {
        SymphoniaDecoder::new().probe(path)
    }
    fn decode(&self, path: &Path, sink: &mut dyn PcmSink) -> Result<MediaInfo> {
        replace_file(&self.0, path);
        SymphoniaDecoder::new().decode(path, sink)
    }
}

/// Tone frequencies of the synthetic voices (multiples of 20 Hz, far apart).
pub const VOICES: [f32; 4] = [200.0, 440.0, 760.0, 1100.0];

/// Diarizes synthetic audio by tone: 0.25 s windows labelled with the index
/// of the nearest [`VOICES`] frequency, silence skipped, equal neighbours joined.
pub struct ToneDiarizer;

impl Diarizer for ToneDiarizer {
    fn diarize(&self, samples_16k: &[f32]) -> Result<Vec<DiarSegment>> {
        const WIN: usize = 4_000;
        let mut out: Vec<DiarSegment> = Vec::new();
        for (i, w) in samples_16k.chunks(WIN).enumerate() {
            let rms = (w.iter().map(|x| x * x).sum::<f32>() / w.len() as f32).sqrt();
            if w.len() < WIN / 2 || rms < 1e-3 {
                continue;
            }
            let f = ToneEmbedder::dominant_frequency(w);
            let label = VOICES
                .iter()
                .enumerate()
                .min_by(|a, b| {
                    (f64::from(*a.1) - f)
                        .abs()
                        .total_cmp(&(f64::from(*b.1) - f).abs())
                })
                .map(|(k, _)| u32::try_from(k).unwrap())
                .unwrap();
            let start = (i * WIN) as f64 / 16_000.0;
            let end = start + w.len() as f64 / 16_000.0;
            match out.last_mut() {
                Some(last) if last.speaker == label && (last.end_s - start).abs() < 1e-9 => {
                    last.end_s = end;
                }
                _ => out.push(DiarSegment {
                    start_s: start,
                    end_s: end,
                    speaker: label,
                }),
            }
        }
        Ok(out)
    }
}

/// Fake models with the [`ToneDiarizer`] and the profile's embedding model ID.
pub fn models() -> ModelSet {
    let mut set = FakeModelProvider::default()
        .load(&Profile::default())
        .unwrap();
    set.diarizer = Box::new(ToneDiarizer);
    set
}

/// A 16 kHz recording of `(voice index, seconds)` turns; voice `None` is silence.
pub fn conversation(turns: &[(Option<usize>, f64)]) -> Vec<f32> {
    let mut audio = Vec::new();
    for &(voice, secs) in turns {
        match voice {
            Some(v) => audio.extend(sine(VOICES[v], secs, 0.5)),
            None => audio.extend(std::iter::repeat_n(0.0, (secs * 16_000.0) as usize)),
        }
    }
    audio
}

/// A temporary library with default config, the symphonia decoder, a fake
/// model execution context and a folder for input files.
pub struct Fixture {
    pub _tmp: tempfile::TempDir,
    pub lib: Library,
    pub config: Config,
    pub chain: DecoderChain,
    pub probe: FakeProcessProbe,
    pub execution: ExecutionContext,
    pub input: PathBuf,
}

impl Fixture {
    pub fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path().join("lib")).unwrap();
        let input = tmp.path().join("in");
        std::fs::create_dir_all(&input).unwrap();
        Self {
            _tmp: tmp,
            lib,
            config: Config::default(),
            chain: DecoderChain::new(vec![Box::new(SymphoniaDecoder::new())]),
            probe: FakeProcessProbe::new(std::process::id()),
            execution: execution(),
            input,
        }
    }

    pub fn env(&self) -> Env<'_> {
        Env {
            lib: &self.lib,
            config: &self.config,
            decoders: &self.chain,
            probe: &self.probe,
            execution: &self.execution,
            progress: None,
        }
    }

    /// Writes a synthetic conversation as `in/<name>`.
    pub fn wav(&self, name: &str, turns: &[(Option<usize>, f64)]) -> PathBuf {
        let p = self.input.join(name);
        write_wav(&p, 16_000, &conversation(turns));
        p
    }
}

/// Saves `n` finished meetings that are nobody's import or recording.
pub fn add_other_meetings(lib: &Library, n: u32) {
    use broscribe_core::schema::{Centroid, Meeting, ProcessingStatus, Source, Speaker, now};
    lib.write(|tx| {
        for i in 0..n {
            let id = broscribe_core::MeetingId::parse(&format!("m-0f{i:04x}"))?;
            let mut meeting = Meeting::new(id, Source::Import, now());
            meeting.processing.status = ProcessingStatus::Done;
            let mut speaker = Speaker::new(broscribe_core::SpeakerId::new(1).unwrap(), "t0");
            speaker.centroid = Some(Centroid::new("fake", &[1.0, 0.0], 1));
            meeting.speakers.push(speaker);
            tx.create_meeting_dir(&meeting)?;
            tx.save_meeting(&meeting)?;
        }
        Ok(())
    })
    .unwrap();
}

/// Inspect the real files at a fault boundary, before pipeline cleanup
/// clears the queue. An additional writer needs a cleanup classifier.
pub fn assert_job_artifacts_listed(dir: &Path) {
    use broscribe_core::cleanup::JobArtifact;

    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        assert!(
            path.file_name()
                .and_then(|name| name.to_str())
                .and_then(JobArtifact::classify)
                .is_some(),
            "queue artifact missing from the cleanup inventory: {path:?}",
        );
    }
}

/// Short heartbeats for the queues this thread opens while it lives. A release
/// build has no such hook: its tests wait for real ones.
pub struct FastHeartbeats;

impl FastHeartbeats {
    pub fn start() -> Self {
        #[cfg(debug_assertions)]
        broscribe_core::queue::TEST_HEARTBEAT.set(Duration::from_millis(20));
        Self
    }
}

impl Drop for FastHeartbeats {
    fn drop(&mut self) {
        #[cfg(debug_assertions)]
        broscribe_core::queue::TEST_HEARTBEAT.set(Queue::DEFAULT_HEARTBEAT);
    }
}

/// Recognises each piece only once the queue stores the percent scripted for
/// it, so a test sees every percent the heartbeats store. Needs
/// [`FastHeartbeats`].
pub struct PacedAsr {
    root: PathBuf,
    script: std::sync::Mutex<std::collections::VecDeque<Option<f64>>>,
}

/// A [`PacedAsr`] for the running job of `lib`.
pub fn paced(lib: &Library, script: &[Option<f64>]) -> Box<PacedAsr> {
    Box::new(PacedAsr {
        root: lib.root().to_owned(),
        script: std::sync::Mutex::new(script.iter().copied().collect()),
    })
}

impl broscribe_models::Asr for PacedAsr {
    fn transcribe(&self, _: &[f32]) -> Result<broscribe_models::AsrOutput> {
        let expected = self.script.lock().unwrap().pop_front();
        let expected = expected.expect("more pieces than scripted");
        // Give a wrong early number the time to show.
        std::thread::sleep(Duration::from_millis(50));
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let jobs = Queue::open(&self.root)?.jobs()?;
            let running = jobs
                .iter()
                .find(|job| job.state == JobState::Running)
                .unwrap();
            if running.progress == expected {
                return Ok(broscribe_models::AsrOutput {
                    text: "synthetic".into(),
                    ..Default::default()
                });
            }
            assert!(
                running.progress < expected && Instant::now() < deadline,
                "stored {:?}, expected {expected:?}",
                running.progress
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn accepts_hotwords(&self) -> bool {
        false
    }
}
