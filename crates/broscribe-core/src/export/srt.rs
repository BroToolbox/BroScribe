//! SubRip (`.srt`) subtitles for a meeting's transcript (design §11).
//!
//! One run of cues per transcript segment, in time order. A segment becomes
//! one cue unless it is longer than [`MAX_CUE_S`] or needs more than
//! [`MAX_LINES`] lines of [`MAX_LINE_CHARS`] characters; then it splits at
//! word boundaries. Word timings are used when they match the segment's
//! text word for word, else the words share the segment's span in proportion
//! to their length. The speaker label (as the transcript shows it) opens the
//! first cue of each segment. Cue times are whole milliseconds, never
//! decrease and never overlap: a cue that would start before the previous
//! one ended starts when it ends.

use std::fmt::Write as _;

use crate::render::{NameStyle, PeopleLookup, turn_for};
use crate::schema::{Meeting, Segment};

/// Longest a cue stays on screen before the text continues in the next.
const MAX_CUE_S: f64 = 7.0;
/// Lines per cue.
const MAX_LINES: usize = 2;
/// Characters per line; a single longer word keeps its own line.
const MAX_LINE_CHARS: usize = 42;
/// Length given to a cue whose own span is empty or was overtaken by the
/// previous cue, in milliseconds.
const MIN_CUE_MS: u64 = 500;

struct Token {
    text: String,
    start: f64,
    end: f64,
}

struct Cue {
    start: f64,
    end: f64,
    lines: Vec<String>,
}

fn seconds(value: f64) -> f64 {
    if value.is_finite() {
        value.max(0.0)
    } else {
        0.0
    }
}

/// `HH:MM:SS,mmm`.
fn timestamp(ms: u64) -> String {
    format!(
        "{:02}:{:02}:{:02},{:03}",
        ms / 3_600_000,
        ms / 60_000 % 60,
        ms / 1000 % 60,
        ms % 1000
    )
}

/// The segment's words with their times: the saved word timings when there is
/// one per word of the text, else the text spread over the segment by length.
fn tokens(segment: &Segment) -> Vec<Token> {
    let words: Vec<&str> = segment.text.split_whitespace().collect();
    let start = seconds(segment.start);
    let end = seconds(segment.end).max(start);
    if segment.words.len() == words.len() {
        let mut previous = start;
        return words
            .iter()
            .zip(&segment.words)
            .map(|(text, word)| {
                let word_start = seconds(word.start).clamp(previous, end.max(previous));
                let word_end = seconds(word.end).clamp(word_start, end.max(word_start));
                previous = word_start;
                Token {
                    text: (*text).to_owned(),
                    start: word_start,
                    end: word_end,
                }
            })
            .collect();
    }
    let total: usize = words.iter().map(|w| w.chars().count().max(1)).sum();
    let mut done = 0;
    words
        .iter()
        .map(|text| {
            let from = start + (end - start) * done as f64 / total.max(1) as f64;
            done += text.chars().count().max(1);
            let to = start + (end - start) * done as f64 / total.max(1) as f64;
            Token {
                text: (*text).to_owned(),
                start: from,
                end: to.max(from),
            }
        })
        .collect()
}

/// Greedy cues over `tokens`.
fn cues_of(tokens: Vec<Token>) -> Vec<Cue> {
    let mut cues = Vec::new();
    let mut lines: Vec<String> = Vec::new();
    let mut line = String::new();
    let mut span: Option<(f64, f64)> = None;
    let mut flush = |lines: &mut Vec<String>, line: &mut String, span: &mut Option<(f64, f64)>| {
        if !line.is_empty() {
            lines.push(std::mem::take(line));
        }
        if let Some((start, end)) = span.take() {
            cues.push(Cue {
                start,
                end,
                lines: std::mem::take(lines),
            });
        }
    };
    for token in tokens {
        let too_long = span.is_some_and(|(start, _)| token.end - start > MAX_CUE_S);
        let joined = line.chars().count() + 1 + token.text.chars().count();
        let wraps = !line.is_empty() && joined > MAX_LINE_CHARS;
        if too_long || (wraps && lines.len() + 1 >= MAX_LINES) {
            flush(&mut lines, &mut line, &mut span);
        } else if wraps {
            lines.push(std::mem::take(&mut line));
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(&token.text);
        span = Some(match span {
            Some((start, end)) => (start, end.max(token.end)),
            None => (token.start, token.end),
        });
    }
    flush(&mut lines, &mut line, &mut span);
    cues
}

/// The SubRip document of `meeting`'s transcript; empty without lines.
pub(super) fn render(meeting: &Meeting, people: &PeopleLookup) -> String {
    let attribution = crate::ops::effective_attribution(meeting);
    let mut segments: Vec<_> = meeting
        .segments
        .iter()
        .zip(&attribution)
        .filter(|(s, _)| !s.text.trim().is_empty())
        .collect();
    segments.sort_by(|a, b| a.0.start.total_cmp(&b.0.start));
    let mut cues = Vec::new();
    for (segment, who) in segments {
        let turn = turn_for(
            meeting,
            segment,
            who,
            people,
            NameStyle::Plain,
            String::new(),
            segment.end,
        );
        let mut words = tokens(segment);
        let Some(first) = words.first() else {
            continue;
        };
        let at = first.start;
        let label = turn.display_name(NameStyle::Plain);
        let mut labelled: Vec<Token> = format!("{label}:")
            .split_whitespace()
            .map(|word| Token {
                text: word.to_owned(),
                start: at,
                end: at,
            })
            .collect();
        labelled.append(&mut words);
        cues.extend(cues_of(labelled));
    }
    let mut out = String::new();
    let mut previous_end = 0;
    for (number, cue) in cues.iter().enumerate() {
        let start = ((cue.start * 1000.0).round() as u64).max(previous_end);
        let end = match (cue.end * 1000.0).round() as u64 {
            end if end > start => end,
            _ => start + MIN_CUE_MS,
        };
        previous_end = end;
        let _ = writeln!(
            out,
            "{}\n{} --> {}\n{}\n",
            number + 1,
            timestamp(start),
            timestamp(end),
            cue.lines.join("\n")
        );
    }
    out
}
