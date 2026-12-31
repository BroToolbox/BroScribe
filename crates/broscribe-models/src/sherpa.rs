//! sherpa-onnx implementations of the adapter traits (design §6.3, plan §13.11),
//! built from installed model folders. Every model is loaded once, when the
//! adapter is created; runtime settings come from the registry's `params`.

use std::path::{Path, PathBuf};

use broscribe_core::config::Profile;
use broscribe_core::{Error, Result};
use sherpa_onnx as so;

use crate::adapters::{
    Asr, AsrOutput, AsrToken, DiarSegment, Diarizer, ModelProvider, ModelSet, OfflineSpeech,
    SpeakerEmbedder, SpeechSegment, Vad, l2_normalize,
};
use crate::registry::{ModelEntry, Registry, Role};
use crate::store::{Health, ModelStore};
use crate::whisper::{self, WhisperAsr};

/// Every adapter takes 16 kHz mono input.
pub const SAMPLE_RATE: i32 = 16_000;
/// Speech regions longer than this are split at their quietest frame.
pub const MAX_SEGMENT_S: f64 = 30.0;
/// 32 ms at 16 kHz.
const FRAME: usize = 512;
/// Registry `runtime` of sherpa-onnx models.
pub const RUNTIME: &str = "onnx";
const PROVIDER: &str = "cpu";

/// Default intra-op thread count per ONNX/GGML runtime. Because ASR and
/// diarization run concurrently in two-track and single-track analysis, using
/// half the available logical cores (clamped to `2..=8`) avoids thread-pool
/// oversubscription on small machines while scaling on high-core CPUs.
fn default_threads() -> i64 {
    let cores = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(8);
    (cores / 2).clamp(2, 8) as i64
}

/// Loads registry models from `<data_dir>/models/` through sherpa-onnx, or
/// the offline ASR engine named by the registry.
#[derive(Clone, Debug)]
pub struct SherpaProvider {
    registry: Registry,
    store: ModelStore,
}

impl SherpaProvider {
    pub fn new(registry: Registry, data_dir: &Path) -> Self {
        Self {
            registry,
            store: ModelStore::new(data_dir),
        }
    }

    /// The built-in registry plus `<data_dir>/models.toml`.
    pub fn from_data_dir(data_dir: &Path) -> Result<Self> {
        Ok(Self::new(Registry::load(data_dir)?, data_dir))
    }

    pub fn registry(&self) -> &Registry {
        &self.registry
    }

    /// The entry and its content folder; `Error::ModelMissing` unless it is
    /// installed and matches the registry.
    fn installed(&self, id: &str, role: Role) -> Result<(&ModelEntry, PathBuf)> {
        self.installed_on(id, role, RUNTIME)
    }

    /// As [`Self::installed`], for a model on `runtime`.
    fn installed_on(&self, id: &str, role: Role, runtime: &str) -> Result<(&ModelEntry, PathBuf)> {
        let entry = self.registry.require(id)?;
        if !entry.has_role(role) {
            return Err(Error::InvalidInput(format!(
                "model {id} does not have the {role:?} role"
            )));
        }
        if entry.runtime != runtime {
            return Err(Error::Unsupported(format!(
                "model {id} runs on `{}`, not `{runtime}`",
                entry.runtime
            )));
        }
        match self.store.doctor(entry, false)? {
            Health::Installed => {}
            Health::Missing => {
                return Err(Error::ModelMissing(format!(
                    "{id} is not installed; run `broscribe models pull {id}`"
                )));
            }
            Health::Corrupt { reason } => {
                return Err(Error::ModelMissing(format!(
                    "{id} needs reinstalling ({reason}); run `broscribe models pull {id}`"
                )));
            }
        }
        Ok((entry, self.store.content_dir(entry)?))
    }

    /// Silero VAD (ONNX) or built-in WebRTC VAD (`sonora-agc2`).
    pub fn load_vad(&self, id: &str) -> Result<Box<dyn Vad + Send>> {
        let entry = self.registry.require_as(id, Role::Vad)?;
        if entry.is_built_in() {
            return Ok(Box::new(crate::webrtc_vad::WebRtcVad::from_entry(entry)?));
        }
        let (entry, root) = self.installed(id, Role::Vad)?;
        let offline_pad = silero_offline_pad(entry)?;
        let config = so::VadModelConfig {
            silero_vad: so::SileroVadModelConfig {
                model: Some(model_path(entry, &root, MODEL)?),
                threshold: f32_param(entry, "threshold", 0.5)?,
                min_silence_duration: f32_param(entry, "min_silence_duration", 0.5)?,
                min_speech_duration: f32_param(entry, "min_speech_duration", 0.25)?,
                window_size: FRAME as i32,
                max_speech_duration: f32_param(entry, "max_speech_duration", 28.0)?,
            },
            ten_vad: so::TenVadModelConfig::default(),
            sample_rate: SAMPLE_RATE,
            num_threads: threads(entry, 1)?,
            provider: Some(PROVIDER.into()),
            debug: false,
        };
        let buffer_s = f32_param(entry, "buffer_s", 60.0)?;
        let vad =
            so::VoiceActivityDetector::create(&config, buffer_s).ok_or_else(|| load_failed(id))?;
        Ok(Box::new(SherpaVad { vad, offline_pad }))
    }

    /// Offline ONNX recognizer (transducer or Moonshine).
    pub fn load_asr(&self, id: &str) -> Result<SherpaAsr> {
        let (entry, root) = self.installed(id, Role::Asr)?;
        match sherpa_asr_arch(entry)? {
            SherpaAsrArch::Transducer => transducer(id, entry, &root),
            SherpaAsrArch::Moonshine => moonshine(id, entry, &root),
        }
    }

    /// The live-preview recognizer: a model with the `live` role (see
    /// [`Registry::live_model`]), loaded like [`Self::load_asr`].
    pub fn load_live(&self, id: &str) -> Result<SherpaAsr> {
        let (entry, root) = self.installed(id, Role::Live)?;
        match sherpa_asr_arch(entry)? {
            SherpaAsrArch::Transducer => transducer(id, entry, &root),
            SherpaAsrArch::Moonshine => Err(Error::Unsupported(format!(
                "model {id} does not support live streaming"
            ))),
        }
    }

    /// pyannote segmentation + the given speaker-embedding model + fast
    /// clustering with an estimated speaker count.
    pub fn load_diarizer(&self, id: &str, embedding_id: &str) -> Result<SherpaDiarizer> {
        let (entry, root) = self.installed(id, Role::Diarization)?;
        let (emb_entry, emb_root) = self.installed(embedding_id, Role::SpeakerEmbedding)?;
        let num_threads = threads(entry, default_threads())?;
        let config = so::OfflineSpeakerDiarizationConfig {
            segmentation: so::OfflineSpeakerSegmentationModelConfig {
                pyannote: so::OfflineSpeakerSegmentationPyannoteModelConfig {
                    model: Some(model_path(entry, &root, SEGMENTATION)?),
                    window_shift_ratio: diarization_window_shift_ratio(entry)?,
                },
                num_threads,
                debug: false,
                provider: Some(PROVIDER.into()),
            },
            embedding: so::SpeakerEmbeddingExtractorConfig {
                model: Some(model_path(emb_entry, &emb_root, MODEL)?),
                num_threads,
                debug: false,
                provider: Some(PROVIDER.into()),
            },
            clustering: so::FastClusteringConfig {
                num_clusters: -1,
                threshold: diarization_clustering_threshold(entry, emb_entry)?,
                compute_confidence: false,
            },
            min_duration_on: f32_param(entry, "min_duration_on", 0.3)?,
            min_duration_off: f32_param(entry, "min_duration_off", 0.5)?,
        };
        let sd = so::OfflineSpeakerDiarization::create(&config).ok_or_else(|| load_failed(id))?;
        if sd.sample_rate() != SAMPLE_RATE {
            return Err(Error::Unsupported(format!(
                "model {id} expects {} Hz input, not {SAMPLE_RATE} Hz",
                sd.sample_rate()
            )));
        }
        Ok(SherpaDiarizer { sd })
    }

    pub fn load_speaker_embedder(&self, id: &str) -> Result<SherpaEmbedder> {
        let (entry, root) = self.installed(id, Role::SpeakerEmbedding)?;
        let max_input_samples = entry
            .param_f64("max_input_s")?
            .map(|seconds| {
                let samples = seconds * f64::from(SAMPLE_RATE);
                if !seconds.is_finite()
                    || seconds <= 0.0
                    || samples < 1.0
                    || samples >= usize::MAX as f64
                {
                    return Err(Error::InvalidInput(format!(
                        "model {id}: max_input_s must be a finite positive sample capacity"
                    )));
                }
                Ok(samples as usize)
            })
            .transpose()?;
        let config = so::SpeakerEmbeddingExtractorConfig {
            model: Some(model_path(entry, &root, MODEL)?),
            num_threads: threads(entry, default_threads())?,
            debug: false,
            provider: Some(PROVIDER.into()),
        };
        let extractor =
            so::SpeakerEmbeddingExtractor::create(&config).ok_or_else(|| load_failed(id))?;
        let dim = usize::try_from(extractor.dim())
            .ok()
            .filter(|d| *d > 0)
            .ok_or_else(|| Error::Inference(format!("model {id} reports no embedding size")))?;
        Ok(SherpaEmbedder {
            model_id: id.to_owned(),
            extractor,
            dim,
            max_input_samples,
        })
    }

    /// A whisper.cpp model (registry runtime `whisper`): the ggml file named
    /// by parameter `model` (else the single download), `beam_size` (1 =
    /// greedy) and `num_threads`.
    pub fn load_whisper(&self, id: &str) -> Result<WhisperAsr> {
        let (entry, root) = self.installed_on(id, Role::Asr, whisper::RUNTIME)?;
        let path = model_path(entry, &root, MODEL)?;
        let beam_size = i32_param(entry, "beam_size", whisper::DEFAULT_BEAM_SIZE)?.clamp(1, 16);
        WhisperAsr::load(
            id,
            Path::new(&path),
            threads(entry, default_threads())?,
            beam_size,
        )
    }

    /// The profile's ASR model on whichever runtime the registry names.
    pub fn load_any_asr(&self, id: &str) -> Result<Box<dyn Asr + Send>> {
        match self.registry.require(id)?.runtime.as_str() {
            whisper::RUNTIME => Ok(Box::new(self.load_whisper(id)?)),
            crate::transcribe::RUNTIME => {
                let (entry, root) = self.installed_on(id, Role::Asr, crate::transcribe::RUNTIME)?;
                let path = model_path(entry, &root, MODEL)?;
                Ok(Box::new(crate::transcribe::TranscribeAsr::load(
                    entry,
                    Path::new(&path),
                    threads(entry, default_threads())?,
                )?))
            }
            _ => Ok(Box::new(self.load_asr(id)?)),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SherpaAsrArch {
    Transducer,
    Moonshine,
}

fn sherpa_asr_arch(entry: &ModelEntry) -> Result<SherpaAsrArch> {
    match entry.param_str("architecture")? {
        None | Some("transducer") => Ok(SherpaAsrArch::Transducer),
        Some("moonshine") => Ok(SherpaAsrArch::Moonshine),
        Some(other) => Err(Error::InvalidInput(format!(
            "model {}: unsupported sherpa ASR architecture `{other}`",
            entry.id
        ))),
    }
}

fn transducer_batch_size(entry: &ModelEntry) -> Result<usize> {
    // User registry entries replace the whole model. Older overrides have
    // no batch_size and must not silently re-enable INT8 batch-dependent output.
    let batch_size = i32_param(entry, "batch_size", 1)?;
    if !(1..=8).contains(&batch_size) {
        return Err(Error::InvalidInput(format!(
            "model {}: parameter `batch_size` must be in 1..=8",
            entry.id
        )));
    }
    Ok(batch_size as usize)
}

/// An offline transducer recognizer (greedy search, no hotwords) from an
/// installed model folder.
fn transducer(id: &str, entry: &ModelEntry, root: &Path) -> Result<SherpaAsr> {
    let batch_size = transducer_batch_size(entry)?;
    let mut config = so::OfflineRecognizerConfig::default();
    config.model_config.transducer = so::OfflineTransducerModelConfig {
        encoder: Some(model_path(entry, root, ENCODER)?),
        decoder: Some(model_path(entry, root, DECODER)?),
        joiner: Some(model_path(entry, root, JOINER)?),
    };
    config.model_config.tokens = Some(model_path(entry, root, TOKENS)?);
    config.model_config.model_type = Some(
        entry
            .param_str("model_type")?
            .unwrap_or("nemo_transducer")
            .to_owned(),
    );
    config.model_config.num_threads = threads(entry, default_threads())?;
    config.model_config.provider = Some(PROVIDER.into());
    config.decoding_method = Some("greedy_search".into());
    config.hotwords_file = None;
    config.hotwords_score = 0.0;
    let recognizer = so::OfflineRecognizer::create(&config).ok_or_else(|| load_failed(id))?;
    Ok(SherpaAsr {
        recognizer,
        allow_untimed: false,
        batch_size,
    })
}

/// Offline Moonshine recognizer (greedy search, region-level text without word
/// timestamps). Do not set `model_type` so sherpa dispatches via `moonshine`.
fn moonshine(id: &str, entry: &ModelEntry, root: &Path) -> Result<SherpaAsr> {
    let mut config = so::OfflineRecognizerConfig::default();
    config.model_config.moonshine = so::OfflineMoonshineModelConfig {
        preprocessor: Some(model_path(entry, root, PREPROCESSOR)?),
        encoder: Some(model_path(entry, root, MOONSHINE_ENCODER)?),
        uncached_decoder: Some(model_path(entry, root, UNCACHED_DECODER)?),
        cached_decoder: Some(model_path(entry, root, CACHED_DECODER)?),
        merged_decoder: None,
    };
    config.model_config.tokens = Some(model_path(entry, root, TOKENS)?);
    config.model_config.num_threads = threads(entry, default_threads())?;
    config.model_config.provider = Some(PROVIDER.into());
    config.decoding_method = Some("greedy_search".into());
    let recognizer = so::OfflineRecognizer::create(&config).ok_or_else(|| load_failed(id))?;
    Ok(SherpaAsr {
        recognizer,
        allow_untimed: true,
        batch_size: 1,
    })
}

impl ModelProvider for SherpaProvider {
    fn load(&self, profile: &Profile) -> Result<ModelSet> {
        Ok(ModelSet {
            vad: self.load_vad(&profile.vad)?,
            asr: self.load_any_asr(&profile.asr)?,
            diarizer: Box::new(
                self.load_diarizer(&profile.diarization, &profile.speaker_embedding)?,
            ),
            embedder: Box::new(self.load_speaker_embedder(&profile.speaker_embedding)?),
        })
    }

    fn load_speakers(&self, profile: &Profile) -> Result<crate::adapters::SpeakerModels> {
        Ok(crate::adapters::SpeakerModels {
            diarizer: Box::new(
                self.load_diarizer(&profile.diarization, &profile.speaker_embedding)?,
            ),
            embedder: self.load_embedder(&profile.speaker_embedding)?,
        })
    }

    fn load_ephemeral(&self, profile: &Profile) -> Result<crate::EphemeralModels> {
        Ok(crate::EphemeralModels {
            vad: self.load_vad(&profile.vad)?,
            asr: self.load_any_asr(&profile.asr)?,
            diarizer: Box::new(
                self.load_diarizer(&profile.diarization, &profile.speaker_embedding)?,
            ),
        })
    }

    fn load_vad(&self, model_id: &str) -> Result<Box<dyn Vad + Send>> {
        SherpaProvider::load_vad(self, model_id)
    }

    fn load_asr(&self, model_id: &str) -> Result<Box<dyn Asr + Send>> {
        self.load_any_asr(model_id)
    }

    fn load_embedder(&self, model_id: &str) -> Result<Box<dyn SpeakerEmbedder + Send>> {
        Ok(Box::new(self.load_speaker_embedder(model_id)?))
    }
}

fn load_failed(id: &str) -> Error {
    Error::Inference(format!("sherpa-onnx could not load model {id}"))
}

/// Clustering threshold for `diar_entry` + `emb_entry`, preferring an explicit
/// `clustering_threshold` parameter on the speaker embedder (`(0, 2]`) before
/// falling back to the diarizer's `threshold`.
pub(crate) fn diarization_clustering_threshold(
    diar_entry: &ModelEntry,
    emb_entry: &ModelEntry,
) -> Result<f32> {
    if let Some(threshold) = emb_entry.param_f64("clustering_threshold")? {
        if !threshold.is_finite() || (threshold as f32) <= 0.0 || threshold > 2.0 {
            return Err(Error::InvalidInput(format!(
                "model {}: parameter `clustering_threshold` must be in (0, 2]",
                emb_entry.id
            )));
        }
        return Ok(threshold as f32);
    }
    f32_param(diar_entry, "threshold", 1.0)
}

fn diarization_window_shift_ratio(entry: &ModelEntry) -> Result<f32> {
    let Some(ratio) = entry.param_f64("window_shift_ratio")? else {
        return Ok(0.1);
    };
    if !ratio.is_finite() || ratio <= 0.0 || ratio > 1.0 || (ratio as f32) <= 0.0 {
        return Err(Error::InvalidInput(format!(
            "model {}: parameter `window_shift_ratio` must be in (0, 1]",
            entry.id
        )));
    }
    Ok(ratio as f32)
}

fn f32_param(entry: &ModelEntry, key: &str, default: f32) -> Result<f32> {
    Ok(entry.param_f64(key)?.map_or(default, |v| v as f32))
}

fn i32_param(entry: &ModelEntry, key: &str, default: i64) -> Result<i32> {
    let v = entry.param_i64(key)?.unwrap_or(default);
    i32::try_from(v).map_err(|_| {
        Error::InvalidInput(format!(
            "model {}: parameter `{key}` is out of range",
            entry.id
        ))
    })
}

fn threads(entry: &ModelEntry, default: i64) -> Result<i32> {
    Ok(i32_param(entry, "num_threads", default)?.clamp(1, 64))
}

type ModelPath = (&'static str, &'static [&'static str]);
const MODEL: ModelPath = ("model", &[]);
const SEGMENTATION: ModelPath = ("segmentation", &["model.onnx", "model.int8.onnx"]);
const ENCODER: ModelPath = ("encoder", &["encoder.int8.onnx", "encoder.onnx"]);
const DECODER: ModelPath = ("decoder", &["decoder.int8.onnx", "decoder.onnx"]);
const JOINER: ModelPath = ("joiner", &["joiner.int8.onnx", "joiner.onnx"]);
const PREPROCESSOR: ModelPath = ("preprocessor", &["preprocess.onnx"]);
const MOONSHINE_ENCODER: ModelPath = ("encoder", &["encode.int8.onnx", "encode.onnx"]);
const UNCACHED_DECODER: ModelPath = (
    "uncached_decoder",
    &["uncached_decode.int8.onnx", "uncached_decode.onnx"],
);
const CACHED_DECODER: ModelPath = (
    "cached_decoder",
    &["cached_decode.int8.onnx", "cached_decode.onnx"],
);
const TOKENS: ModelPath = ("tokens", &["tokens.txt"]);

pub(crate) fn check_archive_files(
    entry: &ModelEntry,
    contains: impl Fn(&str) -> bool,
) -> Result<()> {
    for role in &entry.roles {
        let required: &[ModelPath] = match (entry.runtime.as_str(), role) {
            ("onnx", Role::Asr) => match sherpa_asr_arch(entry)? {
                SherpaAsrArch::Transducer => &[ENCODER, DECODER, JOINER, TOKENS],
                SherpaAsrArch::Moonshine => &[
                    PREPROCESSOR,
                    MOONSHINE_ENCODER,
                    UNCACHED_DECODER,
                    CACHED_DECODER,
                    TOKENS,
                ],
            },
            ("onnx", Role::Live) => &[ENCODER, DECODER, JOINER, TOKENS],
            ("onnx", Role::Diarization) => &[SEGMENTATION],
            ("onnx", Role::Vad | Role::SpeakerEmbedding)
            | (whisper::RUNTIME | crate::transcribe::RUNTIME, Role::Asr) => &[MODEL],
            _ => continue,
        };
        for &path in required {
            if !model_names(entry, path)?.into_iter().any(&contains) {
                return Err(Error::ModelMissing(format!(
                    "model {}: archive inventory is missing {}",
                    entry.id, path.0
                )));
            }
        }
    }
    Ok(())
}

fn model_names(entry: &ModelEntry, (key, defaults): ModelPath) -> Result<Vec<&str>> {
    Ok(match entry.param_str(key)? {
        Some(name) => vec![name],
        None if !defaults.is_empty() => defaults.to_vec(),
        None => entry
            .files
            .iter()
            .filter(|f| !f.archive)
            .map(|f| f.file_name())
            .collect(),
    })
}

/// The file named by the parameter or defaults, relative to `root`.
fn model_path(entry: &ModelEntry, root: &Path, spec: ModelPath) -> Result<String> {
    let names = model_names(entry, spec)?;
    let path = names
        .iter()
        .map(|n| root.join(n))
        .find(|p| p.is_file())
        .ok_or_else(|| {
            Error::ModelMissing(format!(
                "model {}: no {} in {}",
                entry.id,
                names.join(" or "),
                root.display()
            ))
        })?;
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| Error::InvalidInput(format!("{} is not valid UTF-8", path.display())))
}

fn silero_offline_pad(entry: &ModelEntry) -> Result<usize> {
    // sherpa exits the process when Silero v5 gets a different window at 16 kHz.
    if i32_param(entry, "window_size", FRAME as i64)? != FRAME as i32 {
        return Err(Error::InvalidInput(format!(
            "model {}: the Silero v5 adapter requires `window_size` = {FRAME} at 16 kHz",
            entry.id
        )));
    }
    let ms = i32_param(entry, "offline_pad_ms", 0)?;
    if ms < 0 {
        return Err(Error::InvalidInput(format!(
            "model {}: parameter `offline_pad_ms` must be non-negative",
            entry.id
        )));
    }
    Ok((ms as usize).saturating_mul(SAMPLE_RATE as usize / 1000))
}

/// Silero VAD; the detector is reset around every call.
pub struct SherpaVad {
    vad: so::VoiceActivityDetector,
    offline_pad: usize,
}

impl SherpaVad {
    /// Moves every queued segment into `spans` as sample ranges.
    fn drain(&self, spans: &mut Vec<(usize, usize)>, total: usize) {
        while let Some(seg) = self.vad.front() {
            let start = usize::try_from(seg.start()).unwrap_or(0).min(total);
            let n = usize::try_from(seg.n()).unwrap_or(0);
            drop(seg);
            self.vad.pop();
            let end = (start + n).min(total);
            if end > start {
                spans.push((start, end));
            }
        }
    }

    fn detect(&mut self, samples_16k: &[f32], pad: usize) -> OfflineSpeech {
        if samples_16k.is_empty() {
            return OfflineSpeech::default();
        }
        self.vad.clear();
        self.vad.reset();
        let total = samples_16k.len();
        let mut spans = Vec::new();
        // sherpa ORs the speech decisions in one call and dates the onset
        // from the end of that call. A multi-window feed can cut off words.
        for chunk in samples_16k.chunks(FRAME) {
            self.vad.accept_waveform(chunk);
            self.drain(&mut spans, total);
        }
        self.vad.flush();
        self.drain(&mut spans, total);
        self.vad.reset();
        let padded = (pad > 0).then(|| pad_and_merge(spans.iter().copied(), pad, total));
        let max_len = (MAX_SEGMENT_S * f64::from(SAMPLE_RATE)) as usize;
        let sr = f64::from(SAMPLE_RATE);
        let regions = split_long(
            samples_16k,
            padded.as_ref().unwrap_or(&spans),
            max_len,
            FRAME,
            pad,
        )
        .into_iter()
        .map(|(s, e)| SpeechSegment {
            start_s: s as f64 / sr,
            end_s: e as f64 / sr,
        })
        .collect();
        OfflineSpeech {
            regions,
            detected_samples: padded.map(|_| spans),
        }
    }
}

impl Vad for SherpaVad {
    fn segments(&mut self, samples_16k: &[f32]) -> Result<Vec<SpeechSegment>> {
        Ok(self.detect(samples_16k, 0).regions)
    }

    fn offline_segments(&mut self, samples_16k: &[f32]) -> Result<OfflineSpeech> {
        Ok(self.detect(samples_16k, self.offline_pad))
    }
}

/// Extend ordered speech ranges within the track and decode shared context once.
pub(crate) fn pad_and_merge(
    spans: impl IntoIterator<Item = (usize, usize)>,
    pad: usize,
    total: usize,
) -> Vec<(usize, usize)> {
    let mut merged: Vec<(usize, usize)> = Vec::new();
    for (start, end) in spans {
        let start = start.saturating_sub(pad);
        let end = end.saturating_add(pad).min(total);
        if let Some((_, prev_end)) = merged.last_mut()
            && start <= *prev_end
        {
            *prev_end = (*prev_end).max(end);
        } else if end > start {
            merged.push((start, end));
        }
    }
    merged
}

/// Splits every span longer than `max_len` samples at the centre of its
/// quietest `frame`-sample frame (frames aligned to the span start, the first
/// frame excluded; ties go to the later frame, giving longer pieces),
/// repeating until every piece fits. Keep the cut outside the padded edges
/// so a silent margin cannot become a separate recognition request.
pub(crate) fn split_long(
    samples: &[f32],
    spans: &[(usize, usize)],
    max_len: usize,
    frame: usize,
    pad: usize,
) -> Vec<(usize, usize)> {
    let (max_len, frame) = (max_len.max(1), frame.max(1));
    let guard = pad.min(max_len / 2);
    let first_frame = guard.div_ceil(frame).max(1) * frame;
    let mut out = Vec::with_capacity(spans.len());
    for &(start, end) in spans {
        let end = end.min(samples.len());
        let mut cur = start;
        while end.saturating_sub(cur) > max_len {
            let mut best: Option<(f64, usize)> = None;
            let mut f = cur + first_frame;
            let limit = (cur + max_len).min(end - guard);
            while f + frame <= limit {
                let energy: f64 = samples[f..f + frame]
                    .iter()
                    .map(|&x| {
                        if x.is_finite() {
                            let s = f64::from(x);
                            s * s
                        } else {
                            0.0
                        }
                    })
                    .sum();
                if best.is_none_or(|(b, _)| energy <= b) {
                    best = Some((energy, f + frame / 2));
                }
                f += frame;
            }
            let cut = best.map_or(cur + max_len, |(_, c)| c);
            out.push((cur, cut));
            cur = cut;
        }
        if end > cur {
            out.push((cur, end));
        }
    }
    out
}

/// Offline ONNX ASR (transducer with token times, or Moonshine returning
/// region-level untimed text).
pub struct SherpaAsr {
    recognizer: so::OfflineRecognizer,
    allow_untimed: bool,
    batch_size: usize,
}

impl SherpaAsr {
    fn stream_result(&self, stream: &so::OfflineStream) -> Result<AsrOutput> {
        let result = stream
            .get_result()
            .ok_or_else(|| Error::Inference("speech recognition returned no result".into()))?;
        Ok(AsrOutput {
            text: result.text.trim().to_owned(),
            tokens: tokens_for_result(
                &result.tokens,
                result.timestamps.as_deref(),
                result.durations.as_deref(),
                self.allow_untimed,
            )?,
        })
    }
}

impl Asr for SherpaAsr {
    fn transcribe(&self, samples_16k: &[f32]) -> Result<AsrOutput> {
        if samples_16k.is_empty() {
            return Ok(AsrOutput::default());
        }
        let stream = self.recognizer.create_stream();
        stream.accept_waveform(SAMPLE_RATE, samples_16k);
        self.recognizer.decode(&stream);
        self.stream_result(&stream)
    }

    fn transcribe_batch(
        &self,
        items: &[(&[f32], Option<&str>)],
        done: &mut dyn FnMut(usize),
    ) -> Result<Vec<AsrOutput>> {
        if self.batch_size <= 1 || items.len() <= 1 {
            return items
                .iter()
                .map(|&(samples, _)| {
                    let output = self.transcribe(samples)?;
                    done(samples.len());
                    Ok(output)
                })
                .collect();
        }
        let mut outputs: Vec<Option<AsrOutput>> = vec![None; items.len()];
        let mut non_empty: Vec<usize> = Vec::with_capacity(items.len());
        for (idx, &(samples, _)) in items.iter().enumerate() {
            if samples.is_empty() {
                outputs[idx] = Some(AsrOutput::default());
            } else {
                non_empty.push(idx);
            }
        }
        // Sort by sample length so each batched encoder pass pads minimally,
        // then scatter results back into the original segment order.
        non_empty.sort_by_key(|&idx| items[idx].0.len());
        for chunk in non_empty.chunks(self.batch_size) {
            let streams: Vec<so::OfflineStream> = chunk
                .iter()
                .map(|&idx| {
                    let stream = self.recognizer.create_stream();
                    stream.accept_waveform(SAMPLE_RATE, items[idx].0);
                    stream
                })
                .collect();
            let refs: Vec<&so::OfflineStream> = streams.iter().collect();
            self.recognizer.decode_multiple_streams(&refs);
            for (&idx, stream) in chunk.iter().zip(&streams) {
                outputs[idx] = Some(self.stream_result(stream)?);
            }
            done(chunk.iter().map(|&idx| items[idx].0.len()).sum());
        }
        Ok(outputs.into_iter().map(|o| o.unwrap_or_default()).collect())
    }

    /// Hotwords need modified beam search, which this adapter never uses.
    fn accepts_hotwords(&self) -> bool {
        false
    }
}

pub(crate) fn tokens_for_result(
    tokens: &[String],
    timestamps: Option<&[f32]>,
    durations: Option<&[f32]>,
    allow_untimed: bool,
) -> Result<Vec<AsrToken>> {
    if allow_untimed && timestamps.is_none_or(|t| t.len() != tokens.len()) {
        return Ok(Vec::new());
    }
    tokens_from(tokens, timestamps, durations)
}

/// Pairs tokens with their start times and (positive) durations.
pub(crate) fn tokens_from(
    tokens: &[String],
    timestamps: Option<&[f32]>,
    durations: Option<&[f32]>,
) -> Result<Vec<AsrToken>> {
    if tokens.is_empty() {
        return Ok(Vec::new());
    }
    let starts = timestamps
        .filter(|t| t.len() == tokens.len())
        .ok_or_else(|| Error::Inference("speech recognition returned no token times".into()))?;
    Ok(tokens
        .iter()
        .zip(starts)
        .enumerate()
        .map(|(i, (text, &start_s))| AsrToken {
            inferred_start: false,
            inferred_end: false,
            text: text.clone(),
            start_s,
            duration_s: durations
                .and_then(|d| d.get(i))
                .copied()
                .filter(|d| *d > 0.0),
        })
        .collect())
}

/// pyannote segmentation + embedding clustering.
pub struct SherpaDiarizer {
    sd: so::OfflineSpeakerDiarization,
}

impl Diarizer for SherpaDiarizer {
    fn diarize(&self, samples_16k: &[f32]) -> Result<Vec<DiarSegment>> {
        if samples_16k.is_empty() {
            return Ok(Vec::new());
        }
        let result = self
            .sd
            .process(samples_16k)
            .ok_or_else(|| Error::Inference("speaker diarization returned no result".into()))?;
        result
            .sort_by_start_time()
            .into_iter()
            .map(|s| {
                let speaker = u32::try_from(s.speaker).map_err(|_| {
                    Error::Inference(format!("diarization returned speaker {}", s.speaker))
                })?;
                Ok(DiarSegment {
                    start_s: f64::from(s.start),
                    end_s: f64::from(s.end),
                    speaker,
                })
            })
            .collect()
    }
}

/// Speaker embeddings, L2-normalised.
pub struct SherpaEmbedder {
    model_id: String,
    extractor: so::SpeakerEmbeddingExtractor,
    dim: usize,
    max_input_samples: Option<usize>,
}

impl SpeakerEmbedder for SherpaEmbedder {
    fn model_id(&self) -> &str {
        &self.model_id
    }

    fn dim(&self) -> usize {
        self.dim
    }
    fn max_input_samples(&self) -> Option<usize> {
        self.max_input_samples
    }

    fn embed(&self, samples_16k: &[f32]) -> Result<Option<Vec<f32>>> {
        if samples_16k.is_empty() {
            return Ok(None);
        }
        if let Some(limit) = self.max_input_samples
            && samples_16k.len() > limit
        {
            return Err(Error::Inference(format!(
                "speaker-embedding input exceeds model {} capacity ({} samples, limit {limit}); \
                 split audio into bounded ranges",
                self.model_id,
                samples_16k.len()
            )));
        }
        let stream = self.extractor.create_stream().ok_or_else(|| {
            Error::Inference("could not create a speaker-embedding stream".into())
        })?;
        stream.accept_waveform(SAMPLE_RATE, samples_16k);
        stream.input_finished();
        if !self.extractor.is_ready(&stream) {
            return Ok(None);
        }
        let mut v = self
            .extractor
            .compute(&stream)
            .ok_or_else(|| Error::Inference("speaker embedding failed".into()))?;
        if v.len() != self.dim {
            return Err(Error::Inference(format!(
                "speaker embedding has {} values, expected {}",
                v.len(),
                self.dim
            )));
        }
        l2_normalize(&mut v);
        Ok(Some(v))
    }
}

/// The Parakeet archive's `en.wav` (24 kHz) at 16 kHz, resampled chunk by chunk
/// with a flush at the end, as the pipeline does per decoded packet.
#[cfg(test)]
pub(crate) fn en_wav(p: &SherpaProvider) -> Vec<f32> {
    let entry = p.registry().get("parakeet-tdt-0.6b-v3").unwrap();
    let path = p.store.content_dir(entry).unwrap().join("test_wavs/en.wav");
    let wave = so::Wave::read(path.to_str().unwrap()).expect("read en.wav");
    let samples = wave.samples();
    if wave.sample_rate() == SAMPLE_RATE {
        return samples.to_vec();
    }
    let resampler =
        so::LinearResampler::create(wave.sample_rate(), SAMPLE_RATE).expect("create resampler");
    let mut out =
        Vec::with_capacity(samples.len() * SAMPLE_RATE as usize / wave.sample_rate() as usize + 1);
    let chunks: Vec<&[f32]> = samples.chunks(4_096).collect();
    for (i, chunk) in chunks.iter().enumerate() {
        out.extend(resampler.resample(chunk, i + 1 == chunks.len()));
    }
    let expected = samples.len() as f64 * f64::from(SAMPLE_RATE) / f64::from(wave.sample_rate());
    assert!(
        (out.len() as f64 - expected).abs() <= 2.0,
        "{} resampled samples, expected {expected}",
        out.len()
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transducer_defaults_to_one_stream_and_rejects_invalid_batch_sizes() {
        let reg = Registry::builtin().unwrap();
        let mut entry = reg.get("parakeet-tdt-0.6b-v3").unwrap().clone();
        assert_eq!(entry.param_i64("batch_size").unwrap(), Some(1));
        entry.params.remove("batch_size");
        assert_eq!(transducer_batch_size(&entry).unwrap(), 1);
        entry.params.insert("batch_size".into(), 8.into());
        assert_eq!(transducer_batch_size(&entry).unwrap(), 8);
        for size in [0, -1, 9] {
            entry.params.insert("batch_size".into(), size.into());
            let err = transducer(&entry.id, &entry, Path::new("")).err().unwrap();
            assert!(err.to_string().contains("batch_size"), "{err}");
        }
    }

    #[test]
    fn silero_checks_the_window_and_offline_context_before_native_initialization() {
        let reg = Registry::builtin().unwrap();
        let mut entry = reg.get("silero-vad").unwrap().clone();
        assert_eq!(silero_offline_pad(&entry).unwrap(), 8_000);
        entry.params.insert("offline_pad_ms".into(), (-1).into());
        assert!(silero_offline_pad(&entry).is_err());
        entry.params.remove("offline_pad_ms");
        assert_eq!(silero_offline_pad(&entry).unwrap(), 0);
        for size in [-1, 0, 256, 1024] {
            entry.params.insert("window_size".into(), size.into());
            assert!(silero_offline_pad(&entry).is_err());
        }
    }

    #[test]
    fn offline_context_clamps_to_the_track_and_never_duplicates_audio() {
        let spans = [(1, 12), (16, 20), (26, 30), (40, 49)];
        assert_eq!(pad_and_merge(spans, 3, 50), [(0, 33), (37, 50)]);
        assert_eq!(pad_and_merge(spans, 0, 50), spans);
        assert!(pad_and_merge([], 3, 50).is_empty());
    }

    #[test]
    fn split_long_cuts_at_the_quietest_frame() {
        // 100 frames of 10 samples; frame 37 is silent.
        let mut samples = vec![0.5f32; 1_000];
        samples[370..380].fill(0.0);
        let out = split_long(&samples, &[(0, 1_000)], 700, 10, 0);
        assert_eq!(out, [(0, 375), (375, 1_000)]);
        // Short spans pass through; ends are clamped to the input.
        assert_eq!(
            split_long(&samples, &[(5, 50), (900, 2_000)], 700, 10, 0),
            [(5, 50), (900, 1_000)]
        );
    }

    #[test]
    fn long_speech_splits_at_an_interior_pause_instead_of_silent_padding() {
        let mut samples = vec![0.5f32; 730];
        samples[..60].fill(0.0);
        samples[670..].fill(0.0);
        samples[370..380].fill(0.01);
        let spans = pad_and_merge([(60, 350), (390, 670)], 60, samples.len());
        assert_eq!(spans, [(0, 730)]);
        assert_eq!(
            split_long(&samples, &spans, 700, 10, 60),
            [(0, 375), (375, 730)]
        );
    }

    #[test]
    fn split_long_ignores_non_finite_samples_in_first_candidate_frame() {
        // Frame 1 (first candidate frame) contains NaN/Inf; frame 37 is still chosen.
        let mut samples = vec![0.5f32; 1_000];
        samples[10] = f32::NAN;
        samples[11] = f32::INFINITY;
        samples[370..380].fill(0.0);
        let out = split_long(&samples, &[(0, 1_000)], 700, 10, 0);
        assert_eq!(out, [(0, 375), (375, 1_000)]);
    }

    #[test]
    fn split_long_handles_many_pieces() {
        let samples = vec![0.1f32; 10_000];
        let out = split_long(&samples, &[(100, 10_000)], 1_000, 16, 0);
        assert!(out.len() >= 10);
        assert_eq!(out.first().unwrap().0, 100);
        assert_eq!(out.last().unwrap().1, 10_000);
        for w in out.windows(2) {
            assert_eq!(w[0].1, w[1].0);
        }
        assert!(out.iter().all(|(s, e)| e > s && e - s <= 1_000));
    }

    #[test]
    fn tokens_carry_times_and_durations() {
        let toks = vec!["\u{2581}hi".to_owned(), "\u{2581}there".to_owned()];
        let out = tokens_from(&toks, Some(&[0.1, 0.5]), Some(&[0.2, 0.0])).unwrap();
        assert_eq!(out[0].start_s, 0.1);
        assert_eq!(out[0].duration_s, Some(0.2));
        assert_eq!(out[1].duration_s, None);
        assert_eq!(
            tokens_from(&toks, Some(&[0.1, 0.5]), None).unwrap()[0].duration_s,
            None
        );
        assert_eq!(
            tokens_from(&toks, None, None).unwrap_err().code(),
            "inference"
        );
        assert!(tokens_from(&[], None, None).unwrap().is_empty());
        assert_eq!(
            tokens_for_result(&toks, None, None, false)
                .unwrap_err()
                .code(),
            "inference"
        );
        assert!(
            tokens_for_result(&toks, None, None, true)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            tokens_for_result(&toks, Some(&[0.1, 0.5]), Some(&[0.2, 0.3]), true)
                .unwrap()
                .len(),
            2
        );
    }

    #[test]
    fn diarization_threshold_uses_embedder_override_and_validates_bounds() {
        let reg = Registry::builtin().unwrap();
        let diar = reg.require("pyannote-segmentation-3.0").unwrap();
        let titanet = reg.require("nemo-titanet-large").unwrap();
        let campplus = reg.require("3dspeaker-campplus-en").unwrap();

        assert_eq!(
            diarization_clustering_threshold(diar, titanet).unwrap(),
            1.0
        );
        assert!((diarization_clustering_threshold(diar, campplus).unwrap() - 0.7).abs() < 1e-6);

        for bad in [0.0, 1e-50, -0.5, 2.01, f64::NAN] {
            let mut emb = campplus.clone();
            emb.params
                .insert("clustering_threshold".into(), toml::Value::Float(bad));
            assert_eq!(
                diarization_clustering_threshold(diar, &emb)
                    .unwrap_err()
                    .code(),
                "invalid_input",
                "bad={bad}"
            );
        }
    }

    #[test]
    fn load_diarizer_reads_and_validates_window_shift_ratio_from_registry() {
        use crate::store::{InstalledFile, SourceHash, VerifiedMarker};

        let reg = Registry::builtin().unwrap();
        let diar = reg.require("pyannote-segmentation-3.0").unwrap();
        assert_eq!(diar.param_f64("window_shift_ratio").unwrap(), Some(0.1));
        assert_eq!(diarization_window_shift_ratio(diar).unwrap(), 0.1);

        // Omitting the param falls back to 0.1; valid values in (0, 1] pass.
        let mut custom = diar.clone();
        custom.params.remove("window_shift_ratio");
        assert_eq!(diarization_window_shift_ratio(&custom).unwrap(), 0.1);
        for good in [0.1, 0.2, 0.25, 1.0] {
            custom
                .params
                .insert("window_shift_ratio".into(), toml::Value::Float(good));
            assert_eq!(
                diarization_window_shift_ratio(&custom).unwrap(),
                good as f32
            );
        }
        for bad in [
            0.0,
            -0.1,
            1e-50,
            1.0 + 1e-12,
            1.5,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
        ] {
            custom
                .params
                .insert("window_shift_ratio".into(), toml::Value::Float(bad));
            assert_eq!(
                diarization_window_shift_ratio(&custom).unwrap_err().code(),
                "invalid_input",
                "bad={bad}"
            );
        }
        custom.params.insert(
            "window_shift_ratio".into(),
            toml::Value::String("0.2".into()),
        );
        assert_eq!(
            diarization_window_shift_ratio(&custom).unwrap_err().code(),
            "invalid_input"
        );

        // Prove `load_diarizer` actually reads and rejects invalid
        // `window_shift_ratio` before calling sherpa-onnx.
        let data = tempfile::tempdir().unwrap();
        let empty_sha = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        std::fs::write(
            data.path().join(crate::registry::USER_REGISTRY_FILE),
            format!(
                r#"
[[model]]
id = "synthetic-diar"
roles = ["diarization"]
runtime = "onnx"
license = "MIT"
license_verified = true

[model.params]
segmentation = "model.onnx"
window_shift_ratio = 0.0

[[model.files]]
url = "https://example.invalid/model.onnx"
sha256 = "{empty_sha}"
bytes = 0
archive = false

[[model]]
id = "synthetic-emb"
roles = ["speaker_embedding"]
runtime = "onnx"
license = "MIT"
license_verified = true

[model.params]
model = "emb.onnx"

[[model.files]]
url = "https://example.invalid/emb.onnx"
sha256 = "{empty_sha}"
bytes = 0
archive = false
"#
            ),
        )
        .unwrap();
        let store = ModelStore::new(data.path());
        for (id, file) in [
            ("synthetic-diar", "model.onnx"),
            ("synthetic-emb", "emb.onnx"),
        ] {
            let dir = store.model_dir(id).unwrap();
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(file), b"").unwrap();
            store
                .mark_verified(&VerifiedMarker {
                    id: id.into(),
                    sources: vec![SourceHash {
                        file: file.into(),
                        sha256: empty_sha.into(),
                    }],
                    files: vec![InstalledFile {
                        path: file.into(),
                        bytes: 0,
                        sha256: empty_sha.into(),
                    }],
                    params: Default::default(),
                })
                .unwrap();
        }
        let provider = SherpaProvider::from_data_dir(data.path()).unwrap();
        assert_eq!(
            provider
                .load_diarizer("synthetic-diar", "synthetic-emb")
                .err()
                .unwrap()
                .code(),
            "invalid_input"
        );
    }

    #[test]
    fn builtin_webrtc_vad_loads_without_downloaded_files() {
        let data = tempfile::tempdir().unwrap();
        let p = SherpaProvider::new(Registry::builtin().unwrap(), data.path());
        let mut vad = p.load_vad("webrtc-vad").unwrap();
        let segs = vad.segments(&crate::sample_clip_5s_pcm16k()).unwrap();
        assert!(!segs.is_empty());
        assert!(std::fs::read_dir(data.path()).unwrap().next().is_none());
    }

    #[test]
    fn uninstalled_models_are_reported_missing() {
        let data = tempfile::tempdir().unwrap();
        let p = SherpaProvider::new(Registry::builtin().unwrap(), data.path());
        assert_eq!(
            p.load_vad("silero-vad").err().unwrap().code(),
            "model_missing"
        );
        assert_eq!(p.load_vad("nope").err().unwrap().code(), "model_missing");
        assert_eq!(
            p.load_vad("parakeet-tdt-0.6b-v3").err().unwrap().code(),
            "invalid_input"
        );
        assert_eq!(
            p.load_embedder("nemo-titanet-large").err().unwrap().code(),
            "model_missing"
        );
        assert_eq!(
            ModelProvider::load_vad(&p, "silero-vad")
                .err()
                .unwrap()
                .code(),
            "model_missing"
        );
        assert_eq!(
            p.load(&Profile::default()).err().unwrap().code(),
            "model_missing"
        );
    }

    /// Real models (`#[ignore]`d): installed into `BROSCRIBE_DATA_DIR`, or a
    /// temporary folder, from `BROSCRIBE_MODEL_MIRROR` when set, else the
    /// network.
    mod real {
        use std::sync::Mutex;

        use super::*;
        use crate::pull::{PullOptions, pull};

        static PULL: Mutex<()> = Mutex::new(());

        fn provider(ids: &[&str]) -> SherpaProvider {
            let data_dir = std::env::var_os("BROSCRIBE_DATA_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| std::env::temp_dir().join("broscribe-model-tests"));
            let registry = Registry::builtin().unwrap();
            let _guard = PULL.lock().unwrap_or_else(|e| e.into_inner());
            let opts = PullOptions::from_env(false);
            let execution = crate::ExecutionContext::new(
                broscribe_platform_native::NativePlatform::process_tree_control(),
                broscribe_platform_native::NativePlatform::trust_store(),
            );
            for id in ids {
                pull(
                    registry.get(id).unwrap(),
                    &data_dir,
                    &opts,
                    &mut |_, _| {},
                    &execution,
                )
                .unwrap();
            }
            SherpaProvider::new(registry, &data_dir)
        }

        #[test]
        // The mirror also includes a 16 kHz mono fdr.wav from the public-domain
        // inauguration recording, converted to PCM from seconds 2 through 7.
        // https://commons.wikimedia.org/wiki/File:First_Inauguration_of_FDR_-_Fear_Itself_Excerpt.ogg
        #[ignore = "needs the pinned downloads and fdr.wav in BROSCRIBE_CATALOG_MIRROR"]
        fn expanded_catalog_runs_in_the_existing_adapters() {
            use crate::text_embedding::{RtenTextEmbedder, TextEmbedder};

            let mirror = PathBuf::from(std::env::var_os("BROSCRIBE_CATALOG_MIRROR").unwrap());
            let data = tempfile::tempdir().unwrap();
            let store = ModelStore::new(data.path());
            let registry = Registry::builtin().unwrap();
            let execution = crate::ExecutionContext::new(
                broscribe_platform_native::NativePlatform::process_tree_control(),
                broscribe_platform_native::NativePlatform::trust_store(),
            );
            let whisper = ["whisper-small"];
            let searches = [("multilingual-e5-small", 384)];
            let speaker = "wespeaker-resnet34-lm";
            let campplus = "3dspeaker-campplus-en";
            let diarization = "pyannote-segmentation-3.0";
            for id in whisper
                .into_iter()
                .chain(searches.map(|(id, _)| id))
                .chain([speaker, campplus, diarization])
            {
                let entry = registry.require(id).unwrap();
                let files = mirror.join(id);
                assert!(
                    entry
                        .files
                        .iter()
                        .all(|file| files.join(file.file_name()).is_file()),
                    "{id}"
                );
                let options = PullOptions {
                    mirror: Some(files),
                    ..Default::default()
                };
                pull(entry, data.path(), &options, &mut |_, _| {}, &execution).unwrap();
                assert_eq!(store.doctor(entry, true).unwrap(), Health::Installed);
            }

            let models = SherpaProvider::new(registry, data.path());
            let sample = store.model_dir(whisper[0]).unwrap().join("jfk.wav");
            let wave = so::Wave::read(sample.to_str().unwrap()).unwrap();
            assert_eq!(wave.sample_rate(), SAMPLE_RATE);
            let audio = wave.samples();
            for id in whisper {
                let result = models
                    .load_whisper(id)
                    .unwrap()
                    .transcribe_with(audio, Some("en"))
                    .unwrap();
                assert!(
                    result.text.to_lowercase().contains("country"),
                    "{id}: {}",
                    result.text
                );
                assert!(!result.tokens.is_empty(), "{id}");
            }
            let speaker_model = models.load_speaker_embedder(speaker).unwrap();
            let segment = |start: usize, end: usize| {
                &audio[start * SAMPLE_RATE as usize..end * SAMPLE_RATE as usize]
            };
            let vector = speaker_model.embed(segment(1, 5)).unwrap().unwrap();
            let norm = vector.iter().map(|value| value * value).sum::<f32>();
            assert_eq!(vector.len(), 256);
            assert!((norm - 1.0).abs() < 1e-4, "{norm}");
            let same = speaker_model.embed(segment(6, 10)).unwrap().unwrap();
            let negative = mirror.join("fdr.wav");
            let negative = so::Wave::read(negative.to_str().unwrap()).unwrap();
            assert_eq!(negative.sample_rate(), SAMPLE_RATE);
            let different = speaker_model.embed(negative.samples()).unwrap().unwrap();
            let cosine = |other: &[f32]| vector.iter().zip(other).map(|(a, b)| a * b).sum::<f32>();
            assert!(
                cosine(&same) > cosine(&different),
                "same {}, different {}",
                cosine(&same),
                cosine(&different)
            );
            assert!(
                !models
                    .load_diarizer(diarization, speaker)
                    .unwrap()
                    .diarize(audio)
                    .unwrap()
                    .is_empty()
            );
            for (id, dim) in searches {
                let model =
                    RtenTextEmbedder::new(models.registry().require(id).unwrap(), &store).unwrap();
                let inputs = [
                    "The sales budget was approved.".to_owned(),
                    "O orçamento de vendas foi aprovado.".to_owned(),
                    "My cat is sleeping on the sofa.".to_owned(),
                ];
                let vectors = model.embed(&inputs).unwrap();
                assert_eq!(vectors.len(), 3, "{id}");
                assert!(vectors.iter().all(|vector| vector.len() == dim), "{id}");
                let q = model
                    .embed_query("The budget for sales was approved.")
                    .unwrap();
                let similarity = |index: usize| {
                    q.iter()
                        .zip(&vectors[index])
                        .map(|(a, b)| a * b)
                        .sum::<f32>()
                };
                assert!(similarity(1) > similarity(2), "{id}");
            }
        }

        #[test]
        #[ignore = "needs downloaded models"]
        fn campplus_embedder_and_diarizer_smoke_test() {
            let p = provider(&["pyannote-segmentation-3.0", "3dspeaker-campplus-en"]);
            let embedder = p.load_speaker_embedder("3dspeaker-campplus-en").unwrap();
            assert_eq!(embedder.model_id(), "3dspeaker-campplus-en");
            assert_eq!(embedder.dim(), 512);
            let clip = crate::sample_clip_5s_pcm16k();
            let a = embedder
                .embed(&clip[9_600..32_000])
                .unwrap()
                .expect("first speech slice embedding");
            assert_eq!(a.len(), 512);
            let norm = a.iter().map(|x| x * x).sum::<f32>().sqrt();
            assert!((norm - 1.0).abs() < 1e-4, "norm={norm}");
            let b = embedder
                .embed(&clip[51_200..73_600])
                .unwrap()
                .expect("second speech slice embedding");
            let tone: Vec<f32> = (0..22_400)
                .map(|i| 0.2 * (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 16_000.0).sin())
                .collect();
            let neg = embedder.embed(&tone).unwrap().expect("tone embedding");
            let cosine = |v: &[f32]| a.iter().zip(v).map(|(x, y)| x * y).sum::<f32>();
            let same_sim = cosine(&b);
            let tone_sim = cosine(&neg);
            assert!(
                same_sim > tone_sim,
                "same_sim={same_sim} should beat tone_sim={tone_sim}"
            );

            let diarizer = p
                .load_diarizer("pyannote-segmentation-3.0", "3dspeaker-campplus-en")
                .unwrap();
            let segs = diarizer.diarize(&clip).unwrap();
            assert!(!segs.is_empty());
            assert!(segs.iter().all(|s| s.end_s > s.start_s));
            let mut speakers: Vec<u32> = segs.iter().map(|s| s.speaker).collect();
            speakers.sort_unstable();
            speakers.dedup();
            eprintln!(
                "campplus smoke: dim=512 same_sim={same_sim:.4} tone_sim={tone_sim:.4} segs={} speakers={}",
                segs.len(),
                speakers.len()
            );
        }

        #[test]
        #[ignore = "needs downloaded models"]
        fn asr_transcribes_the_test_wav() {
            let p = provider(&["parakeet-tdt-0.6b-v3"]);
            let asr = p.load_asr("parakeet-tdt-0.6b-v3").unwrap();
            let audio = en_wav(&p);
            let duration = audio.len() as f32 / SAMPLE_RATE as f32;
            let out = asr.transcribe(&audio).unwrap();
            eprintln!(
                "asr: {} chars, {} tokens, {duration:.2} s",
                out.text.len(),
                out.tokens.len()
            );
            assert!(!out.text.is_empty());
            assert!(!out.tokens.is_empty());
            assert!(out.tokens.windows(2).all(|w| w[0].start_s <= w[1].start_s));
            assert!(
                out.tokens
                    .iter()
                    .all(|t| t.start_s >= 0.0 && t.start_s <= duration)
            );
            assert!(!asr.accepts_hotwords());
        }

        #[test]
        #[ignore = "needs downloaded models"]
        fn embedder_returns_a_unit_vector() {
            let p = provider(&["parakeet-tdt-0.6b-v3", "nemo-titanet-large"]);
            let e = p.load_embedder("nemo-titanet-large").unwrap();
            assert_eq!(e.model_id(), "nemo-titanet-large");
            assert_eq!(e.dim(), 192);
            let v = e.embed(&en_wav(&p)).unwrap().expect("embedding");
            assert_eq!(v.len(), 192);
            let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
            assert!((norm - 1.0).abs() < 1e-4, "norm {norm}");
            assert_eq!(e.embed(&[]).unwrap(), None);
        }

        #[test]
        #[ignore = "needs downloaded models"]
        fn wespeaker_embeds_the_bundled_speech_clip() {
            let id = "wespeaker-resnet34-lm";
            let p = provider(&[id]);
            let e = p.load_embedder(id).unwrap();
            let v = e
                .embed(&crate::sample_clip_5s_pcm16k())
                .unwrap()
                .expect("embedding");
            assert_eq!(v.len(), 256);
            assert!((v.iter().map(|x| x * x).sum::<f32>() - 1.0).abs() < 1e-4);
        }

        #[test]
        #[ignore = "needs downloaded models"]
        fn silero_onset_is_stable_when_only_leading_silence_changes() {
            let p = provider(&["parakeet-tdt-0.6b-v3", "silero-vad"]);
            let mut vad = p.load_vad("silero-vad").unwrap();
            let speech = en_wav(&p);
            let sr = SAMPLE_RATE as usize;
            let offsets = [sr, sr + sr / 2].map(|padding| {
                let mut audio = vec![0.0; padding];
                audio.extend_from_slice(&speech);
                let first = vad.segments(&audio).unwrap()[0].start_s;
                first - padding as f64 / sr as f64
            });
            let two_windows = (2 * FRAME) as f64 / sr as f64;
            assert!(
                (offsets[0] - offsets[1]).abs() <= two_windows,
                "{offsets:?}"
            );
        }

        #[test]
        #[ignore = "needs downloaded models"]
        fn vad_finds_speech_between_silences() {
            let p = provider(&["parakeet-tdt-0.6b-v3", "silero-vad"]);
            let mut vad = p.load_vad("silero-vad").unwrap();
            let mut audio = vec![0.0f32; 16_000];
            audio.extend(en_wav(&p));
            audio.extend(std::iter::repeat_n(0.0, 16_000));
            let total = audio.len() as f64 / 16_000.0;
            let segs = vad.segments(&audio).unwrap();
            eprintln!("vad: {} segments over {total:.2} s: {segs:?}", segs.len());
            assert!(!segs.is_empty());
            assert!(segs[0].start_s >= 0.5, "{segs:?}");
            assert!(
                segs.iter()
                    .all(|s| s.end_s <= total && s.end_s - s.start_s <= 30.0)
            );
            // Offline padding must not leak into live endpointing.
            let offline = vad.offline_segments(&audio).unwrap();
            let detected = offline.detected_samples.unwrap();
            assert_eq!(detected[0].0 as f64 / 16_000.0, segs[0].start_s);
            let offline = offline.regions;
            assert!((segs[0].start_s - offline[0].start_s - 0.5).abs() < 1e-6);
            assert!(
                offline
                    .windows(2)
                    .all(|pair| pair[0].end_s <= pair[1].start_s)
            );
            assert_eq!(vad.segments(&audio).unwrap(), segs);
        }

        #[test]
        #[ignore = "needs downloaded models"]
        fn diarizer_and_full_profile_load() {
            let p = provider(&[
                "silero-vad",
                "parakeet-tdt-0.6b-v3",
                "pyannote-segmentation-3.0",
                "nemo-titanet-large",
            ]);
            let set = p.load(&Profile::default()).unwrap();
            let segs = set.diarizer.diarize(&en_wav(&p)).unwrap();
            let mut speakers: Vec<u32> = segs.iter().map(|s| s.speaker).collect();
            speakers.sort_unstable();
            speakers.dedup();
            eprintln!(
                "diarizer: {} segments, {} speakers",
                segs.len(),
                speakers.len()
            );
            assert!(!segs.is_empty());
            assert!(segs.iter().all(|s| s.end_s > s.start_s));
            assert!(set.diarizer.diarize(&[]).unwrap().is_empty());
        }

        #[test]
        #[ignore = "needs downloaded models"]
        fn moonshine_base_transcribes_sample_clip() {
            let p = provider(&["moonshine-base"]);
            let asr = p.load_asr("moonshine-base").unwrap();
            let clip = crate::sample_clip_5s_pcm16k();
            let out = asr.transcribe(&clip).unwrap();
            eprintln!(
                "moonshine-base text={:?} tokens={}",
                out.text,
                out.tokens.len()
            );
            let lower = out.text.to_lowercase();
            assert!(
                lower.contains("ask") || lower.contains("country") || lower.contains("fellow"),
                "unexpected Moonshine transcript: {:?}",
                out.text
            );
            assert!(out.tokens.is_empty());
            assert!(!asr.accepts_hotwords());
        }

        #[test]
        #[ignore = "needs downloaded models"]
        fn opt_in_native_batches_restore_input_order_and_progress() {
            let id = "parakeet-tdt-0.6b-v3";
            let mut p = provider(&[id]);
            let entry = p.registry.models.iter_mut().find(|m| m.id == id).unwrap();
            entry.params.insert("batch_size".into(), 2.into());
            let asr = p.load_asr(id).unwrap();
            let clip = en_wav(&p);
            let long = &clip[..];
            let short = &clip[..clip.len() / 4];
            // Sorting pairs identical inputs so this tests the multi-stream
            // path without assuming parity between different INT8 batches.
            let inputs = [long, short, &[], long, short].map(|s| (s, None));
            let mut progress = Vec::new();
            let out = asr
                .transcribe_batch(&inputs, &mut |n| progress.push(n))
                .unwrap();
            assert_eq!(progress, [2 * short.len(), 2 * long.len()]);
            assert_eq!(out.len(), inputs.len());
            assert_eq!(out[2], AsrOutput::default());
            assert!(out[0].tokens.len() > out[1].tokens.len());
            assert_eq!(out[0], out[3]);
            assert_eq!(out[1], out[4]);
        }

        #[test]
        #[ignore = "needs downloaded models"]
        fn transcribe_batch_matches_single_stream_transcribe() {
            let p = provider(&["parakeet-tdt-0.6b-v3"]);
            let asr = p.load_asr("parakeet-tdt-0.6b-v3").unwrap();
            let clip = en_wav(&p);
            let q = clip.len() / 4;
            // Text and word timing must not change with the surrounding
            // clips. Native INT8 batches can shift timestamps by 80 ms.
            let slices: Vec<(&[f32], Option<&str>)> = vec![
                (&clip[..], Some("en")),
                (&clip[..q], Some("en")),
                (&clip[q..3 * q], None),
                (&clip[q..], Some("en")),
            ];
            let mut done = 0;
            let batched = asr.transcribe_batch(&slices, &mut |n| done += n).unwrap();
            assert_eq!(
                done,
                slices.iter().map(|(audio, _)| audio.len()).sum::<usize>()
            );
            assert_eq!(batched.len(), slices.len());
            for (idx, (batch_out, &(audio, lang))) in batched.iter().zip(&slices).enumerate() {
                let single_out = asr.transcribe_with(audio, lang).unwrap();
                assert_eq!(batch_out.text, single_out.text, "slice {idx} text");
                assert_eq!(
                    batch_out.tokens.len(),
                    single_out.tokens.len(),
                    "slice {idx} token count"
                );
                for (tok_ix, (bt, st)) in
                    batch_out.tokens.iter().zip(&single_out.tokens).enumerate()
                {
                    assert_eq!(bt.text, st.text, "slice {idx} token {tok_ix} text");
                    assert!(
                        (bt.start_s - st.start_s).abs() <= 1e-3,
                        "slice {idx} token {tok_ix} start_s: {} vs {}",
                        bt.start_s,
                        st.start_s
                    );
                    match (bt.duration_s, st.duration_s) {
                        (Some(bd), Some(sd)) => assert!(
                            (bd - sd).abs() <= 1e-3,
                            "slice {idx} token {tok_ix} duration_s: {bd} vs {sd}"
                        ),
                        (None, None) => {}
                        other => {
                            panic!("slice {idx} token {tok_ix} duration_s mismatch: {other:?}")
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod native_capacity_tests {
    use super::*;

    #[test]
    #[ignore = "requires the installed native speaker model in BROSCRIBE_DATA_DIR"]
    fn declared_capacity_rejects_oversized_native_input_without_abort() {
        let data = std::env::var_os("BROSCRIBE_DATA_DIR").expect("model data directory");
        let provider = SherpaProvider::new(Registry::builtin().unwrap(), Path::new(&data));
        let model = provider
            .load_speaker_embedder("nemo-titanet-large")
            .unwrap();
        let limit = model
            .max_input_samples()
            .expect("declared runtime capacity");
        let input = vec![0.2; limit + 60 * SAMPLE_RATE as usize];
        let error = model.embed(&input).unwrap_err();
        assert_eq!(error.code(), "inference");
    }
}
