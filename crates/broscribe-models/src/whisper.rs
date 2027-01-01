//! whisper.cpp (through `whisper-rs`) implementation of [`Asr`] (plan §5,
//! §12.12): language per call, hotwords as Whisper's initial prompt (up to
//! 223 tokens in a 448-token context, counted by the model's tokenizer) and
//! token-level timestamps converted to [`AsrToken`]s.

use std::path::Path;
use std::sync::Mutex;

use broscribe_core::{Error, Result};
use whisper_rs::{
    FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters, WhisperError,
    WhisperState, WhisperTokenId,
};

use crate::adapters::{Asr, AsrLanguage, AsrOutput, AsrToken, HotwordCounts};

/// Registry `runtime` of whisper.cpp models.
pub const RUNTIME: &str = "whisper";
/// Application cap. A 448-token text context leaves room for 223 prompt tokens.
pub const MAX_PROMPT_TOKENS: usize = 224;
/// whisper.cpp's command-line default.
pub const DEFAULT_BEAM_SIZE: i64 = 5;
/// Joins hotwords in the prompt.
const PROMPT_SEPARATOR: &str = ", ";
/// Input is 16 kHz mono; whisper.cpp times are in centiseconds.
const SAMPLES_PER_CENTISECOND: i64 = 160;

/// A loaded whisper.cpp model with one decoding state, reused (and reset by
/// whisper.cpp) on every call.
pub struct WhisperAsr {
    ctx: WhisperContext,
    state: Mutex<WhisperState>,
    prompt: HotwordPrompt,
    threads: i32,
    beam_size: i32,
}

impl WhisperAsr {
    /// Loads the ggml model file. With the `metal` feature whisper.cpp runs on
    /// the GPU. whisper.cpp and ggml logs are discarded: decoder diagnostics
    /// can carry transcript text.
    pub fn load(model_id: &str, model_file: &Path, threads: i32, beam_size: i32) -> Result<Self> {
        whisper_rs::install_logging_hooks();
        let mut ctx_params = WhisperContextParameters::default();
        // Flash attention speeds up encoder/decoder attention on Metal/CPU and
        // cuts KV-cache memory without changing token-timestamp accuracy (DTW
        // is not used).
        ctx_params.flash_attn(true);
        let ctx = WhisperContext::new_with_params(model_file, ctx_params)
            .map_err(|e| failed(&format!("could not load model {model_id}"), e))?;
        let state = ctx
            .create_state()
            .map_err(|e| failed(&format!("could not create a state for {model_id}"), e))?;
        Ok(Self {
            ctx,
            state: Mutex::new(state),
            prompt: HotwordPrompt::default(),
            threads: threads.max(1),
            beam_size: beam_size.max(1),
        })
    }
}

fn prompt_limit(text_ctx: i32) -> usize {
    // whisper.cpp puts whisper_token_prev in the history half of the context
    // and drops the oldest prompt tokens if the rest does not fit.
    usize::try_from(text_ctx / 2)
        .unwrap_or(0)
        .saturating_sub(1)
        .min(MAX_PROMPT_TOKENS)
}

impl Asr for WhisperAsr {
    fn transcribe(&self, samples_16k: &[f32]) -> Result<AsrOutput> {
        self.transcribe_with(samples_16k, None)
    }

    fn transcribe_with(&self, samples_16k: &[f32], language: Option<&str>) -> Result<AsrOutput> {
        self.transcribe_with_language(samples_16k, language)
            .map(|(output, _)| output)
    }

    fn transcribe_with_language(
        &self,
        samples_16k: &[f32],
        language: Option<&str>,
    ) -> Result<(AsrOutput, AsrLanguage)> {
        // whisper.cpp reflects samples 1 through 200 (half its 400-point
        // FFT) before checking the number of mel frames.
        if samples_16k.len() <= 200 {
            return Ok((AsrOutput::default(), AsrLanguage::Skipped));
        }
        let language = language
            .and_then(language_or_detect)
            .filter(|code| in_vocabulary(code, self.ctx.n_vocab()));
        let mut params = FullParams::new(if self.beam_size > 1 {
            SamplingStrategy::BeamSearch {
                beam_size: self.beam_size,
                patience: -1.0,
            }
        } else {
            SamplingStrategy::Greedy { best_of: 5 }
        });
        params.set_n_threads(self.threads);
        // `None` makes whisper.cpp detect the language.
        params.set_language(language);
        params.set_translate(false);
        // Every call is an independent segment: no text carried over.
        params.set_no_context(true);
        params.set_token_timestamps(true);
        params.set_suppress_blank(true);
        params.set_suppress_nst(true);
        params.set_print_special(false);
        params.set_print_progress(false);
        params.set_print_realtime(false);
        params.set_print_timestamps(false);
        if !self.prompt.tokens.is_empty() {
            params.set_tokens(&self.prompt.tokens);
        }

        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state
            .full(params, samples_16k)
            .map_err(|e| failed("speech recognition failed", e))?;
        // Text tokens precede every special token (end of text, timestamps…).
        let eot = self.ctx.token_eot();
        let mut asm = TokenAssembler::new(samples_16k.len());
        for segment in state.as_iter() {
            for i in 0..segment.n_tokens() {
                let Some(token) = segment.get_token(i) else {
                    continue;
                };
                if token.token_id() >= eot {
                    continue;
                }
                let data = token.token_data();
                let bytes = token
                    .to_bytes()
                    .map_err(|e| failed("returned a token without text", e))?;
                asm.push(bytes, data.t0, data.t1);
            }
        }
        // A forced language also sets the state's language ID. Read the
        // prediction only for auto mode, while we still own this decode.
        let language = match (self.ctx.is_multilingual(), language) {
            // With zero offset and duration, whisper.cpp returns before
            // decoding below 10 mel frames and exits the seek loop at 10.
            // Automatic language detection can already have run by then.
            _ if state.n_len() <= 10 => AsrLanguage::Skipped,
            // English-only models never insert a language token, even
            // when the requested code passes the vocabulary size check.
            (false, _) => AsrLanguage::Unreported,
            (true, Some(code)) => AsrLanguage::Accepted(code.to_owned()),
            (true, None) => whisper_rs::get_lang_str(state.full_lang_id_from_state())
                .map_or(AsrLanguage::Unreported, |code| {
                    AsrLanguage::Detected(code.to_owned())
                }),
        };
        drop(state);
        let tokens = asm.finish();
        let text: String = tokens.iter().map(|t| t.text.as_str()).collect();
        Ok((
            AsrOutput {
                text: text.trim().to_owned(),
                tokens,
            },
            language,
        ))
    }

    fn accepts_hotwords(&self) -> bool {
        true
    }

    fn hotword_counts(&self) -> Option<HotwordCounts> {
        Some(self.prompt.counts())
    }

    fn hotword_indices(&self) -> Option<&[usize]> {
        Some(&self.prompt.indices)
    }

    fn set_hotwords(&mut self, terms: &[String]) -> Result<()> {
        let limit = prompt_limit(self.ctx.n_text_ctx());
        self.prompt.replace(terms, limit, |text| {
            // Every byte-level BPE token covers at least one byte.
            self.ctx
                .tokenize(text, text.len() + 1)
                .map_err(|e| failed("could not tokenize the hotword prompt", e))
        })
    }
}

/// Keep the counts tied to the exact prompt passed to FullParams. Commit
/// both halves together, even across a tokenizer failure or a reset.
#[derive(Default)]
struct HotwordPrompt {
    terms: Vec<String>,
    indices: Vec<usize>,
    tokens: Vec<WhisperTokenId>,
}

impl HotwordPrompt {
    fn counts(&self) -> HotwordCounts {
        HotwordCounts {
            received_terms: self.terms.len(),
            applied_terms: self.indices.len(),
            prompt_tokens: self.tokens.len(),
        }
    }

    fn replace(
        &mut self,
        terms: &[String],
        limit: usize,
        tokenize: impl Fn(&str) -> Result<Vec<WhisperTokenId>>,
    ) -> Result<()> {
        if terms == self.terms {
            return Ok(());
        }
        let (text, applied) = fit_prompt(terms, limit, |text| Ok(tokenize(text)?.len()))?;
        let tokens = if text.is_empty() {
            Vec::new()
        } else {
            tokenize(&text)?
        };
        if tokens.len() > limit {
            return Err(Error::Internal(format!(
                "hotword prompt has {} tokens, more than {limit}",
                tokens.len()
            )));
        }
        self.indices = if tokens.is_empty() {
            Vec::new()
        } else {
            applied
        };
        self.tokens = tokens;
        self.terms = terms.to_vec();
        Ok(())
    }
}

fn failed(what: &str, e: WhisperError) -> Error {
    Error::Inference(format!("whisper.cpp {what}: {e}"))
}

/// Whisper's code for a BCP 47 tag (its primary subtag: `pt-BR` → `pt`,
/// with whisper.cpp's spellings of [`LANGUAGE_ALIASES`]); `None` for
/// `und`/`auto` (detect), `Error::Unsupported` for a language Whisper does
/// not know.
pub fn whisper_language(tag: &str) -> Result<Option<&'static str>> {
    let primary = tag
        .split(['-', '_'])
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if primary.is_empty() || primary == "und" || primary == "auto" {
        return Ok(None);
    }
    let unsupported = || Error::Unsupported(format!("Whisper does not support language {tag:?}"));
    if !primary.bytes().all(|b| b.is_ascii_lowercase()) {
        return Err(unsupported());
    }
    let code = LANGUAGE_ALIASES
        .iter()
        .find(|(alias, _)| *alias == primary)
        .map_or(primary.as_str(), |(_, code)| code);
    whisper_rs::get_lang_id(code)
        .and_then(whisper_rs::get_lang_str)
        .map(Some)
        .ok_or_else(unsupported)
}

/// Valid BCP 47 primary subtags whisper.cpp spells differently.
const LANGUAGE_ALIASES: [(&str, &str); 6] = [
    ("nb", "no"),
    ("iw", "he"),
    ("in", "id"),
    ("ji", "yi"),
    ("jv", "jw"),
    ("fil", "tl"),
];

/// The codes of whisper.cpp's language table, which covers every model.
pub fn languages() -> impl Iterator<Item = &'static str> {
    (0..=whisper_rs::get_lang_max_id()).filter_map(whisper_rs::get_lang_str)
}

/// Whether a multilingual model with `n_vocab` tokens has one for `code`: a
/// language beyond its own would decode as another instruction.
fn in_vocabulary(code: &str, n_vocab: i32) -> bool {
    whisper_rs::get_lang_id(code).is_some_and(|id| id < n_vocab - 51_766)
}

/// The language to decode `tag` in; a tag Whisper does not know is detected
/// instead (with a warning) rather than failing the whole transcription.
fn language_or_detect(tag: &str) -> Option<&'static str> {
    whisper_language(tag).unwrap_or_else(|e| {
        tracing::warn!("{e}; detecting the language instead");
        None
    })
}

/// The longest prompt of hotwords that fits `max_tokens`: `terms` in order
/// (earlier ones win), trimmed, deduplicated case-insensitively and joined
/// with `, `; a term that does not fit is skipped and later, shorter ones are
/// still tried. `count` returns the token count of a candidate prompt.
pub(crate) fn fit_prompt(
    terms: &[String],
    max_tokens: usize,
    mut count: impl FnMut(&str) -> Result<usize>,
) -> Result<(String, Vec<usize>)> {
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut clean: Vec<&str> = Vec::with_capacity(terms.len());
    let mut indices = Vec::new();
    for (index, term) in terms.iter().enumerate() {
        let term = term.trim();
        if term.is_empty() || term.contains('\0') {
            continue;
        }
        if seen.insert(term.to_lowercase()) {
            clean.push(term);
            indices.push(index);
        }
    }
    if clean.is_empty() {
        return Ok((String::new(), indices));
    }
    // Binary search for the longest contiguous prefix that fits `max_tokens`
    // in O(log N) tokenizer calls instead of O(N), then scan remaining shorter
    // candidates until the token ceiling is reached.
    let mut lo = 0usize;
    let mut hi = clean.len();
    let mut best_tokens = 0usize;
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        let tokens = count(&clean[..mid].join(PROMPT_SEPARATOR))?;
        if tokens <= max_tokens {
            lo = mid;
            best_tokens = tokens;
        } else {
            hi = mid - 1;
        }
    }
    let mut applied = indices[..lo].to_vec();
    let mut prompt = clean[..lo].join(PROMPT_SEPARATOR);
    if lo >= clean.len() || best_tokens >= max_tokens {
        return Ok((prompt, applied));
    }
    // `clean[lo]` itself did not fit right after `clean[..lo]`; try later,
    // potentially shorter terms in order while headroom remains.
    for (&term, &index) in clean[lo + 1..].iter().zip(&indices[lo + 1..]) {
        let len = prompt.len();
        if !prompt.is_empty() {
            prompt.push_str(PROMPT_SEPARATOR);
        }
        prompt.push_str(term);
        let tokens = count(&prompt)?;
        if tokens > max_tokens {
            prompt.truncate(len);
        } else {
            applied.push(index);
            if tokens == max_tokens {
                break;
            }
        }
    }
    Ok((prompt, applied))
}

/// Whisper token times are centiseconds from the start of the input.
pub(crate) fn centis_to_s(cs: i64) -> f32 {
    cs as f32 / 100.0
}

/// Builds [`AsrToken`]s from whisper.cpp's byte-level BPE pieces. A piece can
/// end inside a multi-byte UTF-8 character (common in Portuguese: `ç`, `ã`),
/// so pieces are joined until the bytes form whole characters; the joined
/// token starts at its first piece and ends at its last. Starts are kept
/// monotonic and every time is clamped to the input.
pub(crate) struct TokenAssembler {
    tokens: Vec<AsrToken>,
    pending: Vec<u8>,
    pending_t0: i64,
    pending_t1: i64,
    last_start_cs: i64,
    duration_cs: i64,
}

impl TokenAssembler {
    pub(crate) fn new(samples_16k: usize) -> Self {
        Self {
            tokens: Vec::new(),
            pending: Vec::new(),
            pending_t0: 0,
            pending_t1: 0,
            last_start_cs: 0,
            duration_cs: i64::try_from(samples_16k).unwrap_or(i64::MAX) / SAMPLES_PER_CENTISECOND,
        }
    }

    /// Adds one piece with its whisper.cpp times (`-1` when unknown).
    pub(crate) fn push(&mut self, bytes: &[u8], t0_cs: i64, t1_cs: i64) {
        if bytes.is_empty() {
            return;
        }
        if self.pending.is_empty() {
            self.pending_t0 = t0_cs;
        }
        self.pending_t1 = t1_cs;
        self.pending.extend_from_slice(bytes);
        match std::str::from_utf8(&self.pending) {
            // An incomplete character at the end: wait for the next piece.
            Err(e) if e.error_len().is_none() => {}
            _ => self.flush(),
        }
    }

    fn flush(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        let text = String::from_utf8(std::mem::take(&mut self.pending))
            .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
        // An unknown (-1) or earlier start becomes the previous start.
        let start = self
            .pending_t0
            .clamp(self.last_start_cs, self.duration_cs.max(self.last_start_cs));
        let end = self.pending_t1.clamp(start, self.duration_cs.max(start));
        self.last_start_cs = start;
        self.tokens.push(AsrToken {
            inferred_start: start != self.pending_t0,
            inferred_end: end != self.pending_t1,
            text,
            start_s: centis_to_s(start),
            duration_s: (end > start).then(|| centis_to_s(end - start)),
        });
    }

    pub(crate) fn finish(mut self) -> Vec<AsrToken> {
        self.flush();
        self.tokens
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(terms: &[&str]) -> Vec<String> {
        terms.iter().map(|t| (*t).to_owned()).collect()
    }

    /// One token per comma-separated term's word, plus one per separator.
    fn fake_count(text: &str) -> Result<usize> {
        Ok(text.split_whitespace().count() + text.matches(',').count())
    }

    #[test]
    fn prompt_control_clears_terms_and_decoder_tokens_after_biasing() {
        let mut prompt = HotwordPrompt::default();
        for (terms, expected) in [
            (vec![], (0, 0, 0)),
            (words(&["ship", "today"]), (2, 1, 4)),
            (vec![], (0, 0, 0)),
            (words(&["oversized"]), (1, 0, 0)),
            (words(&["a, b", "A, B"]), (2, 1, 4)),
        ] {
            prompt
                .replace(&terms, 4, |text| Ok(vec![1; text.len()]))
                .unwrap();
            let counts = prompt.counts();
            assert_eq!(
                (
                    counts.received_terms,
                    counts.applied_terms,
                    counts.prompt_tokens
                ),
                expected
            );
        }
    }

    #[test]
    fn prompt_reserves_the_history_marker_before_applying_the_cap() {
        assert_eq!(prompt_limit(0), 0);
        assert_eq!(prompt_limit(127), 62);
        assert_eq!(prompt_limit(448), 223);
        assert_eq!(prompt_limit(450), 224);
        assert_eq!(prompt_limit(1024), 224);
    }

    #[test]
    fn prompt_keeps_terms_in_order_within_the_limit() {
        let terms = words(&["Ana Lima", "Bruno", "  ", "ana lima", "Kubernetes"]);
        // "Ana Lima, Bruno, Kubernetes" = 4 words + 2 commas.
        assert_eq!(
            fit_prompt(&terms, 6, fake_count).unwrap(),
            ("Ana Lima, Bruno, Kubernetes".into(), vec![0, 1, 4])
        );
        assert_eq!(
            fit_prompt(&terms, 4, fake_count).unwrap(),
            ("Ana Lima, Bruno".into(), vec![0, 1])
        );
        assert_eq!(
            fit_prompt(&terms, 1, fake_count).unwrap(),
            ("Bruno".into(), vec![1])
        );
        assert_eq!(
            fit_prompt(&terms, 0, fake_count).unwrap(),
            ("".into(), vec![])
        );
        assert_eq!(
            fit_prompt(&[], prompt_limit(448), fake_count).unwrap(),
            (String::new(), vec![])
        );
    }

    #[test]
    fn prompt_skips_a_term_that_does_not_fit_and_tries_later_ones() {
        let terms = words(&["Ana", "a very long product name here", "Bia", "nul\0term"]);
        assert_eq!(
            fit_prompt(&terms, 3, fake_count).unwrap(),
            ("Ana, Bia".into(), vec![0, 2])
        );
        // Never more than the limit, however many terms there are.
        let many: Vec<String> = (0..1_000).map(|i| format!("Term{i}")).collect();
        let (prompt, applied) = fit_prompt(&many, MAX_PROMPT_TOKENS, fake_count).unwrap();
        assert_eq!(applied.len(), 112);
        assert!(fake_count(&prompt).unwrap() <= MAX_PROMPT_TOKENS);
        assert!(prompt.starts_with("Term0, Term1,"));
    }

    #[test]
    fn prompt_counting_errors_propagate() {
        let err =
            fit_prompt(&words(&["x"]), 10, |_| Err(Error::Inference("boom".into()))).unwrap_err();
        assert_eq!(err.code(), "inference");
    }

    #[test]
    fn centiseconds_become_seconds() {
        assert_eq!(centis_to_s(0), 0.0);
        assert_eq!(centis_to_s(150), 1.5);
        assert_eq!(centis_to_s(2_999), 29.99);
    }

    #[test]
    fn tokens_carry_times_in_seconds() {
        // 3 s of input.
        let mut asm = TokenAssembler::new(48_000);
        asm.push(b" Hello", 10, 52);
        asm.push(b" world", 52, 52);
        let out = asm.finish();
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].text, " Hello");
        assert_eq!(out[0].start_s, 0.1);
        assert_eq!(out[0].duration_s, Some(0.42));
        assert_eq!(out[1].start_s, 0.52);
        assert_eq!(out[1].duration_s, None);
    }

    #[test]
    fn split_characters_are_joined() {
        // " ação" with "ç" and "ã" split across pieces, as byte-level BPE may.
        // " ação" = ' ' 'a' C3 A7 ('ç') C3 A3 ('ã') 'o'.
        let text = " ação".as_bytes();
        let mut asm = TokenAssembler::new(32_000);
        asm.push(&text[..2], 100, 110); // " a"
        asm.push(&text[2..3], 110, 120); // first byte of "ç"
        asm.push(&text[3..4], 120, 130); // completes "ç"
        asm.push(&text[4..], 130, 150); // "ão"
        let out = asm.finish();
        let texts: Vec<&str> = out.iter().map(|t| t.text.as_str()).collect();
        assert_eq!(texts, [" a", "ç", "ão"]);
        assert_eq!(out[1].start_s, 1.1);
        assert_eq!(out[1].duration_s, Some(0.2));
        // A piece completing one character and starting the next waits too.
        let mut asm = TokenAssembler::new(32_000);
        asm.push(&text[..3], 100, 110); // " a" + first byte of "ç"
        asm.push(&text[3..5], 110, 120); // rest of "ç" + first byte of "ã"
        asm.push(&text[5..], 120, 150); // rest of "ã" + "o"
        let out = asm.finish();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].text, " ação");
        assert_eq!(out[0].start_s, 1.0);
        assert_eq!(out[0].duration_s, Some(0.5));
        // A dangling partial character at the end is kept, replaced.
        let mut asm = TokenAssembler::new(16_000);
        asm.push(b" ok", 0, 10);
        asm.push(&"ã".as_bytes()[..1], 10, 20);
        let out = asm.finish();
        assert_eq!(out.len(), 2);
        assert_eq!(out[1].text, "\u{fffd}");
    }

    #[test]
    fn times_are_monotonic_and_inside_the_input() {
        // 1 s of input = 100 cs.
        let mut asm = TokenAssembler::new(16_000);
        asm.push(b" a", 50, 60);
        asm.push(b" b", 40, 45); // earlier than the previous start
        asm.push(b" c", -1, -1); // unknown
        asm.push(b" d", 90, 400); // ends past the input
        asm.push(b" e", 500, 600); // starts past the input
        let out = asm.finish();
        let starts: Vec<f32> = out.iter().map(|t| t.start_s).collect();
        assert_eq!(starts, [0.5, 0.5, 0.5, 0.9, 1.0]);
        assert_eq!(
            out.iter().map(|t| t.inferred_start).collect::<Vec<_>>(),
            [false, true, true, false, true]
        );
        assert_eq!(
            out.iter().map(|t| t.inferred_end).collect::<Vec<_>>(),
            [false, true, true, true, true]
        );
        assert_eq!(out[3].duration_s, Some(0.1));
        assert_eq!(out[4].duration_s, None);
    }

    #[test]
    fn language_tags_map_to_whisper_codes() {
        assert_eq!(whisper_language("pt-BR").unwrap(), Some("pt"));
        assert_eq!(whisper_language("EN").unwrap(), Some("en"));
        assert_eq!(whisper_language("de_CH").unwrap(), Some("de"));
        assert_eq!(whisper_language("und").unwrap(), None);
        assert_eq!(whisper_language("auto").unwrap(), None);
        assert_eq!(whisper_language("").unwrap(), None);
        assert_eq!(whisper_language("xx").unwrap_err().code(), "unsupported");
        assert_eq!(whisper_language("p\0t").unwrap_err().code(), "unsupported");
    }

    #[test]
    fn whisper_cpp_spellings_of_valid_tags() {
        assert_eq!(whisper_language("nb").unwrap(), Some("no"));
        assert_eq!(whisper_language("nb-NO").unwrap(), Some("no"));
        assert_eq!(whisper_language("iw").unwrap(), Some("he"));
        assert_eq!(whisper_language("iw_IL").unwrap(), Some("he"));
        assert_eq!(whisper_language("jv").unwrap(), Some("jw"));
        assert_eq!(whisper_language("fil").unwrap(), Some("tl"));
        assert_eq!(whisper_language("FIL-PH").unwrap(), Some("tl"));
        // Whisper's own codes still work.
        assert_eq!(whisper_language("no").unwrap(), Some("no"));
        assert_eq!(whisper_language("he").unwrap(), Some("he"));
    }

    #[test]
    fn unknown_tag_falls_back_to_detection() {
        assert_eq!(language_or_detect("xx"), None);
        assert_eq!(language_or_detect("p\0t"), None);
        assert_eq!(language_or_detect("nb-NO"), Some("no"));
        assert_eq!(language_or_detect("pt-BR"), Some("pt"));
        // whisper-small has 51,865 tokens, large-v3 one more: Cantonese.
        assert!(!in_vocabulary("yue", 51_865) && in_vocabulary("su", 51_865));
        assert!(in_vocabulary("yue", 51_866));
    }

    /// Real models (`#[ignore]`d): installed into `BROSCRIBE_DATA_DIR`, or a
    /// temporary folder, from `BROSCRIBE_MODEL_MIRROR` when set, else the
    /// network. Prints counts only, never text.
    mod real {
        use std::path::PathBuf;

        use super::*;
        use crate::pull::{PullOptions, pull};
        use crate::registry::Registry;
        use crate::sherpa::{SAMPLE_RATE, SherpaProvider, en_wav};
        use crate::store::ModelStore;

        const WHISPER: &str = "whisper-large-v3-turbo";
        const PARAKEET: &str = "parakeet-tdt-0.6b-v3";

        fn data_dir() -> PathBuf {
            std::env::var_os("BROSCRIBE_DATA_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| std::env::temp_dir().join("broscribe-model-tests"))
        }

        fn provider() -> SherpaProvider {
            let data_dir = data_dir();
            let registry = Registry::builtin().unwrap();
            let opts = PullOptions::from_env(false);
            let execution = crate::ExecutionContext::new(
                broscribe_platform_native::NativePlatform::process_tree_control(),
                broscribe_platform_native::NativePlatform::trust_store(),
            );
            for id in [WHISPER, PARAKEET] {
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

        fn check(out: &AsrOutput, duration: f32) {
            assert!(!out.text.is_empty());
            assert!(!out.tokens.is_empty());
            assert!(out.tokens.windows(2).all(|w| w[0].start_s <= w[1].start_s));
            assert!(
                out.tokens
                    .iter()
                    .all(|t| t.start_s >= 0.0 && t.start_s <= duration)
            );
            // Times are seconds, not centiseconds: the last token starts in
            // the second half of the clip.
            let last = out.tokens.last().unwrap().start_s;
            assert!(
                last >= duration / 2.0,
                "last token at {last} s of {duration} s"
            );
        }

        #[test]
        #[ignore = "needs downloaded models"]
        fn whisper_transcribes_the_test_wav() {
            let p = provider();
            let mut asr = p.load_whisper(WHISPER).unwrap();
            assert!(asr.accepts_hotwords());
            let audio = en_wav(&p);
            let duration = audio.len() as f32 / SAMPLE_RATE as f32;

            let (auto, language) = asr.transcribe_with_language(&audio, None).unwrap();
            assert_eq!(language, AsrLanguage::Detected("en".into()));
            eprintln!(
                "whisper: {} chars, {} tokens, {duration:.2} s",
                auto.text.len(),
                auto.tokens.len()
            );
            check(&auto, duration);
            let (forced, language) = asr.transcribe_with_language(&audio, Some("en")).unwrap();
            assert_eq!(language, AsrLanguage::Accepted("en".into()));
            check(&forced, duration);

            let many: Vec<String> = (0..500).map(|i| format!("Term{i}")).collect();
            asr.set_hotwords(&many).unwrap();
            let counts = asr.hotword_counts().unwrap();
            assert_eq!(counts.received_terms, many.len());
            assert!((1..many.len()).contains(&counts.applied_terms));
            assert!(!asr.prompt.tokens.is_empty());
            assert!(asr.prompt.tokens.len() <= 223);
            check(
                &asr.transcribe_with(&audio, Some("en-US")).unwrap(),
                duration,
            );
            asr.set_hotwords(&[]).unwrap();
            assert_eq!(asr.hotword_counts(), Some(HotwordCounts::default()));
            assert!(asr.transcribe(&[]).unwrap().tokens.is_empty());
        }

        #[test]
        #[ignore = "needs downloaded models"]
        fn whisper_large_v3_transcribes_sample_clip() {
            let data_dir = data_dir();
            let registry = Registry::builtin().unwrap();
            let entry = registry.get("whisper-large-v3").unwrap();
            let opts = PullOptions::from_env(false);
            let execution = crate::ExecutionContext::new(
                broscribe_platform_native::NativePlatform::process_tree_control(),
                broscribe_platform_native::NativePlatform::trust_store(),
            );
            pull(entry, &data_dir, &opts, &mut |_, _| {}, &execution).unwrap();
            assert_eq!(
                ModelStore::new(&data_dir).doctor(entry, true).unwrap(),
                crate::Health::Installed
            );

            let p = SherpaProvider::new(registry, &data_dir);
            let asr = crate::ModelProvider::load_asr(&p, "whisper-large-v3").unwrap();
            let audio = crate::sample_clip_5s_pcm16k();
            let out = asr.transcribe_with(&audio, Some("en")).unwrap();
            check(&out, audio.len() as f32 / SAMPLE_RATE as f32);
        }
    }
}
