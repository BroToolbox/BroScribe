//! Model registry (design §8), model store, `pull`, runtime adapter traits
//! and their local and remote implementations.

pub mod adapters;
pub mod execution;
#[cfg(any(test, feature = "test-support"))]
pub mod fakes;
pub mod http;
pub mod llm;
pub mod outbound;
pub mod preflight;
pub mod pull;
pub mod registry;
pub mod sherpa;
pub mod store;
pub mod text_embedding;
mod transcribe;
pub mod webrtc_vad;
pub mod whisper;

pub use adapters::{
    Asr, AsrLanguage, AsrOutput, AsrToken, DiarSegment, Diarizer, EphemeralModels, ModelProvider,
    ModelSet, OfflineSpeech, SpeakerEmbedder, SpeechModels, SpeechSegment, Vad,
};
pub use execution::{ExecutionContext, TRUST_STORE_UNAVAILABLE, TlsState};
pub use pull::{MIRROR_ENV, PullOptions, PullOutcome, pull};
pub use registry::{
    BUILTIN_RUNTIME, LanguageSupport, ModelEntry, ModelFile, ModelMigration, ProfileEntry,
    Registry, RetiredModel, Role, best_speech_model, fit_score, is_recommended, language_score,
    normalize_lang_tag, rank_speech_models,
};
pub use sherpa::SherpaProvider;
pub use store::{Health, ModelStore, OrphanedModel, VerifiedMarker};
#[cfg(any(test, feature = "test-support"))]
pub use text_embedding::FakeTextEmbedder;
pub use text_embedding::{HttpEmbedder, RTEN_RUNTIME, RtenTextEmbedder, TextEmbedder};
pub use transcribe::RUNTIME as TRANSCRIBE_RUNTIME;
pub use webrtc_vad::WebRtcVad;
pub use whisper::WhisperAsr;

/// Public-domain 5.0 s 16 kHz mono PCM16 WAV clip (J.F. Kennedy inaugural
/// address, 20 Jan 1961, 17 U.S.C. §105), trimmed from `[0.0 s, 5.0 s)` (first
/// 80,000 samples) of `ggml-org/whisper.cpp@b0a11594aec50892a02cd8d129eee2dfe93a8bb8`
/// `samples/jfk.wav` (SHA-256 `59dfb9a4acb36fe2a2affc14bacbee2920ff435cb13cc314a08c13f66ba7860e`).
const SAMPLE_CLIP_5S_WAV: &[u8] = include_bytes!("../assets/jfk-5s.wav");

/// Decoded 16 kHz mono `f32` frames (`[-1.0, 1.0]`) of the bundled 5.0 s public
/// domain sample clip for ASR-only model verification.
pub fn sample_clip_5s_pcm16k() -> Vec<f32> {
    debug_assert!(SAMPLE_CLIP_5S_WAV.len() > 44);
    debug_assert_eq!(&SAMPLE_CLIP_5S_WAV[..4], b"RIFF");
    SAMPLE_CLIP_5S_WAV[44..]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&chunk| f32::from(i16::from_le_bytes(chunk)) / 32768.0)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sample_clip_5s_has_valid_pcm16_mono_16khz_header() {
        assert_eq!(SAMPLE_CLIP_5S_WAV.len(), 44 + 160_000);
        assert_eq!(&SAMPLE_CLIP_5S_WAV[..4], b"RIFF");
        assert_eq!(&SAMPLE_CLIP_5S_WAV[8..12], b"WAVE");
        assert_eq!(&SAMPLE_CLIP_5S_WAV[12..16], b"fmt ");
        let audio_format = u16::from_le_bytes([SAMPLE_CLIP_5S_WAV[20], SAMPLE_CLIP_5S_WAV[21]]);
        let channels = u16::from_le_bytes([SAMPLE_CLIP_5S_WAV[22], SAMPLE_CLIP_5S_WAV[23]]);
        let sample_rate = u32::from_le_bytes([
            SAMPLE_CLIP_5S_WAV[24],
            SAMPLE_CLIP_5S_WAV[25],
            SAMPLE_CLIP_5S_WAV[26],
            SAMPLE_CLIP_5S_WAV[27],
        ]);
        let bits_per_sample = u16::from_le_bytes([SAMPLE_CLIP_5S_WAV[34], SAMPLE_CLIP_5S_WAV[35]]);
        assert_eq!(audio_format, 1);
        assert_eq!(channels, 1);
        assert_eq!(sample_rate, 16_000);
        assert_eq!(bits_per_sample, 16);
        assert_eq!(&SAMPLE_CLIP_5S_WAV[36..40], b"data");
        let data_bytes = u32::from_le_bytes([
            SAMPLE_CLIP_5S_WAV[40],
            SAMPLE_CLIP_5S_WAV[41],
            SAMPLE_CLIP_5S_WAV[42],
            SAMPLE_CLIP_5S_WAV[43],
        ]);
        assert_eq!(data_bytes, 160_000);

        let pcm = sample_clip_5s_pcm16k();
        assert_eq!(pcm.len(), 80_000);
        assert!(
            pcm.iter()
                .all(|s| s.is_finite() && (-1.0..=1.0).contains(s))
        );
    }
}
