//! A local comparison for a single authorized presentation. The input
//! comes from ordinary dictation, before any use of visual terms.

use super::{ContextReader, Live, MAX_TEXT_BYTES, Preview, Purpose, SessionId};
use std::ops::Range;

/// The host must bind both versions to the same shortcut and provide
/// independent speech evidence. A nonempty recognizer result isn't proof.
pub struct DictationSample<'a> {
    pub session: &'a SessionId,
    pub speech_confirmed: bool,
    pub literal: bool,
    pub recognized: &'a str,
    pub processed: &'a str,
}

/// Borrowed diff for local review in this update only. No replacement is
/// applied. The proposed spelling remains visual data even after review.
pub struct SpellingChange<'a> {
    pub prefix: &'a str,
    pub before: &'a str,
    pub after: &'a str,
    pub suffix: &'a str,
}

/// Clear any previous diff on every update. Only Pending needs a wake
/// from take_dictation_update. Inactive ends this review.
pub enum SpellingPreview<'a> {
    Inactive,
    Pending,
    NoChange,
    Change(SpellingChange<'a>),
}

impl ContextReader {
    /// An alternative to preview for this frame, with the same checks.
    pub fn preview_spelling<'a>(
        &'a mut self,
        live: Live<'_>,
        sample: DictationSample<'a>,
    ) -> SpellingPreview<'a> {
        let Some(grant) = self.take_authorized(live) else {
            return SpellingPreview::Inactive;
        };
        // A late sample cannot start or consume a different review's check.
        if grant.scope.purpose != Purpose::Dictation || &grant.scope.session != sample.session {
            self.active = Some(grant);
            return SpellingPreview::Inactive;
        }
        let change = match self.present(grant) {
            Preview::Inactive | Preview::Ready(..) => return SpellingPreview::Inactive,
            Preview::Pending => return SpellingPreview::Pending,
            Preview::Empty => None,
            Preview::Terms(_, terms) if sample.speech_confirmed && !sample.literal => {
                compare(terms, sample.recognized, sample.processed)
            }
            Preview::Terms(..) => None,
        };
        if !sample.session.active() {
            return SpellingPreview::Inactive;
        }
        change.map_or(SpellingPreview::NoChange, SpellingPreview::Change)
    }
}

fn compare<'a>(
    terms: &'a [String],
    recognized: &str,
    processed: &'a str,
) -> Option<SpellingChange<'a>> {
    if recognized.len() > MAX_TEXT_BYTES || processed.len() > MAX_TEXT_BYTES {
        return None;
    }
    let mut found = None;
    for term in terms {
        // Two initials can be everyday words, e.g. Portuguese "e a".
        if term.len() < 3 {
            continue;
        }
        let spoken = spoken_form(term);
        let mut raw = matches(recognized, term, &spoken);
        let Some(source) = raw.next() else { continue };
        let mut output = matches(processed, term, &spoken);
        let Some(at) = output.next() else { continue };
        let before = &processed[at.clone()];
        // A joined name can itself be another visible spelling.
        if terms.iter().any(|other| other == before)
            || !recognized[source].eq_ignore_ascii_case(before)
        {
            continue;
        }
        // Never pick an occurrence or spelling by screen order.
        if found.is_some()
            || raw.next().is_some()
            || output.next().is_some()
            || terms
                .iter()
                .any(|other| other != term && other.eq_ignore_ascii_case(term))
        {
            return None;
        }
        found = Some(SpellingChange {
            prefix: &processed[..at.start],
            before,
            after: term,
            suffix: &processed[at.end..],
        });
    }
    found
}

// The term extractor has already restricted these to ASCII identifiers.
// Keep digits exact. Allow "Open API", "DEV 27", or spelled-out initials.
fn spoken_form(term: &str) -> String {
    // Keep the hyphen for short project keys. "de 10" is ordinary prose.
    if term.split_once('-').is_some_and(|(key, _)| key.len() == 2) {
        return term.to_owned();
    }
    let initials = super::terms::acronym(term);
    let mut out = String::new();
    let mut lower = false;
    for c in term.chars() {
        if matches!(c, '-' | '_') {
            if !out.ends_with(' ') {
                out.push(' ');
            }
        } else {
            if !out.is_empty() && (initials || lower && c.is_ascii_uppercase()) {
                out.push(' ');
            }
            out.push(c);
        }
        lower = c.is_ascii_lowercase();
    }
    out
}

// Compare complete tokens only. Punctuation inside a phrase, paths,
// addresses, code operators and non-ASCII neighbours stay attached.
fn matches<'a>(
    text: &'a str,
    term: &'a str,
    spoken: &'a str,
) -> impl Iterator<Item = Range<usize>> + 'a {
    let parts = spoken.split(' ').count();
    // Headings and code comments such as TODO are also uppercase.
    // Only the spaced form counts as evidence for initials.
    let allow_joined = !super::terms::acronym(term);
    let name = spoken.split_once(' ').filter(|(head, tail)| {
        head.len() >= 3
            && tail.len() >= 5
            && tail.bytes().all(|c| c.is_ascii_alphabetic())
            && tail.bytes().any(|c| c.is_ascii_lowercase())
    });
    // At most six initials. Decline longer multi-part field names.
    let mut starts = [0; 6];
    let mut count = 0;
    let mut offset = 0;
    text.split_inclusive(char::is_whitespace)
        .filter_map(move |chunk| {
            offset += chunk.len();
            let token = chunk.trim_end();
            if token.is_empty() {
                return None;
            }
            let start = offset - chunk.trim_start_matches(['(', '[', '"', '“', '«']).len();
            let end = offset - chunk.len()
                + token
                    .trim_end_matches(['.', ',', '!', '?', ';', ':', ')', ']', '"', '”', '»'])
                    .len();
            starts.rotate_right(1);
            starts[0] = start;
            count += 1;
            let word = text.get(start..end)?;
            if allow_joined && word.eq_ignore_ascii_case(term) {
                return Some(start..end);
            }
            // A recognizer can join the two components with a vowel
            // ("broescribe"). Keep both components otherwise exact.
            if let Some((head, tail)) = name
                && word.len() == head.len() + 1 + tail.len()
                && let Some((first, rest)) = word.split_at_checked(head.len())
                && first.eq_ignore_ascii_case(head)
                && let Some((vowel, last)) = rest.as_bytes().split_first()
                && b"aeiouAEIOU".contains(vowel)
                && last.eq_ignore_ascii_case(tail.as_bytes())
            {
                return Some(start..end);
            }
            if count < parts || parts > starts.len() {
                return None;
            }
            let start = starts[parts - 1];
            let phrase = text.get(start..end)?;
            (phrase.eq_ignore_ascii_case(spoken)
                || name.is_some_and(|(head, tail)| extra_vowels(phrase, head, tail)))
            .then_some(start..end)
        })
}

// A recognizer can add vowels to a borrowed name ("bro escraibe").
// Require an exact first component and every original letter in order.
// No approximate matching for initials, numbers or custom field names.
fn extra_vowels(phrase: &str, head: &str, tail: &str) -> bool {
    let Some((first, rest)) = phrase.split_once(' ') else {
        return false;
    };
    if !(tail.len() + 1..=tail.len() + 2).contains(&rest.len()) || !first.eq_ignore_ascii_case(head)
    {
        return false;
    }
    let mut expected = tail.bytes().peekable();
    for c in rest.bytes() {
        if expected.next_if(|b| b.eq_ignore_ascii_case(&c)).is_none() && !b"aeiouAEIOU".contains(&c)
        {
            return false;
        }
    }
    expected.next().is_none()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::visual_context::terms::extract;

    #[test]
    fn compares_an_unchanged_spoken_span_in_the_final_text() {
        let terms = extract("Use BroScribe in DEV-27 with OpenAPI and GPUI. Account_Name__c");
        let diff = compare(
            &terms,
            "teste o bro escraibe",
            "Já testei o “Bro escraibe”.",
        )
        .unwrap();
        assert_eq!(
            (diff.prefix, diff.before, diff.after, diff.suffix),
            ("Já testei o “", "Bro escraibe", "BroScribe", "”.")
        );
        for (spoken, written) in [
            ("bro scribe", "BroScribe"),
            ("broescribe", "BroScribe"),
            ("dev 27", "DEV-27"),
            ("open api", "OpenAPI"),
            ("g p u i", "GPUI"),
            ("account name c", "Account_Name__c"),
        ] {
            let change = compare(&terms, spoken, spoken).unwrap();
            assert_eq!((change.before, change.after), (spoken, written));
        }
    }

    #[test]
    fn no_insertions_ambiguous_edits_or_matches_inside_other_tokens() {
        let terms = extract("BroScribe DEV-27 DE-10 TODO EA");
        for (recognized, processed) in [
            ("", "bro scribe"),
            ("hello", "hello bro scribe"),
            ("bro scribe", "hello"),
            ("bro scribe", "BroScribe."),
            ("bro scribe", "bro escraibe"),
            ("bro scribe bro scribe", "bro scribe"),
            ("bro scribe", "bro scribe, bro scribe"),
            ("dev 27 bro scribe", "DEV 27 Bro Scribe"),
        ] {
            assert!(compare(&terms, recognized, processed).is_none());
        }
        for word in [
            "o dia todo",
            "a Ana e a equipe",
            "bro scribes",
            "bro, scribe",
            "bro describe",
            "broxscribe",
            "broescribes",
            "broéscribe",
            "mais de 10 pessoas",
            "bro scribe's",
            "bro scribe\u{301}",
            "https://broscribe.test",
            "a@broscribe",
            "dev 270",
            "dev 27.1",
            "dev 28",
        ] {
            assert!(compare(&terms, word, word).is_none(), "{word}");
        }
        assert!(compare(&extract("BroScribe BroEscribe"), "BroEscribe", "BroEscribe").is_none());
        for word in ["bro scribe", "BroScribe", "broScribe"] {
            assert!(
                compare(&extract("BroScribe broScribe"), word, word).is_none(),
                "{word}"
            );
        }
    }
}
