//! Runtime adapter traits. All audio is 16 kHz mono f32 (design §6.3).

use broscribe_core::Result;
use broscribe_core::config::Profile;
pub use broscribe_core::identity::l2_normalize;

/// Speech region in seconds from the start of the input.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SpeechSegment {
    pub start_s: f64,
    pub end_s: f64,
}

/// Recognition regions and, when context was added, the original ordered,
/// half-open sample ranges. A later cut can isolate a stretch of context.
#[derive(Default)]
pub struct OfflineSpeech {
    pub regions: Vec<SpeechSegment>,
    pub detected_samples: Option<Vec<(usize, usize)>>,
}

impl OfflineSpeech {
    pub fn unpadded(regions: Vec<SpeechSegment>) -> Self {
        Self {
            regions,
            detected_samples: None,
        }
    }
}

pub trait Vad {
    /// Speech regions of the whole input (stateful runtimes are reset per call).
    fn segments(&mut self, samples_16k: &[f32]) -> Result<Vec<SpeechSegment>>;

    /// Final transcription can include extra context around speech without
    /// delaying the live worker's decision that a phrase has ended.
    fn offline_segments(&mut self, samples_16k: &[f32]) -> Result<OfflineSpeech> {
        self.segments(samples_16k).map(OfflineSpeech::unpadded)
    }

    /// Regions used to measure a single voice. Detectors that add context
    /// even to live segments must omit it here.
    fn voice_segments(&mut self, samples_16k: &[f32]) -> Result<Vec<SpeechSegment>> {
        self.segments(samples_16k)
    }
}

/// A recognised token; times are seconds from the start of the input.
#[derive(Clone, Debug, PartialEq)]
pub struct AsrToken {
    /// BPE piece; a leading `▁` or space starts a new word.
    pub text: String,
    pub start_s: f32,
    /// The adapter supplied a fallback start (for example an unknown
    /// Whisper timestamp). Kept in memory only, independent of duration.
    pub inferred_start: bool,
    /// The adapter clipped the end, even if a positive duration remains.
    pub inferred_end: bool,
    pub duration_s: Option<f32>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct AsrOutput {
    pub text: String,
    pub tokens: Vec<AsrToken>,
}

/// What the decoder actually used for one region. An accepted hint is
/// an instruction to the decoder, not a prediction about the audio.
#[derive(Debug, PartialEq, Eq)]
pub enum AsrLanguage {
    /// The call ended before text decoding, even if language detection ran.
    Skipped,
    /// Text decoding ran but the adapter cannot attest to a language.
    Unreported,
    Accepted(String),
    Detected(String),
}

/// Counts only. A decoder may drop oversized or duplicate terms.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HotwordCounts {
    pub received_terms: usize,
    pub applied_terms: usize,
    pub prompt_tokens: usize,
}

pub trait Asr {
    /// Transcribes one segment (under 30 s).
    fn transcribe(&self, samples_16k: &[f32]) -> Result<AsrOutput>;

    /// Transcribes one segment in a known language (BCP 47 tag; `None` lets
    /// the runtime detect it). The pipeline splits its input at language-span
    /// boundaries, so one call never mixes languages. Runtimes without a
    /// language setting ignore it.
    fn transcribe_with(&self, samples_16k: &[f32], language: Option<&str>) -> Result<AsrOutput> {
        let _ = language;
        self.transcribe(samples_16k)
    }

    /// Like [`Self::transcribe_with`], with the language decision from this
    /// decode. In particular, never infer acceptance from a successful call.
    fn transcribe_with_language(
        &self,
        samples_16k: &[f32],
        language: Option<&str>,
    ) -> Result<(AsrOutput, AsrLanguage)> {
        if samples_16k.is_empty() {
            return Ok((AsrOutput::default(), AsrLanguage::Skipped));
        }
        let output = self.transcribe_with(samples_16k, language)?;
        Ok((output, AsrLanguage::Unreported))
    }

    /// Transcribes a batch of `(samples_16k, language)` segments in input
    /// order. Runtimes that support native multi-stream batching (such as
    /// sherpa-onnx transducers) override this to amortise encoder work across
    /// segments; the default delegates to [`Self::transcribe_with`]/[`Self::transcribe`].
    /// `done` gets the number of samples recognised since its last call.
    fn transcribe_batch(
        &self,
        items: &[(&[f32], Option<&str>)],
        done: &mut dyn FnMut(usize),
    ) -> Result<Vec<AsrOutput>> {
        items
            .iter()
            .map(|&(samples, lang)| {
                let output = match lang {
                    Some(l) => self.transcribe_with(samples, Some(l)),
                    None => self.transcribe(samples),
                }?;
                done(samples.len());
                Ok(output)
            })
            .collect()
    }

    /// Request in-memory provenance for word boundaries during analysis.
    /// Only the benchmark observer opts in. Decoding is unchanged.
    fn retain_word_timing_provenance(&self) -> bool {
        false
    }

    fn accepts_hotwords(&self) -> bool;

    /// Terms received, terms kept and tokens in the current decoder prompt.
    /// No text leaves the adapter. None means it cannot attest to these counts.
    fn hotword_counts(&self) -> Option<HotwordCounts> {
        None
    }

    /// Ordered indices into the last list supplied to `set_hotwords` that
    /// made the initial prompt. This does not imply audio was decoded.
    fn hotword_indices(&self) -> Option<&[usize]> {
        None
    }

    /// Biases recognition towards `terms` (attendee names, known people,
    /// configured terms; earlier terms take priority when the runtime's prompt
    /// limit is reached). Ignored unless `accepts_hotwords()`; replaces any
    /// previous terms.
    fn set_hotwords(&mut self, terms: &[String]) -> Result<()> {
        let _ = terms;
        Ok(())
    }
}

/// A diarized turn; `speaker` is a 0-based cluster label.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DiarSegment {
    pub start_s: f64,
    pub end_s: f64,
    pub speaker: u32,
}

pub trait Diarizer {
    fn diarize(&self, samples_16k: &[f32]) -> Result<Vec<DiarSegment>>;
}

pub trait SpeakerEmbedder {
    /// Registry ID; embeddings are only compared within one model.
    fn model_id(&self) -> &str;
    fn dim(&self) -> usize;
    /// Declared limit of one native inference; callers must subdivide longer audio.
    /// `None` means the runtime has not declared a limit.
    fn max_input_samples(&self) -> Option<usize> {
        None
    }
    /// L2-normalised embedding, or `None` when the input is too short.
    fn embed(&self, samples_16k: &[f32]) -> Result<Option<Vec<f32>>>;
}

/// The models of one profile, loaded once per process.
pub struct ModelSet {
    pub vad: Box<dyn Vad + Send>,
    pub asr: Box<dyn Asr + Send>,
    pub diarizer: Box<dyn Diarizer + Send>,
    pub embedder: Box<dyn SpeakerEmbedder + Send>,
}

/// Diarization and embeddings for calibration without speech recognition.
pub struct SpeakerModels {
    pub diarizer: Box<dyn Diarizer + Send>,
    pub embedder: Box<dyn SpeakerEmbedder + Send>,
}

/// Speech recognition alone, independent of any installed speaker models.
pub struct SpeechModels {
    pub vad: Box<dyn Vad + Send>,
    pub asr: Box<dyn Asr + Send>,
}

/// Ephemeral meeting transcription models (VAD, ASR and diarizer, without a
/// separate speaker embedding session).
pub struct EphemeralModels {
    pub vad: Box<dyn Vad + Send>,
    pub asr: Box<dyn Asr + Send>,
    pub diarizer: Box<dyn Diarizer + Send>,
}

pub trait ModelProvider: Send + Sync {
    /// Loads the profile's models; `Error::ModelMissing` when one is not installed.
    fn load(&self, profile: &Profile) -> Result<ModelSet>;

    /// Speaker-only calibration. Providers with independent model files
    /// override this so missing speech models cannot prevent a fit.
    fn load_speakers(&self, profile: &Profile) -> Result<SpeakerModels> {
        let set = self.load(profile)?;
        Ok(SpeakerModels {
            diarizer: set.diarizer,
            embedder: set.embedder,
        })
    }

    /// Loads just the profile's speech detector and recognizer.
    fn load_speech(&self, profile: &Profile) -> Result<SpeechModels> {
        Ok(SpeechModels {
            vad: self.load_vad(&profile.vad)?,
            asr: self.load_asr(&profile.asr)?,
        })
    }

    /// Loads VAD, ASR and diarizer without loading the speaker embedder.
    fn load_ephemeral(&self, profile: &Profile) -> Result<EphemeralModels> {
        let set = self.load(profile)?;
        Ok(EphemeralModels {
            vad: set.vad,
            asr: set.asr,
            diarizer: set.diarizer,
        })
    }

    /// Loads only one VAD model, for commands that need speech regions
    /// without transcribing, diarizing or embedding (e.g. the enrollment
    /// readiness check).
    fn load_vad(&self, model_id: &str) -> Result<Box<dyn Vad + Send>>;

    /// Loads only one ASR model, for isolated speech-model checks without
    /// requiring VAD, diarization or speaker-embedding downloads.
    fn load_asr(&self, model_id: &str) -> Result<Box<dyn Asr + Send>>;

    /// Loads only one speaker-embedding model, for commands that embed audio
    /// without transcribing or diarizing it (e.g. re-embedding after a switch).
    fn load_embedder(&self, model_id: &str) -> Result<Box<dyn SpeakerEmbedder + Send>>;
}
