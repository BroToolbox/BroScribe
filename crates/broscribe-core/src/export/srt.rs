//! SubRip (`.srt`) subtitles for a meeting's transcript (design §11).
//!
//! Cues are built per transcript segment in time order, collecting the full
//! transcript before resolving overlaps across tracks. A segment becomes one
//! cue unless it exceeds [`MAX_CUE_S`] or needs more than [`MAX_LINES`] lines
//! of [`MAX_LINE_CHARS`] characters; then it splits at word boundaries, and
//! oversized unspaced/CJK tokens subdivide at Unicode character boundaries.
//! Word timings are used when they match the segment's text word for word,
//! else words share the segment's span in proportion to length. The speaker
//! label (as the transcript shows it) opens the first cue of each segment
//! without ever emitting an orphan label-only cue. Cue times are whole
//! milliseconds, never decrease and never overlap: when an overlapping cue
//! starts later, the earlier cue is clamped to the next cue's start rather
//! than delaying overlapping speech.

use std::fmt::Write as _;

use crate::ops::SegmentAttribution;
use crate::render::{NameStyle, PeopleLookup, turn_for};
use crate::schema::{Meeting, Segment};

/// Longest a cue stays on screen before the text continues in the next.
const MAX_CUE_S: f64 = 7.0;
/// Lines per cue.
const MAX_LINES: usize = 2;
/// Characters per line; oversized tokens subdivide to fit.
const MAX_LINE_CHARS: usize = 42;
/// Preferred duration for a cue whose own span has elapsed, in milliseconds.
const FALLBACK_CUE_MS: u64 = 500;
/// Upper finite bound before converting seconds to integer milliseconds.
const MAX_TIME_S: f64 = 1e12;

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
        value.clamp(0.0, MAX_TIME_S)
    } else {
        0.0
    }
}

fn to_ms(value: f64) -> u64 {
    (seconds(value) * 1000.0).round() as u64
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

/// Subdivides tokens wider than [`MAX_LINE_CHARS`] (e.g. unspaced CJK text or
/// unbroken ASCII strings) at Unicode character boundaries with proportional
/// timings, keeping at least [`MAX_LINE_CHARS`] width and [`MAX_CUE_S`] bounds.
fn split_oversized_tokens(raw: Vec<Token>) -> Vec<Token> {
    let mut out = Vec::with_capacity(raw.len());
    for token in raw {
        let chars: Vec<char> = token.text.chars().collect();
        let total = chars.len();
        if total <= MAX_LINE_CHARS {
            out.push(token);
            continue;
        }
        let dur = (token.end - token.start).max(0.0);
        let n_width = total.div_ceil(MAX_LINE_CHARS);
        let n_time = if dur > MAX_CUE_S {
            (dur / MAX_CUE_S).ceil() as usize
        } else {
            1
        };
        let n = n_width.max(n_time).min(total);
        let base = total / n;
        let rem = total % n;
        let mut offset = 0;
        for k in 0..n {
            let len = base + usize::from(k < rem);
            let chunk: String = chars[offset..offset + len].iter().collect();
            let from = token.start + dur * offset as f64 / total as f64;
            offset += len;
            let to = token.start + dur * offset as f64 / total as f64;
            out.push(Token {
                text: chunk,
                start: from,
                end: to.max(from),
            });
        }
    }
    out
}

/// The segment's words with their times: the saved word timings when there is
/// one per word of the text, else the text spread over the segment by length.
fn tokens(segment: &Segment) -> Vec<Token> {
    let words: Vec<&str> = segment.text.split_whitespace().collect();
    let start = seconds(segment.start);
    let end = seconds(segment.end).max(start);
    if segment.words.len() == words.len() {
        let mut previous = start;
        let raw = words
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
        return split_oversized_tokens(raw);
    }
    let total: usize = words.iter().map(|w| w.chars().count().max(1)).sum();
    let mut done = 0;
    let raw = words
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
        .collect();
    split_oversized_tokens(raw)
}

/// Greedy cues over `words`, prefixed by `label:` on the first cue without ever
/// flushing an orphan label-only cue.
fn cues_of(label: &str, words: Vec<Token>) -> Vec<Cue> {
    let mut cues = Vec::new();
    let raw_prefix = label.split_whitespace().collect::<Vec<_>>().join(" ");
    let prefix = if raw_prefix.chars().count() >= MAX_LINE_CHARS {
        let mut cut: String = raw_prefix.chars().take(MAX_LINE_CHARS - 2).collect();
        while cut.ends_with(' ') {
            cut.pop();
        }
        cut.push('…');
        cut
    } else {
        raw_prefix
    };
    let mut lines: Vec<String> = Vec::new();
    let mut line = if prefix.is_empty() {
        String::new()
    } else {
        format!("{prefix}:")
    };
    let mut span: Option<(f64, f64)> = None;
    let mut has_word = false;
    let mut flush = |lines: &mut Vec<String>,
                     line: &mut String,
                     span: &mut Option<(f64, f64)>,
                     has_word: &mut bool| {
        if !line.is_empty() {
            lines.push(std::mem::take(line));
        }
        if *has_word && let Some((start, end)) = span.take() {
            cues.push(Cue {
                start,
                end,
                lines: std::mem::take(lines),
            });
        } else {
            lines.clear();
            *span = None;
        }
        *has_word = false;
    };
    for token in words {
        let too_long = has_word && span.is_some_and(|(start, _)| token.end - start > MAX_CUE_S);
        let joined = line.chars().count() + 1 + token.text.chars().count();
        let wraps = !line.is_empty() && joined > MAX_LINE_CHARS;
        if has_word && (too_long || (wraps && lines.len() + 1 >= MAX_LINES)) {
            flush(&mut lines, &mut line, &mut span, &mut has_word);
        } else if wraps {
            lines.push(std::mem::take(&mut line));
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(&token.text);
        has_word = true;
        span = Some(match span {
            Some((start, end)) => (start, end.max(token.end)),
            None => (token.start, token.end),
        });
    }
    flush(&mut lines, &mut line, &mut span, &mut has_word);
    cues
}

/// The SubRip document of `meeting`'s transcript; empty without lines.
pub(super) fn render(
    meeting: &Meeting,
    attribution: &[SegmentAttribution],
    people: &PeopleLookup,
) -> String {
    let mut segments: Vec<_> = meeting
        .segments
        .iter()
        .zip(attribution)
        .filter(|(s, _)| !s.text.trim().is_empty())
        .collect();
    segments.sort_by(|a, b| {
        seconds(a.0.start)
            .total_cmp(&seconds(b.0.start))
            .then(a.0.id.cmp(&b.0.id))
    });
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
        let words = tokens(segment);
        if words.is_empty() {
            continue;
        }
        let label = if meeting.import_kind.is_meeting() {
            turn.display_name(NameStyle::Plain)
        } else {
            String::new()
        };
        cues.extend(cues_of(&label, words));
    }
    cues.sort_by_key(|cue| (to_ms(cue.start), to_ms(cue.end)));
    let mut groups = cues
        .chunk_by(|a, b| to_ms(a.start) == to_ms(b.start))
        .peekable();
    let mut out = String::new();
    let mut number = 0;
    let mut end = 0;
    while let Some(group) = groups.next() {
        let start = end.max(to_ms(group[0].start));
        let next_start = groups.peek().map(|next| to_ms(next[0].start));
        end = start;
        for (i, cue) in group.iter().enumerate() {
            let start = end;
            let raw_end = to_ms(cue.end);
            let preferred_end = if raw_end > start {
                raw_end
            } else {
                start + FALLBACK_CUE_MS
            };
            // Share the time before the next distinct start. If there are
            // more cues than milliseconds available, advance by just 1 ms.
            end = next_start.map_or(preferred_end, |next| {
                let share = next.saturating_sub(start) / (group.len() - i) as u64;
                preferred_end.min(start + share.max(1))
            });
            number += 1;
            let _ = writeln!(
                out,
                "{number}\n{} --> {}\n{}\n",
                timestamp(start),
                timestamp(end),
                cue.lines.join("\n")
            );
        }
    }
    out
}
