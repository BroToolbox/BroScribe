//! Person-name policy shared by caption matching, forget tombstones and every
//! writer of a person's name or alias: one validation, one normalisation.

use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};

use crate::{Error, Result};

/// Longest person name or alias accepted, in characters.
pub const NAME_MAX_CHARS: usize = 200;

/// Characters a displayed name never carries: C0/C1 controls, line and
/// paragraph separators, and bidirectional embedding, override and isolate
/// controls (they could reorder the text around a name in Markdown, the
/// terminal or the app).
pub fn is_name_control(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{2028}' | '\u{2029}' | '\u{200E}' | '\u{200F}' | '\u{061C}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2066}'..='\u{2069}'
        )
}

/// Whether `s` is the bare e-mail address of a person typed by the user: one
/// `@` between two non-empty sides, with no space or angle bracket.
pub fn is_email(s: &str) -> bool {
    let Some((local, domain)) = s.split_once('@') else {
        return false;
    };
    !local.is_empty()
        && !domain.is_empty()
        && !domain.contains('@')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
        && !s.contains(|c: char| c.is_whitespace() || c == '<' || c == '>')
}

/// A person name or alias as the user (or a reader) supplied it, trimmed:
/// non-empty, one line without [`is_name_control`] characters, at most
/// [`NAME_MAX_CHARS`] characters. Returns the trimmed slice of `name`
/// (callers own it only when storing); `invalid_input` otherwise. The name
/// is never rewritten silently.
pub fn validate_name(name: &str) -> Result<&str> {
    let name = name.trim();
    if name.is_empty() {
        return Err(Error::InvalidInput("empty name".into()));
    }
    if name.chars().any(is_name_control) {
        return Err(Error::InvalidInput(
            "a name is one line of text without control characters".into(),
        ));
    }
    if name.chars().count() > NAME_MAX_CHARS {
        return Err(Error::InvalidInput(format!(
            "a name has at most {NAME_MAX_CHARS} characters"
        )));
    }
    Ok(name)
}

/// Optional single-line person text field (`company` or `role`), trimmed:
/// empty becomes `None`; rejects [`is_name_control`] characters and values
/// over [`NAME_MAX_CHARS`].
pub fn validate_optional_person_field(field: &str, value: Option<&str>) -> Result<Option<String>> {
    let Some(raw) = value else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.chars().any(is_name_control) {
        return Err(Error::InvalidInput(format!(
            "{field} must be one line of text without control characters"
        )));
    }
    if trimmed.chars().count() > NAME_MAX_CHARS {
        return Err(Error::InvalidInput(format!(
            "{field} has at most {NAME_MAX_CHARS} characters"
        )));
    }
    Ok(Some(trimmed.to_owned()))
}

/// Longest UI-observed speaker display name accepted after cleaning.
pub const UI_NAME_MAX_CHARS: usize = 80;

/// Trailing bracketed role tokens stripped from meeting-app UI labels
/// (case- and accent-folded, multi-language).
const TRAILING_ROLE_WORDS: &[&str] = &[
    "guest",
    "external",
    "host",
    "co-host",
    "cohost",
    "presenter",
    "organizer",
    "organiser",
    "moderator",
    "admin",
    "administrator",
    "me",
    "you",
    "self",
    "unverified",
    "convidado",
    "convidada",
    "externo",
    "externa",
    "anfitriao",
    "anfitria",
    "apresentador",
    "apresentadora",
    "organizador",
    "organizadora",
    "voce",
    "eu",
    "invitado",
    "invitada",
    "anfitrion",
    "presentador",
    "hote",
    "invite",
    "externe",
    "gast",
    "extern",
    "moderatorin",
    "ospite",
    "esterno",
];

/// Trailing bracketed pronoun markers stripped from UI labels.
const PRONOUN_TOKENS: &[&str] = &[
    "he", "him", "his", "she", "her", "hers", "they", "them", "theirs", "ze", "zir", "ele", "dele",
    "ela", "dela", "elu", "delu", "el", "ella", "elle", "il", "lui", "er", "ihn", "sie", "ihr",
];

/// Generic placeholder / device display names that must never name a speaker.
const GENERIC_SPEAKER_NAMES: &[&str] = &[
    "guest",
    "external",
    "user",
    "unknown",
    "anonymous",
    "host",
    "co-host",
    "cohost",
    "presenter",
    "organizer",
    "organiser",
    "moderator",
    "participant",
    "attendee",
    "meeting",
    "admin",
    "iphone",
    "ipad",
    "android",
    "phone",
    "mobile",
    "caller",
    "conference",
    "conference room",
    "meeting room",
    "room",
    "convidado",
    "convidada",
    "usuario",
    "desconhecido",
    "participante",
    "telefone",
    "celular",
    "sala",
    "invitado",
    "gast",
];

fn is_ui_invisible(c: char) -> bool {
    is_name_control(c)
        || matches!(
            c,
            '\u{00AD}' | '\u{200B}'..='\u{200D}' | '\u{2060}' | '\u{FEFF}'
        )
}

fn is_role_or_pronoun_tag(inner: &str) -> bool {
    let folded = fold_search_text(inner);
    let trimmed = folded.trim();
    if trimmed.is_empty() {
        return true;
    }
    if TRAILING_ROLE_WORDS.contains(&trimmed) {
        return true;
    }
    // Multi-word role tags like "external guest" or "meeting host".
    let words: Vec<&str> = trimmed
        .split(|c: char| !c.is_alphanumeric() && c != '-')
        .filter(|w| !w.is_empty())
        .collect();
    if !words.is_empty()
        && words
            .iter()
            .all(|w| TRAILING_ROLE_WORDS.contains(w) || *w == "meeting" || *w == "call")
    {
        return true;
    }
    // Pronoun lists such as "he/him", "she/her/hers", "they / them", "ele/dele".
    if trimmed.contains('/') {
        let parts: Vec<&str> = trimmed
            .split('/')
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .collect();
        if parts.len() >= 2 && parts.iter().all(|p| PRONOUN_TOKENS.contains(p)) {
            return true;
        }
    }
    false
}

/// Self-identity role markers that indicate the local user when appearing in
/// trailing brackets (e.g. `"Ana Silva (You)"`, `"Marco (Eu)"`).
const SELF_ROLE_WORDS: &[&str] = &[
    "me", "you", "self", "voce", "eu", "tu", "yo", "vous", "moi", "du", "ich",
];

/// Teams can append this marker outside the bracketed roles.
fn strip_unverified(text: &str) -> &str {
    let text = text.trim_end();
    match text.rsplit_once(char::is_whitespace) {
        Some((name, "Unverified" | "unverified")) => name.trim_end(),
        _ => text,
    }
}

/// Returns true if `raw` carries an explicit trailing bracketed self marker
/// such as `(You)`, `(Me)`, `(Você)`, `(Eu)` before role stripping removes it.
pub fn has_self_tag(raw: &str) -> bool {
    let mut text: String = raw
        .nfkc()
        .map(|c| {
            if is_ui_invisible(c) || c == '\u{00A0}' {
                ' '
            } else {
                c
            }
        })
        .collect();
    for _ in 0..3 {
        let trimmed = strip_unverified(&text);
        let pair = if trimmed.ends_with(')') {
            Some('(')
        } else if trimmed.ends_with(']') {
            Some('[')
        } else {
            None
        };
        let Some(open) = pair else { break };
        let Some(open_idx) = trimmed.rfind(open) else {
            break;
        };
        let inner = &trimmed[open_idx + open.len_utf8()..trimmed.len() - 1];
        let folded = fold_search_text(inner);
        let tag = folded.trim();
        if SELF_ROLE_WORDS.contains(&tag) {
            return true;
        }
        if !is_role_or_pronoun_tag(inner) {
            break;
        }
        text = trimmed[..open_idx].trim_end().to_owned();
    }
    false
}

/// Strips up to `max_strips` trailing `(...)` or `[...]` role/pronoun tags.
fn strip_trailing_role_brackets(mut text: String, max_strips: usize) -> String {
    for _ in 0..max_strips {
        let trimmed = strip_unverified(&text);
        let pair = if trimmed.ends_with(')') {
            Some(('(', ')'))
        } else if trimmed.ends_with(']') {
            Some(('[', ']'))
        } else {
            None
        };
        let Some((open, _close)) = pair else { break };
        let Some(open_idx) = trimmed.rfind(open) else {
            break;
        };
        let inner = &trimmed[open_idx + open.len_utf8()..trimmed.len() - 1];
        if !is_role_or_pronoun_tag(inner) {
            break;
        }
        text = trimmed[..open_idx].trim_end().to_owned();
    }
    text
}

/// Whether `name` is a generic placeholder or device label (e.g. "iPhone",
/// "Guest", "User", "Conference Room") that must never auto-name a speaker.
pub fn is_generic_speaker_name(name: &str) -> bool {
    let folded = fold_search_text(name);
    let collapsed = folded.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return true;
    }
    if GENERIC_SPEAKER_NAMES.contains(&collapsed.as_str()) {
        return true;
    }
    // Numbered placeholders such as "Guest 1", "User 2", "iPhone 15", "Caller 3".
    let parts: Vec<&str> = collapsed.split_whitespace().collect();
    parts.len() == 2
        && parts[1].chars().all(|c| c.is_ascii_digit())
        && matches!(
            parts[0],
            "guest"
                | "user"
                | "caller"
                | "participant"
                | "speaker"
                | "iphone"
                | "ipad"
                | "phone"
                | "room"
                | "convidado"
                | "usuario"
                | "participante"
        )
}

/// Cleans a display name observed from a meeting app's UI (tiles, active
/// speaker indicator, OCR): NFKC-normalizes, removes invisible/bidi controls,
/// strips up to three trailing role/pronoun brackets, collapses whitespace,
/// and rejects empty, overlong (> [`UI_NAME_MAX_CHARS`]), letterless or
/// generic placeholder names.
pub fn clean_ui_speaker_name(raw: &str) -> Option<String> {
    let nfkc: String = raw
        .nfkc()
        .map(|c| {
            if is_ui_invisible(c) || c == '\u{00A0}' {
                ' '
            } else {
                c
            }
        })
        .collect();
    let stripped = strip_trailing_role_brackets(nfkc, 3);
    let name = strip_unverified(&stripped)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if name.is_empty()
        || name.chars().count() > UI_NAME_MAX_CHARS
        || !name.chars().any(char::is_alphabetic)
        || is_generic_speaker_name(&name)
    {
        return None;
    }
    Some(name)
}

/// Strips trailing `(Guest)`/`(External)` markers, reorders "Last, First",
/// treats [`is_name_control`] characters as spaces and collapses whitespace;
/// case and accents are kept for display.
pub fn normalize_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| if is_name_control(c) { ' ' } else { c })
        .collect();
    let mut name = cleaned.trim().to_owned();
    loop {
        let lower = name.to_lowercase();
        let suffix = ["(guest)", "(external)"]
            .into_iter()
            .find(|s| lower.ends_with(s));
        let Some(suffix) = suffix else { break };
        name.truncate(name.len() - suffix.len());
        name = name.trim().to_owned();
    }
    if let Some((last, first)) = name.split_once(',') {
        name = format!("{} {}", first.trim(), last.trim());
    }
    name.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// [`normalize_name`] without accents, lowercased: the key two spellings of
/// one name compare equal under.
pub fn folded_name(name: &str) -> String {
    fold_search_text(&normalize_name(name))
}

/// Fold case and accents in free text without changing punctuation or spacing.
pub fn fold_search_text(text: &str) -> String {
    if text.is_ascii() {
        return text.to_ascii_lowercase();
    }
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch.is_ascii() {
            out.push(ch.to_ascii_lowercase());
        } else {
            out.extend(fold_character(ch));
        }
    }
    out
}

fn fold_character(ch: char) -> impl Iterator<Item = char> {
    std::iter::once(ch)
        .nfkd()
        .filter(|c| !is_combining_mark(*c))
        .flat_map(char::to_lowercase)
}

/// Match a folded query and return byte ranges in the original text.
pub fn folded_match_ranges(text: &str, query: &str) -> Vec<std::ops::Range<usize>> {
    if query.is_empty() {
        return Vec::new();
    }
    if text.is_ascii() {
        if !query.is_ascii() {
            return Vec::new();
        }
        let folded = text.to_ascii_lowercase();
        let mut ranges = Vec::new();
        let mut cursor = 0usize;
        while let Some(offset) = folded[cursor..].find(query) {
            let match_start = cursor + offset;
            let match_end = match_start + query.len();
            ranges.push(match_start..match_end);
            cursor = match_end;
        }
        return ranges;
    }
    let mut folded = String::with_capacity(text.len());
    let mut offsets: Vec<(usize, usize)> = Vec::with_capacity(text.len());
    for (start, ch) in text.char_indices() {
        let end = start + ch.len_utf8();
        let previous_len = folded.len();
        if ch.is_ascii() {
            folded.push(ch.to_ascii_lowercase());
        } else {
            folded.extend(fold_character(ch));
        }
        let added = folded.len() - previous_len;
        if added == 0 {
            for (_, previous_end) in offsets.iter_mut().rev() {
                if *previous_end != start {
                    break;
                }
                *previous_end = end;
            }
        } else {
            offsets.extend(std::iter::repeat_n((start, end), added));
        }
    }
    let mut ranges: Vec<std::ops::Range<usize>> = Vec::new();
    for (start, matched) in folded.match_indices(query) {
        let range = offsets[start].0..offsets[start + matched.len() - 1].1;
        if let Some(last) = ranges.last_mut()
            && range.start < last.end
        {
            last.end = last.end.max(range.end);
        } else {
            ranges.push(range);
        }
    }
    ranges
}

/// What a name in `text` can start and end with: each run of letters and
/// digits, with the accents that follow, and each other visible character.
pub fn name_parts(text: &str) -> Vec<std::ops::Range<usize>> {
    let mut parts: Vec<std::ops::Range<usize>> = Vec::new();
    for (at, c) in text.char_indices() {
        let end = at + c.len_utf8();
        let letter = c.is_alphanumeric() || is_combining_mark(c);
        match parts.last_mut() {
            Some(part) if letter && part.end == at && is_word(&text[part.clone()]) => {
                part.end = end;
            }
            _ if !c.is_whitespace() => parts.push(at..end),
            _ => {}
        }
    }
    parts
}

fn is_word(part: &str) -> bool {
    part.starts_with(char::is_alphanumeric)
}

/// A name by its letters and digits alone, folded: "Bea-Invented" and "Bea
/// Invented" have the same one.
pub fn run_key(name: &str) -> String {
    let words: Vec<&str> = (name_parts(name).into_iter())
        .map(|part| &name[part])
        .filter(|part| is_word(part))
        .collect();
    fold_search_text(&words.join(" "))
}

/// Whether `range` of `text` is not part of a longer word. As in Search, a
/// word ends at anything but a letter or digit, so "Ana's" holds "Ana".
pub fn is_whole_word(text: &str, range: &std::ops::Range<usize>) -> bool {
    let in_word = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || is_combining_mark(c));
    let (before, after) = (&text[..range.start], &text[range.end..]);
    let found = &text[range.clone()];
    // "don't" is no use of "Don".
    let negation = after
        .strip_prefix(['\'', '’'])
        .is_some_and(|rest| rest.starts_with(['t', 'T']));
    !negation
        && !(in_word(before.chars().next_back()) && in_word(found.chars().next()))
        && !(in_word(found.chars().next_back()) && in_word(after.chars().next()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_fold_and_strip_without_partial_matching() {
        assert_eq!(
            normalize_name("  Solís, Dária (Guest) (External) "),
            "Dária Solís"
        );
        assert_eq!(folded_name("Solís, Dária (External)"), "daria solis");
        assert_ne!(folded_name("Dária"), folded_name("Dária Solís"));
    }

    #[test]
    fn whole_words_end_at_punctuation_but_not_at_accents() {
        let whole = |text: &str, word: &str| {
            let range = folded_match_ranges(text, word).remove(0);
            is_whole_word(text, &range)
        };
        for text in ["Don's plan", "(don)", "l'Don"] {
            assert!(whole(text, "don"), "{text}");
        }
        for text in ["donut", "Gordon", "don\u{303}a", "don't", "DON’T"] {
            assert!(!whole(text, "don"), "{text}");
        }
        assert!(whole("in C++.", "c++"));
        assert!(!whole("cafe\u{301}s", "cafe"));
    }

    #[test]
    fn controls_never_survive_normalisation() {
        assert_eq!(
            normalize_name("Ana\u{0}\u{1b}[31mExample"),
            "Ana [31mExample"
        );
        assert_eq!(
            normalize_name("Ana\u{202E}Example\nSmith"),
            "Ana Example Smith"
        );
        assert_eq!(folded_name("Ána\u{2066}Example"), "ana example");
    }

    #[test]
    fn validation_refuses_controls_empty_and_long_names_without_rewriting() {
        assert_eq!(validate_name("  Ana Example ").unwrap(), "Ana Example");
        for bad in [
            "",
            "   ",
            "Ana\nExample",
            "Ana\u{7}",
            "Ana\u{202E}elpmaxE",
            "Ana\u{2028}Example",
        ] {
            let err = validate_name(bad).unwrap_err();
            assert_eq!(err.code(), "invalid_input", "{bad:?}");
        }
        assert!(validate_name(&"a".repeat(NAME_MAX_CHARS)).is_ok());
        assert!(validate_name(&"a".repeat(NAME_MAX_CHARS + 1)).is_err());
        // Accents, apostrophes and Markdown-significant characters are names'
        // business; escaping them is the renderer's (`render`, `export`).
        assert_eq!(validate_name("D'Ária *Solís*").unwrap(), "D'Ária *Solís*");
    }

    #[test]
    fn ui_speaker_name_cleaning_strips_roles_pronouns_and_rejects_generics() {
        assert_eq!(
            clean_ui_speaker_name("  Ａｎａ\u{200B} Silva (she/her) [External] (Host) "),
            Some("Ana Silva".into())
        );
        assert_eq!(
            clean_ui_speaker_name("Marco\u{00A0}Costa (Convidado) (ele/dele)"),
            Some("Marco Costa".into())
        );
        assert_eq!(
            clean_ui_speaker_name("Daria Solis Unverified"),
            Some("Daria Solis".into())
        );
        // Preserves non-role parentheticals (e.g. company/team name).
        assert_eq!(
            clean_ui_speaker_name("Niko Lind (Design)"),
            Some("Niko Lind (Design)".into())
        );
        assert!(has_self_tag("Ana Silva (You)"));
        assert!(has_self_tag("Ana Silva (You) Unverified"));
        assert_eq!(
            clean_ui_speaker_name("Ana Silva (You) Unverified"),
            Some("Ana Silva".into())
        );
        assert!(has_self_tag("Ana Silva (Você) [Host]"));
        assert!(!has_self_tag("Ana Silva (Host)"));
        assert!(!has_self_tag("Ana Silva (Design)"));
        for rejected in [
            "",
            "   ",
            "12345",
            "iPhone",
            "iPhone 15",
            "Guest",
            "Guest 2",
            "Guest (External) Unverified",
            "Guest unverified [Host]",
            "Convidado",
            "User",
            "Conference Room",
            "Unknown",
            &"a".repeat(UI_NAME_MAX_CHARS + 1),
        ] {
            assert_eq!(clean_ui_speaker_name(rejected), None, "{rejected:?}");
        }
    }
}
