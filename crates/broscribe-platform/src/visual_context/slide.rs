//! Short, tentative excerpts from a meeting selection. Only compare what
//! the panel will show. Changes to other text (e.g. a footer clock) are
//! not evidence of a new slide.

use super::terms;
use std::time::Duration;

/// One run of matching observations in a single grant. Positions are
/// approximate recording times, not exact slide boundaries.
pub struct Slide {
    pub cues: SlideCues,
    pub first_seen: Duration,
    pub last_seen: Duration,
    /// True only at the first approved presentation of a changed result.
    pub changed: bool,
}

/// Candidates in reading order. Neither layout nor semantics are verified.
#[derive(Default, PartialEq, Eq)]
pub struct SlideCues {
    pub title: Option<String>,
    pub tickets: Vec<String>,
    pub rows: Vec<String>,
    pub code: Vec<String>,
}

impl Slide {
    /// Input has already passed the reader's 16 KiB limit. Skip long
    /// lines intact rather than cutting a cell, identifier or code point.
    pub(super) fn extract(text: &str, at: Duration) -> Option<Box<Self>> {
        if terms::sensitive(text)
            || text.contains(['\u{061c}', '\u{200e}', '\u{200f}'])
            || text.contains(|c| matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
        {
            return None;
        }
        let mut cues = SlideCues::default();
        for (index, line) in text
            // Some presentation apps use a lone CR or a soft line break.
            // Never fold a following note into the candidate title.
            .split(['\r', '\n', '\x0b', '\x0c', '\u{85}', '\u{2028}', '\u{2029}'])
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .enumerate()
        {
            for ticket in line.split_whitespace().filter_map(ticket) {
                if cues.tickets.len() == 8 {
                    break;
                }
                if !cues.tickets.iter().any(|id| id == ticket) {
                    cues.tickets.push(ticket.to_owned());
                }
            }
            if line.len() > 160 {
                continue;
            }
            if looks_like_code(line) {
                if cues.code.len() < 3 {
                    cues.code.push(line.to_owned());
                }
            } else if ['\t', '|'].into_iter().any(|sep| {
                line.split(sep)
                    .filter(|cell| !cell.trim().is_empty())
                    .nth(1)
                    .is_some()
            }) {
                if cues.rows.len() < 4 {
                    cues.rows.push(line.to_owned());
                }
            } else if index == 0 {
                cues.title = Some(line.split_whitespace().collect::<Vec<_>>().join(" "));
            }
        }
        (cues != SlideCues::default()).then(|| {
            Box::new(Self {
                cues,
                first_seen: at,
                last_seen: at,
                changed: true,
            })
        })
    }
}

fn ticket(word: &str) -> Option<&str> {
    let id = word.trim_matches(['(', ')', '[', ']', ',', '.', ':', ';', '`']);
    let (project, number) = id.split_once('-')?;
    ((2..=12).contains(&project.len())
        && project.as_bytes()[0].is_ascii_uppercase()
        && project
            .bytes()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
        && (1..=9).contains(&number.len())
        && number.bytes().all(|c| c.is_ascii_digit()))
    .then_some(id)
}

fn looks_like_code(line: &str) -> bool {
    line.starts_with("return ") && line.ends_with(';')
        || line.contains('(')
            && line.contains(')')
            && (line.ends_with([';', '{'])
                || ["fn ", "pub fn ", "def ", "function ", "async fn "]
                    .iter()
                    .any(|prefix| line.starts_with(prefix)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_and_page_breaks_keep_notes_out_of_excerpts() {
        let slide = Slide::extract(
            "\r\nSummary\rnotes\x0bCost\t35\x0cnotes\u{85}BUG-42\u{2028}return 3;\u{2029}notes",
            Duration::ZERO,
        )
        .unwrap();
        assert_eq!(slide.cues.title.as_deref(), Some("Summary"));
        assert_eq!(slide.cues.rows, ["Cost\t35"]);
        assert_eq!(slide.cues.tickets, ["BUG-42"]);
        assert_eq!(slide.cues.code, ["return 3;"]);
    }

    #[test]
    fn excerpts_are_bounded_and_late_sensitive_text_suppresses_the_entire_slide() {
        let text = format!(
            "  Revisão do mês\nBUG-1 https://example.invalid/BUG-2 2027-01-01\n{}\n{}\n{}",
            "é".repeat(90),
            "Item\tCount\n| Café | 32 |\nfn total() {\nreturn 32;\n".repeat(3),
            (3..=12).map(|id| format!("BUG-{id} ")).collect::<String>()
        );
        let slide = Slide::extract(&text, Duration::ZERO).unwrap();
        assert_eq!(slide.cues.title.as_deref(), Some("Revisão do mês"));
        assert_eq!(
            slide.cues.tickets,
            [
                "BUG-1", "BUG-3", "BUG-4", "BUG-5", "BUG-6", "BUG-7", "BUG-8", "BUG-9"
            ]
        );
        assert_eq!(slide.cues.rows.len(), 4);
        assert_eq!(slide.cues.rows[1], "| Café | 32 |");
        assert_eq!(
            slide.cues.code,
            ["fn total() {", "return 32;", "fn total() {"]
        );
        for suffix in ["\nSenha", "\nAPI\nKEY", "\u{202e}"] {
            assert!(Slide::extract(&format!("{text}{suffix}"), Duration::ZERO).is_none());
        }
        assert!(Slide::extract(&"é".repeat(90), Duration::ZERO).is_none());
    }
}
