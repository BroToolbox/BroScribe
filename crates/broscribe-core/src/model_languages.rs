//! Language-tag normalisation, FLEURS fit scoring and speech-model ranking,
//! shared by `broscribe-models` (CLI/pipeline registry) and `broscribe-app`
//! (Setup and Settings model catalog) so both always agree.

use std::collections::{BTreeMap, BTreeSet};

/// Published FLEURS language score (`1..=5`), `Unsupported` (`0` or excluded
/// language), or `Unmeasured` (when absent from published tables). Never
/// invents wildcard fallback scores.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LanguageSupport {
    Unsupported,
    Unmeasured,
    Score(u8),
}

/// Minimal view of a speech model entry needed to score and rank language fit.
pub trait LanguageProfile {
    fn model_id(&self) -> &str;
    fn download_bytes(&self) -> u64;
    fn languages(&self) -> &[String];
    fn language_scores(&self) -> &BTreeMap<String, u8>;
}

/// Normalises a BCP 47 tag to its lowercase primary subtag and maps legacy aliases.
pub fn normalize_lang_tag(tag: &str) -> String {
    let base = tag
        .trim()
        .split(['-', '_'])
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match base.as_str() {
        "nb" | "nn" => "no".into(),
        "fil" => "tl".into(),
        "iw" => "he".into(),
        "in" => "id".into(),
        "ji" => "yi".into(),
        "jw" => "jv".into(),
        _ => base,
    }
}

/// Deduplicates and normalises user language tags while preserving order.
pub fn dedup_normalized_langs(langs: &[String]) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for raw in langs {
        let norm = normalize_lang_tag(raw);
        if !norm.is_empty() && seen.insert(norm.clone()) {
            out.push(norm);
        }
    }
    out
}

/// Whether `lang` (BCP 47 tag, region-stripped) is supported by `languages` (`*`: any).
pub fn supports_language(languages: &[String], lang: &str) -> bool {
    let norm = normalize_lang_tag(lang);
    !norm.is_empty()
        && languages
            .iter()
            .any(|l| l == "*" || normalize_lang_tag(l) == norm)
}

/// Published FLEURS language score (`1..=5`), `Unsupported`, or `Unmeasured`.
pub fn language_score<T: LanguageProfile>(model: &T, lang: &str) -> LanguageSupport {
    let norm = normalize_lang_tag(lang);
    if norm.is_empty() {
        return LanguageSupport::Unmeasured;
    }
    if !supports_language(model.languages(), &norm) {
        return LanguageSupport::Unsupported;
    }
    match model.language_scores().get(&norm).copied() {
        Some(0) => LanguageSupport::Unsupported,
        Some(n) => LanguageSupport::Score(n),
        None => LanguageSupport::Unmeasured,
    }
}

/// Average fit score (`0.0..=5.0`) over deduplicated user languages that are
/// measured or known-unsupported, skipping `Unmeasured`. Returns `None` when
/// zero languages have a measured/unsupported result.
pub fn fit_score<T: LanguageProfile>(model: &T, langs: &[String]) -> Option<f32> {
    let mut sum = 0.0f32;
    let mut count = 0usize;
    for lang in dedup_normalized_langs(langs) {
        match language_score(model, &lang) {
            LanguageSupport::Score(n) => {
                sum += f32::from(n);
                count += 1;
            }
            LanguageSupport::Unsupported => {
                count += 1;
            }
            LanguageSupport::Unmeasured => {}
        }
    }
    (count > 0).then(|| sum / count as f32)
}

/// Whether `model` qualifies for the Recommended badge/filter: supports every
/// language in `langs` and achieves `fit_score >= 4.0`.
pub fn is_recommended<T: LanguageProfile>(model: &T, langs: &[String]) -> bool {
    let norm_langs = dedup_normalized_langs(langs);
    !norm_langs
        .iter()
        .any(|l| language_score(model, l) == LanguageSupport::Unsupported)
        && fit_score(model, &norm_langs).is_some_and(|score| score >= 4.0)
}

/// Ranks speech models for `langs`:
/// - Fewer unsupported user languages first (models supporting every language rank first).
/// - Then scored models (`fit_score = Some`) before unmeasured compatible models (`None`), higher score first.
/// - Then smaller download `download_bytes` -> `model_id` ascending.
pub fn rank_speech_models<'a, T: LanguageProfile>(
    models: &[&'a T],
    langs: &[String],
) -> Vec<&'a T> {
    let norm_langs = dedup_normalized_langs(langs);
    let unsupported_count = |m: &T| {
        norm_langs
            .iter()
            .filter(|l| language_score(m, l) == LanguageSupport::Unsupported)
            .count()
    };
    let mut ranked: Vec<(&'a T, usize, Option<f32>)> = models
        .iter()
        .copied()
        .map(|m| (m, unsupported_count(m), fit_score(m, &norm_langs)))
        .collect();
    ranked.sort_by(|(ma, ua, sa), (mb, ub, sb)| {
        ua.cmp(ub)
            .then_with(|| match (sa, sb) {
                (Some(a), Some(b)) => b.total_cmp(a),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => std::cmp::Ordering::Equal,
            })
            .then_with(|| ma.download_bytes().cmp(&mb.download_bytes()))
            .then_with(|| ma.model_id().cmp(mb.model_id()))
    });
    ranked.into_iter().map(|(m, _, _)| m).collect()
}
