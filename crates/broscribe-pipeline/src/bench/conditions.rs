//! Candidate-only recognition controls. The decoder sees the same samples as
//! production. Its evidence is observed in the worker, never inferred from WER.

use broscribe_core::{Error, Result, schema::LanguageSpan};
use broscribe_models::adapters::HotwordCounts;
use broscribe_models::{Asr, AsrLanguage, AsrOutput};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Language {
    #[default]
    Preserve,
    En,
    Auto,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Vocabulary {
    /// Historical unsuffixed candidates inherit the meeting's terms.
    #[default]
    Saved,
    Empty,
    Approved,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Conditions {
    pub language: Language,
    pub vocabulary: Vocabulary,
}

impl Conditions {
    pub(super) fn parse(spec: &str) -> Result<(&str, Self)> {
        let Some((model, options)) = spec.trim().split_once('@') else {
            return Ok((spec.trim(), Self::default()));
        };
        let invalid = || {
            Error::InvalidInput(
                "bench candidate suffix must be @<preserve|en|auto>:<empty|approved>".into(),
            )
        };
        let (lang, words) = options.split_once(':').ok_or_else(invalid)?;
        let language = match lang {
            "preserve" => Language::Preserve,
            "en" => Language::En,
            "auto" => Language::Auto,
            _ => return Err(invalid()),
        };
        let vocabulary = match words {
            "empty" => Vocabulary::Empty,
            "approved" => Vocabulary::Approved,
            _ => return Err(invalid()),
        };
        Ok((
            model.trim(),
            Self {
                language,
                vocabulary,
            },
        ))
    }

    pub(super) fn spans(
        self,
        saved: &[LanguageSpan],
        start: f64,
        duration: f64,
    ) -> Vec<LanguageSpan> {
        match self.language {
            Language::Preserve => saved
                .iter()
                .filter(|l| l.to_s > start && l.from_s < start + duration)
                .map(|l| LanguageSpan {
                    lang: l.lang.clone(),
                    from_s: (l.from_s - start).max(0.0),
                    to_s: (l.to_s - start).min(duration),
                })
                .collect(),
            Language::En => vec![LanguageSpan {
                lang: "en".into(),
                from_s: 0.0,
                to_s: duration,
            }],
            Language::Auto => vec![],
        }
    }

    pub(super) fn configure(
        self,
        asr: &mut dyn Asr,
        approved: &[String],
        saved: impl FnOnce() -> Result<Vec<String>>,
    ) -> Result<PromptCounts> {
        let terms = match self.vocabulary {
            Vocabulary::Saved if asr.accepts_hotwords() => saved()?,
            Vocabulary::Approved => approved.to_vec(),
            _ => Vec::new(),
        };
        if self.vocabulary == Vocabulary::Approved && terms.is_empty() {
            return Err(Error::InvalidInput("approved vocabulary is empty".into()));
        }
        // Explicit control always clears the previous prompt, including any
        // terms derived from participants, the meeting and the library.
        asr.set_hotwords(&terms)?;
        let counts = asr.hotword_counts();
        let verified = match self.vocabulary {
            Vocabulary::Empty => {
                counts.map_or(!asr.accepts_hotwords(), |c| c == HotwordCounts::default())
            }
            Vocabulary::Approved => {
                asr.accepts_hotwords()
                    && counts.is_some_and(|c| {
                        c.received_terms == terms.len()
                            && c.applied_terms == terms.len()
                            && c.prompt_tokens > 0
                    })
            }
            Vocabulary::Saved => false,
        };
        Ok(PromptCounts {
            requested_terms: terms.len(),
            received_terms: counts.map(|c| c.received_terms),
            applied_terms: counts.map(|c| c.applied_terms),
            discarded_terms: counts.and_then(|c| c.received_terms.checked_sub(c.applied_terms)),
            prompt_tokens: counts.map(|c| c.prompt_tokens),
            verified,
        })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptCounts {
    pub requested_terms: usize,
    pub received_terms: Option<usize>,
    pub applied_terms: Option<usize>,
    pub discarded_terms: Option<usize>,
    pub prompt_tokens: Option<usize>,
    pub verified: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LanguageCounts {
    /// Calls that reached text decoding, including empty results.
    pub regions: usize,
    /// Calls that stopped before text decoding. Excluded from all other counts.
    #[serde(default)]
    pub skipped: usize,
    pub requested: usize,
    pub accepted: usize,
    pub accepted_en: usize,
    pub detected: usize,
    pub unreported: usize,
}

/// Only Whisper and transcribe.cpp have per-call language decisions. Keep
/// sherpa's native batching (which ignores hints) and report it as such.
struct ObservedAsr {
    inner: Box<dyn Asr + Send>,
    native_batch: bool,
    observations: Arc<Mutex<Observations>>,
}

#[derive(Default)]
pub(super) struct Observations {
    pub language: LanguageCounts,
}

impl Observations {
    fn observe(&mut self, hint: Option<&str>, decision: AsrLanguage) {
        match decision {
            AsrLanguage::Skipped => {
                self.language.skipped += 1;
                return;
            }
            AsrLanguage::Accepted(code) => {
                self.language.accepted += 1;
                self.language.accepted_en += usize::from(code == "en");
            }
            AsrLanguage::Detected(_) => self.language.detected += 1,
            AsrLanguage::Unreported => self.language.unreported += 1,
        }
        self.language.regions += 1;
        self.language.requested += usize::from(hint.is_some());
    }
}

pub(super) fn observe(
    inner: Box<dyn Asr + Send>,
    native_batch: bool,
    observations: Arc<Mutex<Observations>>,
) -> Box<dyn Asr + Send> {
    Box::new(ObservedAsr {
        inner,
        native_batch,
        observations,
    })
}

// Keep saved span boundaries, but automatic language tags request
// detection, just like a region outside any span.
fn requested_language(hint: Option<&str>) -> Option<&str> {
    hint.filter(|tag| {
        let primary = tag.split(['-', '_']).next().unwrap_or_default().trim();
        !primary.eq_ignore_ascii_case("auto") && !primary.eq_ignore_ascii_case("und")
    })
}

impl Asr for ObservedAsr {
    fn transcribe(&self, audio: &[f32]) -> Result<AsrOutput> {
        self.transcribe_with(audio, None)
    }
    fn transcribe_with(&self, audio: &[f32], hint: Option<&str>) -> Result<AsrOutput> {
        let hint = requested_language(hint);
        let (out, decision) = self.inner.transcribe_with_language(audio, hint)?;
        self.observations.lock().unwrap().observe(hint, decision);
        Ok(out)
    }
    fn transcribe_batch(
        &self,
        items: &[(&[f32], Option<&str>)],
        done: &mut dyn FnMut(usize),
    ) -> Result<Vec<AsrOutput>> {
        if self.native_batch {
            let outputs = self.inner.transcribe_batch(items, done)?;
            let mut observed = self.observations.lock().unwrap();
            for (samples, hint) in items {
                // Sherpa creates streams only for nonempty batch items.
                let decision = if samples.is_empty() {
                    AsrLanguage::Skipped
                } else {
                    AsrLanguage::Unreported
                };
                observed.observe(requested_language(*hint), decision);
            }
            return Ok(outputs);
        }
        items
            .iter()
            .map(|&(samples, hint)| {
                let out = self.transcribe_with(samples, hint)?;
                done(samples.len());
                Ok(out)
            })
            .collect()
    }
    fn retain_word_timing_provenance(&self) -> bool {
        true
    }
    fn accepts_hotwords(&self) -> bool {
        self.inner.accepts_hotwords()
    }
    fn hotword_counts(&self) -> Option<HotwordCounts> {
        self.inner.hotword_counts()
    }
    fn set_hotwords(&mut self, terms: &[String]) -> Result<()> {
        self.inner.set_hotwords(terms)
    }
}
