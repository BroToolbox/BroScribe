//! Only explicitly approved text pairs. No meeting IDs, voice identities,
//! surrounding words or vocabulary for providers belong in this file.
use super::{DictationStore, MAX_TEXT_BYTES, open_regular, write_private};
use crate::{Error, Result, fsutil, names::is_whole_word};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::fs::OpenOptions;
use std::io::Read as _;
use unicode_normalization::char::is_combining_mark;

mod glossary;
pub use glossary::{GlossaryPreview, GlossaryRow, GlossaryStatus};

const FILE: &str = "spellings.json";
const MAX_PAIRS: usize = 256;
const MAX_FILE: u64 = 256 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Spelling {
    pub heard: String,
    pub written: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileContents {
    version: u32,
    pairs: Vec<Spelling>,
    /// Heard term → import ID. Remove ownership even if the same rule is
    /// added back later. Never keep deleted terms in an undo log.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    batches: BTreeMap<String, String>,
}

impl FileContents {
    fn schema_version(&self) -> u32 {
        if self.batches.is_empty() { 1 } else { 2 }
    }
}

#[derive(Serialize)]
pub struct SavedSpelling {
    #[serde(flatten)]
    pub pair: Spelling,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub batch: Option<String>,
}

fn part(c: char) -> bool {
    c.is_alphanumeric() || is_combining_mark(c)
}

// Only known separators can end a term. Unknown symbols stay attached so
// neither a correction to C++ nor a rule for C can change the other.
fn joins(text: &str, at: usize, c: char) -> bool {
    let left = &text[..at];
    let right = &text[at + c.len_utf8()..];
    match c {
        '\'' | '’' => left.ends_with(part) && right.starts_with(part),
        // Three dots before a word are an ellipsis. Keep both ends of
        // numeric ranges such as 1..5 and 5...7 attached to the dots.
        '.' if left.ends_with("..") && !left.ends_with("...") => {
            right.starts_with(char::is_numeric)
        }
        '.' if left.ends_with(char::is_numeric) && right.starts_with('.') => {
            right.trim_start_matches('.').starts_with(char::is_numeric)
        }
        // A leading point belongs to .NET or .5, a trailing one ends a sentence.
        '.' | '．' => right.starts_with(part),
        ',' | '，' | '٫' => right.starts_with(char::is_numeric),
        ':' => right.starts_with(part) || right.starts_with([':', '/', '\\']),
        _ => {
            !c.is_whitespace()
                && !"!?;…¿¡–—。！？、：；؟،؛।॥".contains(c)
                && !"()[]{}\"“”‘„‚«»‹›（）「」『』【】".contains(c)
        }
    }
}

fn whole(text: &str, start: usize, phrase: &str) -> bool {
    let end = start + phrase.len();
    text.get(start..)
        .is_some_and(|tail| tail.starts_with(phrase))
        && is_whole_word(text, &(start..end))
        && !text[..start]
            .char_indices()
            .next_back()
            .is_some_and(|(i, c)| joins(text, i, c))
        && !text[end..]
            .chars()
            .next()
            .is_some_and(|c| joins(text, end, c))
}

fn offsets<'a>(text: &'a str, phrase: &'a str) -> impl Iterator<Item = usize> + 'a {
    text.char_indices()
        .map(|(i, _)| i)
        .filter(move |&i| whole(text, i, phrase))
}

fn term(s: &str) -> bool {
    s.starts_with(char::is_alphanumeric)
        && s.ends_with(part)
        && s.chars().count() <= 64
        && s.split(' ').count() <= 4
        && !s.contains("  ")
        && s.chars().all(|c| part(c) || " -.'’".contains(c))
}

impl Spelling {
    fn valid(&self) -> bool {
        self.heard != self.written && term(&self.heard) && term(&self.written)
    }

    /// Keep a single short changed phrase, never guesses based on a speaker
    /// or profile. Strip shared context only at word boundaries.
    pub fn from_edit(before: &str, after: &str) -> Option<Self> {
        let mut start = 0;
        for ((i, a), b) in before.char_indices().zip(after.chars()) {
            if a != b {
                break;
            }
            if !part(a) && !joins(before, i, a) && !joins(after, i, b) {
                start = i + a.len_utf8();
            }
        }
        let (before, after) = (&before[start..], &after[start..]);
        let mut suffix = 0;
        for ((i, a), (j, b)) in before.char_indices().rev().zip(after.char_indices().rev()) {
            if a != b {
                break;
            }
            if !part(a) && !joins(before, i, a) && !joins(after, j, b) {
                suffix = before.len() - i;
            }
        }
        let pair = Self {
            heard: before[..before.len() - suffix].into(),
            written: after[..after.len() - suffix].into(),
        };
        // A number correction or pure insertion/deletion is a content edit.
        // The CLI can still explicitly approve a whole phrase expansion.
        let words = |s: &str| s.split(' ').all(|word| word.contains(char::is_alphabetic));
        if !pair.valid()
            || !words(&pair.heard)
            || !words(&pair.written)
            || pair
                .heard
                .chars()
                .filter(|c| c.is_numeric())
                .ne(pair.written.chars().filter(|c| c.is_numeric()))
            || offsets(&pair.written, &pair.heard).next().is_some()
            || offsets(&pair.heard, &pair.written).next().is_some()
        {
            return None;
        }
        Some(pair)
    }
}

impl DictationStore {
    /// An atomic profile snapshot, independent of Recent and its retention.
    pub fn spellings(&self) -> Result<Vec<Spelling>> {
        Ok(self.spelling_file()?.pairs)
    }

    pub fn saved_spellings(&self) -> Result<Vec<SavedSpelling>> {
        let mut data = self.spelling_file()?;
        Ok(data
            .pairs
            .into_iter()
            .map(|pair| SavedSpelling {
                batch: data.batches.remove(&pair.heard),
                pair,
            })
            .collect())
    }

    fn spelling_file(&self) -> Result<FileContents> {
        let empty = || FileContents {
            version: 1,
            pairs: Vec::new(),
            batches: BTreeMap::new(),
        };
        if !self.root_exists()? {
            return Ok(empty());
        }
        let path = self.root.join(FILE);
        let Some(file) = open_regular(&path, OpenOptions::new().read(true))? else {
            return Ok(empty());
        };
        let mut bytes = Vec::new();
        file.take(MAX_FILE + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| Error::io_at(&path, e))?;
        let invalid = || Error::Schema("Invalid local spelling list.".into());
        if bytes.len() as u64 > MAX_FILE {
            return Err(invalid());
        }
        let data: FileContents = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
        let mut seen = HashSet::new();
        if data.version != data.schema_version()
            || data.pairs.len() > MAX_PAIRS
            || !data
                .pairs
                .iter()
                .all(|p| p.valid() && seen.insert(&p.heard))
            || !data.batches.iter().all(|(term, id)| {
                seen.contains(term) && id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit())
            })
        {
            return Err(invalid());
        }
        Ok(data)
    }

    fn locked_spellings(&self) -> Result<(super::DictationLock, FileContents)> {
        let lock = self.lock()?;
        let data = self.spelling_file()?;
        // A crash mid-write may leave a private copy of a removed rule.
        self.delete_files(super::matching_files(&self.root, |name| {
            name.to_str()
                .and_then(fsutil::atomic_temp_target)
                .is_some_and(|(target, _)| target == FILE)
        })?)?;
        Ok((lock, data))
    }

    fn write_spellings(&self, mut data: FileContents) -> Result<()> {
        data.version = data.schema_version();
        let path = self.root.join(FILE);
        let bytes = fsutil::json_bytes(&path, &data)?;
        if data.pairs.len() > MAX_PAIRS || bytes.len() as u64 > MAX_FILE {
            return Err(Error::Service {
                code: "spelling_limit",
                message: "Remove a saved spelling before adding another.".into(),
            });
        }
        write_private(&path, &bytes)
    }

    /// Adding cannot overwrite a different correction. Removing checks both
    /// fields so an older screen cannot remove a newer rule for the same term.
    pub fn set_spelling(&self, pair: &Spelling, remember: bool) -> Result<bool> {
        if !pair.valid() {
            return Err(Error::InvalidInput(
                "Use two different short terms of up to four words and 64 characters each.".into(),
            ));
        }
        let (_lock, mut data) = self.locked_spellings()?;
        let pairs = &mut data.pairs;
        let index = pairs.iter().position(|p| p.heard == pair.heard);
        if index.is_some_and(|i| pairs[i] != *pair) {
            return Err(Error::Service {
                code: "spelling_conflict",
                message: "Another spelling is saved for this term. Review the saved list.".into(),
            });
        }
        match (index, remember) {
            (None, true) => pairs.push(pair.clone()),
            (Some(i), false) => {
                pairs.remove(i);
                data.batches.remove(&pair.heard);
            }
            _ => return Ok(false),
        }
        self.write_spellings(data)?;
        Ok(true)
    }

    /// Cleanup can remove fillers and format spacing. Match before it adds
    /// capitals so the approved spelling keeps its case even at sentence start.
    pub fn plain_text(&self, raw: &str, language: Option<&str>, cleanup: bool) -> String {
        let fallback = || {
            if cleanup {
                super::clean_dictation_text(raw, language)
            } else {
                raw.to_owned()
            }
        };
        if raw.len() > MAX_TEXT_BYTES {
            return fallback();
        }
        let pairs = self.spellings().unwrap_or_default();
        if pairs.is_empty() {
            return fallback();
        }
        let mut initials = Vec::new();
        let cleaned;
        let text = if cleanup {
            cleaned = super::clean_before_spelling(raw, language, Some(&mut initials));
            &cleaned[..]
        } else {
            raw
        };
        let mut capitals = initials.into_iter().peekable();
        let mut out = String::with_capacity(text.len());
        let mut copied = 0;
        let matcher = Matcher::new(&pairs);
        // Include the tail so the final unmatched sentence gets the same treatment.
        for (start, end, written) in
            matcher
                .matches(text)
                .chain(std::iter::once((text.len(), text.len(), "")))
        {
            while let Some(i) = capitals.next_if(|&i| i < start) {
                if i < copied {
                    continue;
                }
                out.push_str(&text[copied..i]);
                let c = text[i..].chars().next().expect("marked word initial");
                out.extend(c.to_uppercase());
                copied = i + c.len_utf8();
            }
            out.push_str(&text[copied..start]);
            out.push_str(written);
            if out.len() > MAX_TEXT_BYTES {
                return fallback();
            }
            copied = end;
        }
        out
    }
}

pub(super) struct Matcher<'a>(Vec<(&'a Spelling, Vec<usize>)>);

impl<'a> Matcher<'a> {
    pub(super) fn new(pairs: &'a [Spelling]) -> Self {
        let mut terms: Vec<_> = pairs
            .iter()
            .map(|pair| (pair, offsets(&pair.written, &pair.heard).collect()))
            .collect();
        terms.sort_by_key(|(pair, _)| std::cmp::Reverse(pair.heard.len()));
        Self(terms)
    }

    pub(super) fn matches<'b>(
        &'b self,
        text: &'b str,
    ) -> impl Iterator<Item = (usize, usize, &'a str)> + 'b {
        let mut copied = 0;
        text.char_indices().filter_map(move |(start, c)| {
            if start < copied || !c.is_alphanumeric() || text[..start].ends_with(part) {
                return None;
            }
            let (pair, _) = self.0.iter().find(|(pair, places)| {
                whole(text, start, &pair.heard)
                    // Skip only this expansion, never other rules inside it.
                    && !places.iter().any(|&offset| {
                        start.checked_sub(offset).is_some_and(|i| whole(text, i, &pair.written))
                    })
            })?;
            copied = start + pair.heard.len();
            Some((start, copied, pair.written.as_str()))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair(heard: &str, written: &str) -> Spelling {
        Spelling {
            heard: heard.into(),
            written: written.into(),
        }
    }

    #[test]
    fn short_edit_leaves_context_out_and_never_approves_itself() {
        for before in [
            "Use bro scribe, please.",
            "¿bro scribe funciona?",
            "¡bro scribe!",
            "„bro scribe“",
            "So...bro scribe",
            "...bro scribe",
        ] {
            let after = before.replace("bro scribe", "BroScribe");
            let p = pair("bro scribe", "BroScribe");
            assert_eq!(Spelling::from_edit(before, &after), Some(p.clone()));
            let terms = [p];
            let (start, end, written) = Matcher::new(&terms).matches(before).next().unwrap();
            assert_eq!([&before[..start], written, &before[end..]].concat(), after);
        }
        assert_eq!(
            Spelling::from_edit("logo café.", "logo Café."),
            Some(pair("café", "Café"))
        );
        assert!(Spelling::from_edit("no change", "no change").is_none());
        assert!(Spelling::from_edit("just a line", "a whole paragraph with more words").is_none());
        assert!(Spelling::from_edit("one.", "one!").is_none());
        for (before, after) in [
            ("can't", "won't"),
            ("we’re", "we’ve"),
            ("red-one", "red-two"),
            ("Node.js", "Node.JS"),
        ] {
            assert_eq!(
                Spelling::from_edit(&format!("Try {before}."), &format!("Try {after}.")),
                Some(pair(before, after))
            );
        }
        for (before, after) in [
            ("1.5 million", "1.6 million"),
            ("1,5", "1,6"),
            ("5", "6"),
            ("10:30", "10:45"),
            ("a/b", "a/c"),
            ("v1.2", "v1.3"),
            ("red‑one", "red‑two"),
            ("red‐one", "red‐two"),
            ("R&D team", "R&B team"),
            ("C# now", "F# now"),
            ("C++ now", "D++ now"),
            ("$5k", "$5m"),
            ("Use .net", "Use .NET"),
            ("std::fmt", "core::fmt"),
            ("Use the app", "Use the great app"),
        ] {
            assert!(Spelling::from_edit(before, after).is_none());
            assert!(Spelling::from_edit(after, before).is_none());
        }
    }

    #[test]
    fn expansions_do_not_hide_independent_rules_or_touch_fragments() {
        let pairs = [
            pair("York", "New York"),
            pair("New", "NEW"),
            pair("Project", "Project Alpha"),
            pair("Alpha", "ALPHA"),
            pair("5", "6"),
            pair("can't", "won't"),
            pair("re", "ve"),
        ];
        let changes: Vec<_> = Matcher::new(&pairs)
            .matches("New York. Project Alpha. 1.5 2,5 -.5 .5 ,5 1..5 5..7 1...5 5...7 5 I can't I can we're re")
            .map(|(_, _, word)| word)
            .collect();
        assert_eq!(changes, ["NEW", "ALPHA", "6", "won't", "ve"]);
        let terms = [
            pair("C", "F"),
            pair("D", "B"),
            pair("one", "two"),
            pair("net", "NET"),
            pair("std", "core"),
            pair("https", "http"),
        ];
        let changes: Vec<_> = Matcher::new(&terms)
            .matches("C++ C# R&D red‑one red‐one .net std::one https://one ‘one’ (D) C: C.")
            .map(|(_, _, word)| word)
            .collect();
        assert_eq!(changes, ["two", "B", "F", "F"]);
    }

    #[test]
    fn longest_exact_spelling_once_without_damaging_other_words_or_expanding_past_limit() {
        let dir = tempfile::tempdir().unwrap();
        let store = DictationStore::new(dir.path());
        for p in [
            pair("bro", "Bro"),
            pair("bro scribe", "BroScribe"),
            pair("BroScribe", "Editor"),
            pair("café", "Café"),
            pair("cafe", "Shop"),
            pair("A", "A B"),
        ] {
            assert!(store.set_spelling(&p, true).unwrap());
        }
        let text = store.plain_text(
            "bro scribe, bro! BroScribe café cafe CafÉ cafeína cafe\u{301} A B A.",
            None,
            false,
        );
        assert_eq!(
            text,
            "BroScribe, Bro! Editor Café Shop CafÉ cafeína cafe\u{301} A B A B."
        );
        let large = "A ".repeat(MAX_TEXT_BYTES / 2);
        assert_eq!(store.plain_text(&large, None, false), large);
        store
            .set_spelling(&pair("eye phone", "iPhone"), true)
            .unwrap();
        assert_eq!(
            store.plain_text(
                "bro scribe. eye phone\nuh, hello. Bro scribe.",
                Some("en"),
                true
            ),
            "BroScribe. iPhone\nHello. Bro scribe."
        );
    }

    #[test]
    fn stale_removal_and_unknown_file_versions_leave_the_saved_list_intact() {
        let dir = tempfile::tempdir().unwrap();
        let store = DictationStore::new(dir.path());
        assert!(store.spellings().unwrap().is_empty() && !store.root.exists());
        let p = pair("heard", "Written");
        let other = pair("heard", "Other");
        assert!(store.set_spelling(&p, true).unwrap());
        assert!(!store.set_spelling(&p, true).unwrap());
        assert!(store.set_spelling(&other, true).is_err());
        assert!(store.set_spelling(&p, false).unwrap());
        assert!(store.set_spelling(&other, true).unwrap());
        assert!(store.set_spelling(&p, false).is_err());
        assert_eq!(store.spellings().unwrap(), vec![other]);
        let path = store.root.join(FILE);
        let future = br#"{"version":2,"pairs":[]}"#;
        std::fs::write(&path, future).unwrap();
        assert!(store.set_spelling(&p, true).is_err());
        assert_eq!(std::fs::read(path).unwrap(), future);
    }
}
