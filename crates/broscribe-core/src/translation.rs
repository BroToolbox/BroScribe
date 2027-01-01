//! Read-only transcript translations (design §8.4a): the target-language
//! tag, the fingerprint that ties a translation to the transcript it read,
//! and the per-segment lookup that reports which lines are still current.
//!
//! A translation never changes `Meeting::segments`. It is stored in
//! `Meeting::translations` under the normalized BCP-47 tag and is cleared by
//! reprocessing.

use std::collections::{HashMap, HashSet};

use crate::schema::{Meeting, Segment, TranscriptTranslation, TranslatedSegment, sha256_hex};
use crate::{Error, Result};

/// Longest accepted tag, in characters (RFC 5646 recommends supporting 35).
const MAX_TAG_LEN: usize = 35;
/// Most subtags of a tag.
const MAX_SUBTAGS: usize = 8;

/// The normalized form of a BCP-47 language tag: `language[-Script][-REGION]`
/// followed by lowercase variants. Case is canonicalized (`PT-br` is
/// `pt-BR`). Private-use (`x-…`) and extension subtags are not accepted: a
/// target language must name a language a provider can write. A tag that
/// does not parse is `invalid_input`; a leading hyphen never gets this far,
/// so the tag is safe as a command-line value.
pub fn normalize_lang(tag: &str) -> Result<String> {
    let invalid = || {
        Error::InvalidInput(
            "the target language must be a BCP-47 tag such as `pt-BR`, `es` or `zh-Hant`".into(),
        )
    };
    let tag = tag.trim();
    if tag.is_empty() || tag.chars().count() > MAX_TAG_LEN || !tag.is_ascii() {
        return Err(invalid());
    }
    let subtags: Vec<&str> = tag.split('-').collect();
    if subtags.len() > MAX_SUBTAGS {
        return Err(invalid());
    }
    let alpha = |s: &str| s.bytes().all(|b| b.is_ascii_alphabetic());
    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    let alnum = |s: &str| s.bytes().all(|b| b.is_ascii_alphanumeric());
    let mut out = String::with_capacity(tag.len());
    let mut rest = subtags.iter().copied().peekable();
    let language = rest.next().ok_or_else(invalid)?;
    if !(2..=3).contains(&language.len()) || !alpha(language) {
        return Err(invalid());
    }
    out.push_str(&language.to_ascii_lowercase());
    if let Some(script) = rest.next_if(|s| s.len() == 4 && alpha(s)) {
        out.push('-');
        out.push_str(&script[..1].to_ascii_uppercase());
        out.push_str(&script[1..].to_ascii_lowercase());
    }
    if let Some(region) =
        rest.next_if(|s| (s.len() == 2 && alpha(s)) || (s.len() == 3 && digits(s)))
    {
        out.push('-');
        out.push_str(&region.to_ascii_uppercase());
    }
    let mut seen_variants = HashSet::new();
    for variant in rest {
        let digit_led = variant.len() == 4 && variant.as_bytes()[0].is_ascii_digit();
        if !alnum(variant) || !((5..=8).contains(&variant.len()) || digit_led) {
            return Err(invalid());
        }
        let lower = variant.to_ascii_lowercase();
        if !seen_variants.insert(lower.clone()) {
            return Err(invalid());
        }
        out.push('-');
        out.push_str(&lower);
    }
    Ok(out)
}

/// What a translation read: every segment's ID, track, exact times and text,
/// in ID order. Anything that changes the text sent to a provider (a line
/// edit, a split, reprocessing) changes it; notes, bookmarks and speaker
/// naming do not, since none of them is translated.
pub fn source_fingerprint(meeting: &Meeting) -> String {
    use sha2::{Digest as _, Sha256};

    let mut order: Vec<&Segment> = meeting.segments.iter().collect();
    order.sort_by_key(|s| s.id);
    let mut hasher = Sha256::new();
    for s in order {
        let id = s.id.to_string();
        for field in [
            id.as_bytes(),
            s.track.as_bytes(),
            &s.start.to_bits().to_be_bytes(),
            &s.end.to_bits().to_be_bytes(),
            s.text.as_bytes(),
        ] {
            hasher.update((field.len() as u64).to_be_bytes());
            hasher.update(field);
        }
    }
    crate::schema::hex(&hasher.finalize())
}

/// Finds the translated text of live segments, only where the segment is
/// exactly the one that was translated.
#[derive(Debug)]
pub struct Lookup<'a> {
    // A duplicated saved ID is ambiguous even if one of its rows matches.
    by_id: HashMap<u32, Option<&'a TranslatedSegment>>,
}

impl<'a> Lookup<'a> {
    pub fn new(translation: &'a TranscriptTranslation) -> Self {
        let mut by_id = HashMap::with_capacity(translation.segments.len());
        for t in &translation.segments {
            by_id
                .entry(t.segment_id)
                .and_modify(|t| *t = None)
                .or_insert(Some(t));
        }
        Self { by_id }
    }

    /// The nonblank translation of `segment`, or `None` when it has none or the
    /// segment changed since (ID, track, times or text differ).
    pub fn text(&self, segment: &Segment) -> Option<&'a str> {
        match self.line(segment) {
            Line::Current(text) => Some(text),
            _ => None,
        }
    }

    fn line(&self, segment: &Segment) -> Line<'a> {
        if segment.text.trim().is_empty() {
            return Line::Blank;
        }
        match self.by_id.get(&segment.id) {
            None => Line::Missing,
            Some(Some(t)) if t.text.trim().is_empty() => Line::Missing,
            Some(Some(t))
                if t.track == segment.track
                    && t.start.to_bits() == segment.start.to_bits()
                    && t.end.to_bits() == segment.end.to_bits()
                    && t.source_text_sha256 == sha256_hex(segment.text.as_bytes()) =>
            {
                Line::Current(&t.text)
            }
            _ => Line::Stale,
        }
    }
}

/// How a stored translation reads for one live segment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Line<'a> {
    /// Translated, and the segment is exactly the one that was.
    Current(&'a str),
    /// The segment was edited, split, retimed or its ID is ambiguous.
    Stale,
    /// No translated words were saved for this segment.
    Missing,
    /// Nothing to translate (blank text).
    Blank,
}

impl Line<'_> {
    /// Both conditions need a translation and count toward `stale_segments`.
    pub fn needs_translation(self) -> bool {
        matches!(self, Self::Stale | Self::Missing)
    }
}

/// One meeting's stored translation into one language, read for display
/// (`transcript --translation`, MCP `get_transcript`).
#[derive(Debug)]
pub struct View<'a> {
    pub translation: &'a TranscriptTranslation,
    lookup: Lookup<'a>,
    segments: &'a [Segment],
    /// None for shared IDs: a caller cannot say which segment it means.
    by_id: HashMap<u32, Option<&'a Segment>>,
}

impl<'a> View<'a> {
    /// The translation of `meeting` into `lang` (any casing of the tag);
    /// `invalid_input` for a bad tag, `not_found` when it has none.
    pub fn new(meeting: &'a Meeting, lang: &str) -> Result<Self> {
        let lang = normalize_lang(lang)?;
        let translation = meeting.translations.get(&lang).ok_or_else(|| {
            Error::NotFound(format!(
                "translation of {} into {lang} (run `broscribe transcript translate {} --to {lang}`)",
                meeting.id, meeting.id
            ))
        })?;
        let mut by_id = HashMap::with_capacity(meeting.segments.len());
        for segment in &meeting.segments {
            by_id
                .entry(segment.id)
                .and_modify(|s| *s = None)
                .or_insert(Some(segment));
        }
        Ok(Self {
            translation,
            lookup: Lookup::new(translation),
            segments: &meeting.segments,
            by_id,
        })
    }

    pub fn line(&self, segment_id: u32) -> Line<'a> {
        let Some(Some(segment)) = self.by_id.get(&segment_id) else {
            return Line::Stale;
        };
        self.lookup.line(segment)
    }

    /// How many lines have no current translation: changed since, translated
    /// to nothing, or not told apart by their ID.
    pub fn stale_lines(&self) -> usize {
        self.segments
            .iter()
            .filter(|s| !s.text.trim().is_empty() && self.line(s.id).needs_translation())
            .count()
    }

    /// The reading's header: the language, who translated and when, and how
    /// many of `shown` segment IDs are no longer current.
    pub fn header(&self, shown: impl IntoIterator<Item = u32>) -> serde_json::Value {
        let t = self.translation;
        serde_json::json!({
            "lang": t.target_lang,
            "provider": t.provider,
            "model": t.model,
            "translated_at": t.translated_at,
            "stale_segments": shown
                .into_iter()
                .filter(|&id| self.line(id).needs_translation())
                .count(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::{Meeting, Source};

    fn segment(id: u32, text: &str) -> Segment {
        let start = f64::from(id);
        Segment::new(id, "mic", None, start, start + 1.0, text)
    }

    fn meeting(segments: Vec<Segment>) -> Meeting {
        let mut m = Meeting::new(
            crate::MeetingId::parse("m-0000a1").unwrap(),
            Source::Import,
            crate::schema::now(),
        );
        m.segments = segments;
        m
    }

    #[test]
    fn tags_are_normalized_and_bad_ones_refused() {
        for (given, want) in [
            ("pt-br", "pt-BR"),
            ("PT-BR", "pt-BR"),
            ("es", "es"),
            (" ZH-hant ", "zh-Hant"),
            ("zh-hANT-tw", "zh-Hant-TW"),
            ("es-419", "es-419"),
            ("de-DE-1996", "de-DE-1996"),
            ("sl-rozaj-biske", "sl-rozaj-biske"),
        ] {
            assert_eq!(normalize_lang(given).unwrap(), want, "{given}");
        }
        for bad in [
            "",
            "  ",
            "-pt",
            "--to",
            "-h",
            "p",
            "portuguese",
            "pt_BR",
            "pt-",
            "pt--BR",
            "pt-B",
            "en-x-private",
            "en-a-ext",
            "pt-BR-1",
            "de-1996-1996",
            "sl-rozaj-ROZAJ",
            "日本語",
            "a-b-c-d-e-f-g-h-i-j",
        ] {
            let e = normalize_lang(bad);
            assert!(matches!(e, Err(Error::InvalidInput(_))), "{bad:?} -> {e:?}");
        }
    }

    #[test]
    fn fingerprint_tracks_segment_text_and_times_only() {
        let a = meeting(vec![segment(1, "hello"), segment(2, "world")]);
        // Byte-for-byte compatible with the original buffered encoding.
        let mut ref_bytes = Vec::new();
        for s in &a.segments {
            let id = s.id.to_string();
            for field in [
                id.as_bytes(),
                s.track.as_bytes(),
                &s.start.to_bits().to_be_bytes(),
                &s.end.to_bits().to_be_bytes(),
                s.text.as_bytes(),
            ] {
                ref_bytes.extend_from_slice(&(field.len() as u64).to_be_bytes());
                ref_bytes.extend_from_slice(field);
            }
        }
        assert_eq!(source_fingerprint(&a), sha256_hex(&ref_bytes));
        let mut reordered = a.clone();
        reordered.segments.reverse();
        assert_eq!(source_fingerprint(&a), source_fingerprint(&reordered));
        let mut edited = a.clone();
        edited.segments[1].text = "worlds".into();
        assert_ne!(source_fingerprint(&a), source_fingerprint(&edited));
        let mut moved = a.clone();
        moved.segments[0].end += 0.5;
        assert_ne!(source_fingerprint(&a), source_fingerprint(&moved));
        let mut noted = a.clone();
        noted.title = Some("renamed".into());
        assert_eq!(source_fingerprint(&a), source_fingerprint(&noted));
        // Length-prefixed fields: moving text between fields changes it.
        let b = meeting(vec![segment(1, "hello world")]);
        assert_ne!(source_fingerprint(&a), source_fingerprint(&b));
    }

    fn spanish_translation(m: &Meeting) -> TranscriptTranslation {
        TranscriptTranslation {
            target_lang: "es".into(),
            provider: "fake".into(),
            destination: None,
            model: None,
            translated_at: crate::schema::now(),
            source_fingerprint: source_fingerprint(m),
            segments: m
                .segments
                .iter()
                .filter(|s| !s.text.trim().is_empty())
                .map(|s| TranslatedSegment {
                    segment_id: s.id,
                    track: s.track.clone(),
                    start: s.start,
                    end: s.end,
                    source_text_sha256: sha256_hex(s.text.as_bytes()),
                    text: format!("es:{}", s.text),
                })
                .collect(),
        }
    }

    #[test]
    fn lookup_reports_only_unchanged_segments() {
        let m = meeting(vec![segment(1, "hello"), segment(2, "world")]);
        let translation = spanish_translation(&m);
        let lookup = Lookup::new(&translation);
        assert_eq!(lookup.text(&m.segments[0]), Some("es:hello"));
        let mut edited = m.segments[1].clone();
        edited.text = "planet".into();
        assert_eq!(lookup.text(&edited), None);
        assert_eq!(lookup.text(&segment(3, "new")), None);
        let mut retimed = m.segments[0].clone();
        retimed.start += 0.1;
        assert_eq!(lookup.text(&retimed), None);
    }

    #[test]
    fn view_reports_current_stale_and_blank_lines() {
        let mut m = meeting(vec![
            segment(1, "hello"),
            segment(2, "world"),
            segment(3, " "),
        ]);
        let translation = spanish_translation(&m);
        m.translations.insert("es".into(), translation);
        m.segments[1].text = "planet".into();
        assert_eq!(View::new(&m, "pt").unwrap_err().code(), "not_found");
        assert_eq!(View::new(&m, "-x").unwrap_err().code(), "invalid_input");
        let view = View::new(&m, "ES").unwrap();
        assert_eq!(view.line(1), Line::Current("es:hello"));
        assert_eq!(view.line(2), Line::Stale);
        assert_eq!(view.line(3), Line::Blank);
        assert_eq!(view.line(9), Line::Stale);
        assert_eq!(view.header([1, 2, 3])["stale_segments"], 1);
        assert_eq!(view.stale_lines(), 1);
        m.translations.get_mut("es").unwrap().segments[0].text = "  ".into();
        let view = View::new(&m, "es").unwrap();
        assert_eq!(view.line(1), Line::Missing);
        assert_eq!(view.header([1, 2, 3])["stale_segments"], 2);
        assert_eq!(view.stale_lines(), 2);
        m.translations.get_mut("es").unwrap().segments[0].text = "es:hello".into();
        // A damaged file: a blank line that shares a translated line's ID.
        m.segments.push(segment(1, " "));
        assert_eq!(View::new(&m, "es").unwrap().stale_lines(), 2);
        // Even when the last segment matches the saved translation, neither
        // occurrence can be translated by ID.
        m.segments.pop();
        m.segments.insert(0, segment(1, "another line"));
        let view = View::new(&m, "es").unwrap();
        assert_eq!(view.line(1), Line::Stale);
        assert_eq!(view.header([1, 1, 2, 3])["stale_segments"], 3);
        assert_eq!(view.stale_lines(), 3);
    }

    #[test]
    fn translation_pairs_follow_ids_and_ignore_speaker_changes() {
        let mut m = meeting(vec![
            segment(1, "first"),
            segment(2, "second"),
            segment(3, "third"),
        ]);
        let mut saved = spanish_translation(&m);
        saved.segments.remove(1);
        saved.segments.reverse();
        saved.segments.push(saved.segments[1].clone());
        m.translations.insert("es".into(), saved);
        m.segments[2].speaker = Some(crate::SpeakerId::new(1).unwrap());
        let view = View::new(&m, "es").unwrap();
        assert_eq!(view.line(1), Line::Stale);
        assert_eq!(view.line(2), Line::Missing);
        assert_eq!(view.line(3), Line::Current("es:third"));
        assert_eq!(view.header([1, 2, 3])["stale_segments"], 2);
    }
}
