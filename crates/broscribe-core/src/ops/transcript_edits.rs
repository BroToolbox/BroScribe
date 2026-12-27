//! Saved transcript text corrections and speech-turn splitting (design §4, §6.4).
//!
//! - [`edit_transcript_text`] / [`restore_transcript_text`]: correct ASR errors
//!   in saved segments while preserving original ASR text (`Segment::original_text`),
//!   realigning word timestamps, keeping line attributions (`utterance_people`)
//!   and line-derived voice samples aligned to the updated text hash, marking
//!   generated summaries/templates stale, and updating `meeting.md` + SQLite FTS.
//! - [`split_transcript_line`]: split a merged speech segment (and optionally
//!   trailing segments of the same merged line) at a word boundary into two
//!   separate turns owned by distinct speakers. Updates `Speaker::clean_speech`
//!   and `talk_s`, clears contaminated centroids and withdraws contaminated voice
//!   samples from the original speaker's person, and queues background centroid
//!   re-embedding + confirmation-sample refreshes so both voices learn cleanly.
//! - [`merge_transcript_lines`]: the inverse. Two adjacent displayed lines become
//!   one by reassigning the moved line's segments to the kept line's speaker and
//!   line correction; segments themselves are never concatenated or deleted.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde::{Deserialize, Serialize};

use super::attribution::{line_confirmation_requests, segment_fingerprint, withdraw_line_samples};
use super::{
    EditBusy, SegmentFingerprint, SpeakerFence, check_speaker_fence, editable_meeting,
    effective_speaker, group_of, identity_checks, live_speaker, mark_generated_stale,
    sample_of_speaker, unique_weak_sample_id, validate_voiceprints_owner,
};
use crate::confirmation;
use crate::index::Index;
use crate::live_identity;
use crate::names::{fold_search_text, folded_match_ranges, is_whole_word};
use crate::publication::{TranscriptRevision, transcript_revision};
use crate::queue;
use crate::render::PeopleLookup;
use crate::schema::{
    self, Assignment, AutoNameSource, Meeting, RecordingState, Segment, Speaker, UtterancePerson,
    Word, sha256_hex,
};
use crate::transcript::{TranscriptFilter, TranscriptLine, merge_lines, transcript};
use crate::{Error, Library, MeetingId, PersonId, Result, SpeakerId, WriteTx, learning};

/// Maximum UTF-8 byte length accepted for one edited transcript segment.
pub const MAX_SEGMENT_TEXT_BYTES: usize = 64 * 1024;

/// Minimum clean-speech fragment kept after subtracting a split range.
const MIN_CLEAN_FRAGMENT_S: f64 = 1e-4;

// ---- Text editing ----

/// One segment text edit fenced by the segment's current fingerprint.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SegmentTextEdit {
    pub fingerprint: SegmentFingerprint,
    pub text: String,
}

/// Result of [`edit_transcript_text`] and [`restore_transcript_text`].
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct EditTextOutcome {
    pub meeting_id: MeetingId,
    pub segments: Vec<u32>,
    pub changed: bool,
    /// Problems with follow-up work after the edit was published.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub followup_warnings: Vec<&'static str>,
}

/// Normalizes edited transcript text to a single clean line.
///
/// Replaces ASCII tabs/newlines with spaces and trims surrounding whitespace.
/// Refuses other control characters, empty text, and oversized input.
pub fn validate_transcript_text(raw: &str) -> Result<String> {
    validate_transcript_text_inner(raw, false)
}

fn validate_transcript_text_inner(raw: &str, allow_empty: bool) -> Result<String> {
    if raw
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
    {
        return Err(Error::InvalidInput(
            "Transcript text can't contain control characters.".into(),
        ));
    }
    let normalized: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if !allow_empty && normalized.is_empty() {
        return Err(Error::InvalidInput(
            "Transcript text can't be empty.".into(),
        ));
    }
    if normalized.len() > MAX_SEGMENT_TEXT_BYTES {
        return Err(Error::InvalidInput(format!(
            "Transcript text is too long (at most {MAX_SEGMENT_TEXT_BYTES} bytes)."
        )));
    }
    Ok(normalized)
}

/// Realigns word timings after `segment.text` changes from `old_words` to
/// `new_text`: matching prefix and suffix words keep their exact timings, and
/// any edited middle span is distributed proportionally by character count.
/// When words are inserted into a zero-width boundary (for example, appended
/// right at `seg_end`), the neighbouring word shares its duration proportionally
/// so inserted words never collapse to zero duration.
/// Returns an empty list when `old_words` was empty.
pub fn realign_words(
    old_words: &[Word],
    seg_start: f64,
    seg_end: f64,
    new_text: &str,
) -> Vec<Word> {
    if old_words.is_empty() {
        return Vec::new();
    }
    let new_tokens: Vec<&str> = new_text.split_whitespace().collect();
    if new_tokens.is_empty() {
        return Vec::new();
    }
    let old_len = old_words.len();
    let new_len = new_tokens.len();

    let mut prefix = 0;
    while prefix < old_len && prefix < new_len && old_words[prefix].text == new_tokens[prefix] {
        prefix += 1;
    }

    let mut suffix = 0;
    while suffix < (old_len - prefix)
        && suffix < (new_len - prefix)
        && old_words[old_len - 1 - suffix].text == new_tokens[new_len - 1 - suffix]
    {
        suffix += 1;
    }

    let lo = seg_start.min(seg_end);
    let hi = seg_start.max(seg_end);
    // Pure insertion at a zero-width boundary: share the adjacent word's
    // positive duration so newly appended/prepended words stay split-safe.
    if prefix < new_len - suffix && prefix == old_len - suffix {
        let gap_start = if prefix > 0 {
            old_words[prefix - 1].end.clamp(lo, hi)
        } else {
            lo
        };
        let gap_end = if suffix > 0 {
            old_words[old_len - suffix].start.clamp(gap_start, hi)
        } else {
            hi
        };
        if gap_end <= gap_start {
            if prefix > 0 && old_words[prefix - 1].end > old_words[prefix - 1].start {
                prefix -= 1;
            } else if suffix > 0
                && old_words[old_len - suffix].end > old_words[old_len - suffix].start
            {
                suffix -= 1;
            }
        }
    }

    let mut out = Vec::with_capacity(new_len);
    for word in &old_words[..prefix] {
        out.push(word.clone());
    }

    let mid_tokens = &new_tokens[prefix..new_len - suffix];
    if !mid_tokens.is_empty() {
        let (mid_start, mid_end) = if prefix < old_len - suffix {
            let s = old_words[prefix].start.clamp(lo, hi);
            let e = old_words[old_len - suffix - 1].end.clamp(s, hi);
            (s, e)
        } else {
            let s = if prefix > 0 {
                old_words[prefix - 1].end.clamp(lo, hi)
            } else {
                lo
            };
            let e = if suffix > 0 {
                old_words[old_len - suffix].start.clamp(s, hi)
            } else {
                hi
            };
            (s, e)
        };

        for (token, (start, end)) in mid_tokens
            .iter()
            .zip(interpolated_word_bounds(mid_start, mid_end, mid_tokens))
        {
            out.push(Word {
                text: (*token).to_owned(),
                start,
                end,
            });
        }
    }

    for word in &old_words[old_len - suffix..] {
        out.push(word.clone());
    }
    out
}

/// Rejects any ID in `target_ids` that appears more than once in
/// `meeting.segments`, so mutations never silently resolve an ambiguous ID.
fn ensure_unique_segment_ids(
    meeting: &Meeting,
    target_ids: impl IntoIterator<Item = u32>,
) -> Result<()> {
    let targets: BTreeSet<u32> = target_ids.into_iter().collect();
    if targets.is_empty() {
        return Ok(());
    }
    let mut seen = BTreeSet::new();
    for seg in &meeting.segments {
        if targets.contains(&seg.id) && !seen.insert(seg.id) {
            return Err(Error::InvalidInput(
                "duplicate segment ID in transcript; reload".into(),
            ));
        }
    }
    Ok(())
}

/// Resolves `segment_ids` to unique segment indices, rejecting missing IDs,
/// repeated IDs in `segment_ids`, and any target ID duplicated in `meeting.segments`.
fn resolve_segment_indices(meeting: &Meeting, segment_ids: &[u32]) -> Result<Vec<usize>> {
    let stale = || Error::InvalidInput("the transcript changed; reload".into());
    let dup_id = || Error::InvalidInput("duplicate segment ID in transcript; reload".into());
    let mut wanted: HashMap<u32, Option<usize>> = HashMap::with_capacity(segment_ids.len());
    for &id in segment_ids {
        if wanted.insert(id, None).is_some() {
            return Err(dup_id());
        }
    }
    for (idx, seg) in meeting.segments.iter().enumerate() {
        if let Some(slot) = wanted.get_mut(&seg.id) {
            if slot.is_some() {
                return Err(dup_id());
            }
            *slot = Some(idx);
        }
    }
    segment_ids
        .iter()
        .map(|id| wanted.get(id).copied().flatten().ok_or_else(stale))
        .collect()
}

/// Fingerprints for `segment_ids` only when every ID resolves uniquely in `meeting`.
pub fn unique_line_fingerprints(
    meeting: &Meeting,
    segment_ids: &[u32],
) -> Option<Vec<SegmentFingerprint>> {
    resolve_segment_indices(meeting, segment_ids)
        .ok()
        .map(|indices| {
            indices
                .into_iter()
                .map(|idx| segment_fingerprint(&meeting.segments[idx]))
                .collect()
        })
}

/// Plans minimal per-segment edits for editing a merged `TranscriptLine`
/// (`segment_ids`) to `new_text`. Unchanged leading and trailing segments are
/// left untouched so their fingerprints, timings and attributions stay intact.
pub fn plan_line_text_edits(
    meeting: &Meeting,
    segment_ids: &[u32],
    new_text: &str,
) -> Result<Vec<SegmentTextEdit>> {
    let normalized = validate_transcript_text(new_text)?;
    if segment_ids.is_empty() {
        return Err(Error::InvalidInput("no transcript line given".into()));
    }
    let seg_indices = resolve_segment_indices(meeting, segment_ids)?;
    let segs: Vec<&Segment> = seg_indices.iter().map(|&i| &meeting.segments[i]).collect();

    if segs.len() == 1 {
        let seg = segs[0];
        if seg.text.trim() == normalized {
            return Ok(Vec::new());
        }
        return Ok(vec![SegmentTextEdit {
            fingerprint: segment_fingerprint(seg),
            text: normalized,
        }]);
    }

    let seg_tokens: Vec<Vec<&str>> = segs
        .iter()
        .map(|s| s.text.split_whitespace().collect())
        .collect();
    let new_tokens: Vec<&str> = normalized.split_whitespace().collect();

    // Match untouched leading segments.
    let mut prefix_segs = 0;
    let mut prefix_tok = 0;
    while prefix_segs < segs.len() {
        let toks = &seg_tokens[prefix_segs];
        if !toks.is_empty()
            && prefix_tok + toks.len() <= new_tokens.len()
            && new_tokens[prefix_tok..prefix_tok + toks.len()] == toks[..]
        {
            prefix_segs += 1;
            prefix_tok += toks.len();
        } else {
            break;
        }
    }

    // Match untouched trailing segments.
    let mut suffix_segs = 0;
    let mut suffix_tok = 0;
    while suffix_segs < segs.len() - prefix_segs {
        let toks = &seg_tokens[segs.len() - 1 - suffix_segs];
        if !toks.is_empty()
            && prefix_tok + suffix_tok + toks.len() <= new_tokens.len()
            && new_tokens[new_tokens.len() - suffix_tok - toks.len()..new_tokens.len() - suffix_tok]
                == toks[..]
        {
            suffix_segs += 1;
            suffix_tok += toks.len();
        } else {
            break;
        }
    }

    // Everything matched unchanged.
    if prefix_segs + suffix_segs == segs.len() && prefix_tok + suffix_tok == new_tokens.len() {
        return Ok(Vec::new());
    }

    // If new tokens were inserted cleanly between two unchanged segments,
    // attach them to the segment immediately before (or after) the boundary.
    if prefix_segs + suffix_segs == segs.len() {
        if prefix_segs > 0 {
            prefix_segs -= 1;
            prefix_tok -= seg_tokens[prefix_segs].len();
        } else {
            suffix_segs -= 1;
            suffix_tok -= seg_tokens[segs.len() - 1 - suffix_segs].len();
        }
    }

    let mid_segs = &segs[prefix_segs..segs.len() - suffix_segs];
    let mid_old = &seg_tokens[prefix_segs..segs.len() - suffix_segs];
    let mid_new = &new_tokens[prefix_tok..new_tokens.len() - suffix_tok];

    if mid_segs.len() == 1 {
        return Ok(vec![SegmentTextEdit {
            fingerprint: segment_fingerprint(mid_segs[0]),
            text: mid_new.join(" "),
        }]);
    }

    // Distribute `mid_new` across `mid_segs` proportionally to original token counts.
    let mut edits = Vec::with_capacity(mid_segs.len());
    if mid_new.len() >= mid_segs.len() {
        let weights: Vec<usize> = mid_old.iter().map(|t| t.len().max(1)).collect();
        let total_w: usize = weights.iter().sum();
        let extra = mid_new.len() - mid_segs.len();
        let mut cursor = 0usize;
        let mut w_cursor = 0usize;
        for (i, seg) in mid_segs.iter().enumerate() {
            let take = if i + 1 == mid_segs.len() {
                mid_new.len() - cursor
            } else {
                let prev_extra = (extra * w_cursor) / total_w;
                w_cursor += weights[i];
                let next_extra = (extra * w_cursor) / total_w;
                1 + (next_extra - prev_extra)
            };
            let chunk = mid_new[cursor..cursor + take].join(" ");
            cursor += take;
            if seg.text.trim() != chunk {
                edits.push(SegmentTextEdit {
                    fingerprint: segment_fingerprint(seg),
                    text: chunk,
                });
            }
        }
    } else {
        // Fewer tokens than segments: give one token to each leading middle
        // segment and empty any surplus middle segments (overall line stays non-empty).
        for (i, seg) in mid_segs.iter().enumerate() {
            let chunk = mid_new.get(i).copied().unwrap_or("").to_owned();
            if seg.text.trim() != chunk {
                edits.push(SegmentTextEdit {
                    fingerprint: segment_fingerprint(seg),
                    text: chunk,
                });
            }
        }
    }
    Ok(edits)
}

/// Groups segment indices of `meeting` into chronological runs sharing one
/// displayed line key `(effective_speaker, line_person, overlapping_speech)`.
/// When `include_empty` is false, matches `transcript::merge_lines` exactly.
fn chronological_line_runs(meeting: &Meeting, include_empty: bool) -> Vec<Vec<usize>> {
    let attribution = super::effective_attribution(meeting);
    let mut order: Vec<usize> = (0..meeting.segments.len())
        .filter(|&i| include_empty || !meeting.segments[i].text.trim().is_empty())
        .collect();
    order.sort_by(|&a, &b| {
        crate::transcript::compare_segments(&meeting.segments[a], &meeting.segments[b])
    });
    let key_of = |i: usize| {
        let seg = &meeting.segments[i];
        (
            seg.speaker.map(|id| effective_speaker(meeting, id)),
            attribution[i].line_person().cloned(),
            !seg.speech_overlap.is_empty(),
        )
    };
    let mut runs = Vec::new();
    let mut start = 0;
    while start < order.len() {
        let key = key_of(order[start]);
        let mut end = start + 1;
        while meeting.import_kind.is_meeting() && end < order.len() && key_of(order[end]) == key {
            end += 1;
        }
        runs.push(order[start..end].to_vec());
        start = end;
    }
    runs
}

/// Plans fingerprints of every edited segment belonging to the displayed
/// merged line `segment_ids`, including adjacent segments in the same
/// chronological turn that were emptied by an earlier edit, rejecting
/// missing or ambiguous duplicate segment IDs (including on emptied attachments).
pub fn plan_line_restore_fingerprints(
    meeting: &Meeting,
    segment_ids: &[u32],
) -> Result<Vec<SegmentFingerprint>> {
    if segment_ids.is_empty() {
        return Ok(Vec::new());
    }
    let _ = resolve_segment_indices(meeting, segment_ids)?;
    let mut target_ids: BTreeSet<u32> = segment_ids.iter().copied().collect();
    let attachments = crate::transcript::emptied_edit_attachments(meeting);
    for seg_id in segment_ids {
        if let Some(emptied) = attachments.get(seg_id) {
            target_ids.extend(emptied.iter().copied());
        }
    }
    ensure_unique_segment_ids(meeting, target_ids.iter().copied())?;
    let mut order: Vec<usize> = (0..meeting.segments.len())
        .filter(|&i| {
            let seg = &meeting.segments[i];
            seg.original_text.is_some() && target_ids.contains(&seg.id)
        })
        .collect();
    order.sort_by(|&a, &b| {
        crate::transcript::compare_segments(&meeting.segments[a], &meeting.segments[b])
    });
    Ok(order
        .into_iter()
        .map(|i| segment_fingerprint(&meeting.segments[i]))
        .collect())
}

/// Applies text edits to one or more transcript segments of `meeting_id`.
///
/// Preserves original ASR text in `Segment::original_text`, realigns word
/// timings, keeps matching `utterance_people` and line-derived voiceprints
/// synchronized with the new text hash (recomputing line sample IDs and
/// re-queuing eligible line confirmations when `model` is given), marks
/// generated content stale, and updates `meeting.md` + SQLite index.
pub fn edit_transcript_text(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
    meeting_id: &MeetingId,
    edits: &[SegmentTextEdit],
    fence: Option<&SpeakerFence>,
    model: Option<&str>,
) -> Result<EditTextOutcome> {
    if edits.is_empty() {
        return Err(Error::InvalidInput("no transcript edits given".into()));
    }
    apply_transcript_text_edits_inner(
        tx,
        index,
        meeting_id,
        edits,
        &[],
        fence,
        model,
        "editing transcript text",
    )
}

/// What correcting one word in many lines would write.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TextReplacement {
    pub edits: Vec<SegmentTextEdit>,
    /// Matches the edits correct.
    pub replaced: usize,
    /// Matches left alone, because no edit of one segment corrects just them.
    pub skipped: usize,
    /// Problems with follow-up work after the edits were published.
    pub followup_warnings: Vec<&'static str>,
}

impl TextReplacement {
    /// What a preview hands out to confirm exactly these edits of `meeting`.
    pub fn revision(&self, meeting: &Meeting) -> Result<String> {
        confirmation::digest(&(&meeting.id, transcript_revision(meeting)?, &self.edits))
    }
}

/// Longest word or phrase to find, and longest correction, in characters.
const MAX_REPLACE_CHARS: usize = 200;

/// Checks a word or phrase to find, folded as Find does ([`fold_search_text`]),
/// and returns its correction as it will be written.
pub fn validate_replacement(query: &str, with: &str) -> Result<String> {
    let fits = |text: &str| text.chars().count() <= MAX_REPLACE_CHARS;
    let edge = |c: char| c.is_alphanumeric();
    if !fits(query) || !query.starts_with(edge) || !query.ends_with(edge) {
        return Err(Error::InvalidInput(format!(
            "Find a word or phrase that starts and ends with a letter or digit (at most {MAX_REPLACE_CHARS} characters)."
        )));
    }
    let with = validate_transcript_text(with)?;
    if !fits(&with) {
        return Err(Error::InvalidInput(format!(
            "The replacement is too long (at most {MAX_REPLACE_CHARS} characters)."
        )));
    }
    Ok(with)
}

/// Where the folded `query` occurs in `text`, as Find shows it. Text that
/// already reads `with` is left out.
pub fn replacement_matches(
    text: &str,
    query: &str,
    with: &str,
    whole_words: bool,
) -> Vec<std::ops::Range<usize>> {
    let whole = |range: &std::ops::Range<usize>| !whole_words || is_whole_word(text, range);
    let mut corrected = text
        .match_indices(with)
        .map(|(at, found)| at..at + found.len())
        .filter(whole)
        .peekable();
    let mut matches = folded_match_ranges(text, query);
    matches.retain(|range| {
        while corrected.next_if(|done| done.end < range.end).is_some() {}
        let done = corrected
            .peek()
            .is_some_and(|done| done.start <= range.start);
        whole(range) && !done && text[range.clone()] != *with
    });
    matches
}

/// An edit finds its segment by track, exact times and words.
fn text_position<'a>(s: &'a Segment, text: &'a str) -> (&'a str, u64, u64, &'a str) {
    (&s.track, s.start.to_bits(), s.end.to_bits(), text)
}

/// Plans correcting the folded `query` to `with` in `lines`, the displayed
/// lines of `meeting`. Only a match that is one piece of one segment is
/// corrected. The others are counted and left alone.
pub fn plan_text_replacement<'a>(
    meeting: &Meeting,
    lines: impl IntoIterator<Item = &'a TranscriptLine>,
    query: &str,
    with: &str,
    whole_words: bool,
) -> Result<TextReplacement> {
    let with = validate_replacement(query, with)?;
    let mut planned = Vec::new();
    let mut segments = std::collections::HashMap::new();
    let mut twins = std::collections::HashMap::<_, usize>::new();
    for segment in &meeting.segments {
        segments
            .entry(segment.id)
            .and_modify(|s| *s = None)
            .or_insert(Some(segment));
        *twins
            .entry(text_position(segment, &segment.text))
            .or_default() += 1;
    }
    let mut plan = TextReplacement::default();
    for line in lines {
        let matches = replacement_matches(&line.text, query, &with, whole_words);
        plan.skipped += matches.len();
        let mut matches = matches.into_iter().peekable();
        // Where the segment starts in the line: its segments' words, joined by spaces.
        let mut start = 0;
        for id in &line.segment_ids {
            if matches.peek().is_none() {
                break;
            }
            let segment = segments
                .get(id)
                .ok_or_else(|| Error::InvalidInput("the transcript changed; reload".into()))?
                .ok_or_else(|| {
                    Error::InvalidInput("duplicate segment ID in transcript; reload".into())
                })?;
            let text = segment.text.trim();
            if text.is_empty() {
                continue;
            }
            let end = start + text.len();
            if line.text.get(start..end) != Some(text) {
                return Err(Error::InvalidInput("the transcript changed; reload".into()));
            }
            let (mut edited, mut copied, mut count) = (String::new(), start, 0);
            while let Some(found) = matches.next_if(|found| found.start < end) {
                // "1" is also found in "½", which holds more than a 1.
                let piece = found.start >= start
                    && found.end <= end
                    && fold_search_text(&line.text[found.clone()]) == query;
                if piece {
                    edited.push_str(&line.text[copied..found.start]);
                    edited.push_str(&with);
                    copied = found.end;
                    count += 1;
                }
            }
            edited.push_str(&line.text[copied..end]);
            start = end + 1;
            if count == 0 || twins[&text_position(segment, &segment.text)] > 1 {
                continue;
            }
            let Ok(text) = validate_transcript_text(&edited) else {
                continue;
            };
            plan.skipped -= count;
            if text != segment.text {
                planned.push((segment, text, count));
            }
        }
    }
    // Nor may an edit make its segment read like another one, edited or not.
    for (segment, text, _) in &planned {
        *twins.entry(text_position(segment, text)).or_default() += 1;
    }
    for (segment, text, count) in &planned {
        if twins[&text_position(segment, text)] > 1 {
            plan.skipped += count;
            continue;
        }
        plan.replaced += count;
        plan.edits.push(SegmentTextEdit {
            fingerprint: segment_fingerprint(segment),
            text: text.clone(),
        });
    }
    Ok(plan)
}

/// [`plan_text_replacement`] in every line of the saved transcript.
pub fn plan_meeting_replacement(
    meeting: &Meeting,
    find: &str,
    with: &str,
    whole_words: bool,
) -> Result<TextReplacement> {
    let lines = merge_lines(&transcript(
        meeting,
        &PeopleLookup::default(),
        &TranscriptFilter::default(),
    ));
    let query = fold_search_text(find.trim());
    plan_text_replacement(meeting, &lines, &query, with, whole_words)
}

/// Corrects `find` to `with` in the whole transcript in one write, refused
/// unless it makes the edits previewed as `revision`
/// ([`TextReplacement::revision`]).
#[allow(clippy::too_many_arguments)]
pub fn replace_transcript_text(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
    meeting_id: &MeetingId,
    find: &str,
    with: &str,
    whole_words: bool,
    revision: Option<&str>,
    model: Option<&str>,
) -> Result<TextReplacement> {
    let meeting = tx.load_meeting(meeting_id)?;
    let mut plan = plan_meeting_replacement(&meeting, find, with, whole_words)?;
    if let Some(revision) = revision
        && revision != plan.revision(&meeting)?
    {
        return Err(confirmation::changed());
    }
    if !plan.edits.is_empty() {
        let saved = edit_transcript_text(tx, index, meeting_id, &plan.edits, None, model)?;
        plan.followup_warnings = saved.followup_warnings;
    }
    Ok(plan)
}

/// Restores edited segments back to their stored `original_text`.
pub fn restore_transcript_text(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
    meeting_id: &MeetingId,
    fingerprints: &[SegmentFingerprint],
    fence: Option<&SpeakerFence>,
    model: Option<&str>,
) -> Result<EditTextOutcome> {
    if fingerprints.is_empty() {
        return Err(Error::InvalidInput("no transcript line given".into()));
    }
    apply_transcript_text_edits_inner(
        tx,
        index,
        meeting_id,
        &[],
        fingerprints,
        fence,
        model,
        "restoring transcript text",
    )
}

/// Validates and applies a combined batch of transcript restores and text edits
/// against a single meeting snapshot.
///
/// Every entry in `restore` and `edits` is validated (fingerprints, duplicates,
/// text bounds, non-empty line checks, and affected voiceprint/forget-fence
/// preflight) before anything is mutated, so a validation error leaves
/// `meeting.json` and the index untouched. Publication then writes the
/// combined result once via the library's normal `meeting.json`-then-index path.
pub fn apply_transcript_text_edits(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
    meeting_id: &MeetingId,
    edits: &[SegmentTextEdit],
    restore: &[SegmentFingerprint],
    fence: Option<&SpeakerFence>,
    model: Option<&str>,
) -> Result<EditTextOutcome> {
    if edits.is_empty() && restore.is_empty() {
        return Err(Error::InvalidInput(
            "give at least one entry in `edits` or `restore`".into(),
        ));
    }
    let action = if edits.is_empty() {
        "restoring transcript text"
    } else {
        "editing transcript text"
    };
    apply_transcript_text_edits_inner(tx, index, meeting_id, edits, restore, fence, model, action)
}

#[allow(clippy::too_many_arguments)]
fn apply_transcript_text_edits_inner(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
    meeting_id: &MeetingId,
    edits: &[SegmentTextEdit],
    restore: &[SegmentFingerprint],
    fence: Option<&SpeakerFence>,
    model: Option<&str>,
    action: &str,
) -> Result<EditTextOutcome> {
    let lib = tx.library().clone();
    let mut meeting = editable_meeting(tx, meeting_id, action, EditBusy::ExceptConfirmAndVectors)?;
    if let Some(fence) = fence {
        check_speaker_fence(&meeting, fence)?;
    }

    let mut normalized = Vec::with_capacity(edits.len());
    for edit in edits {
        normalized.push(validate_transcript_text_inner(&edit.text, true)?);
    }

    // Resolve and validate every restore and edit fingerprint against this single
    // snapshot before mutating or saving anything.
    let lookup = SegmentLookup::for_count(&meeting, restore.len() + edits.len());
    let mut all_segment_ids = Vec::with_capacity(restore.len() + edits.len());
    let mut seen_indices = BTreeSet::new();
    let mut resolved_plan: Vec<(usize, String)> = Vec::with_capacity(restore.len() + edits.len());

    for fp in restore {
        let idx = lookup.resolve_one(
            fp,
            &mut seen_indices,
            "duplicate segment in transcript edit",
        )?;
        let seg = &meeting.segments[idx];
        all_segment_ids.push(seg.id);
        if let Some(orig) = &seg.original_text {
            resolved_plan.push((idx, orig.clone()));
        }
    }

    for (edit, text) in edits.iter().zip(normalized) {
        let idx = lookup.resolve_one(
            &edit.fingerprint,
            &mut seen_indices,
            "duplicate segment in transcript edit",
        )?;
        all_segment_ids.push(meeting.segments[idx].id);
        resolved_plan.push((idx, text));
    }
    ensure_unique_segment_ids(&meeting, all_segment_ids.iter().copied())?;

    if resolved_plan.is_empty() {
        return Ok(EditTextOutcome {
            meeting_id: meeting.id,
            segments: all_segment_ids,
            changed: false,
            followup_warnings: Vec::new(),
        });
    }

    // Allow emptying a segment only when its merged displayed line still has at
    // least one non-empty segment after all restores and edits in this call apply.
    let new_text_by_idx: BTreeMap<usize, &str> = resolved_plan
        .iter()
        .map(|(idx, text)| (*idx, text.as_str()))
        .collect();
    let empties_text = new_text_by_idx.values().any(|text| text.is_empty());
    if empties_text {
        for run in chronological_line_runs(&meeting, true) {
            let empties_here = run
                .iter()
                .any(|idx| new_text_by_idx.get(idx).is_some_and(|t| t.is_empty()));
            if !empties_here {
                continue;
            }
            let any_non_empty = run.iter().any(|idx| {
                let text = new_text_by_idx
                    .get(idx)
                    .copied()
                    .unwrap_or_else(|| meeting.segments[*idx].text.trim());
                !text.is_empty()
            });
            if !any_non_empty {
                return Err(Error::InvalidInput(
                    "Transcript text can't be empty.".into(),
                ));
            }
        }
    }

    // Edits can exchange words at one span, but their final fingerprints
    // must still distinguish each changed segment from every other one.
    let destinations: HashMap<_, _> = resolved_plan
        .iter()
        .filter(|(i, text)| meeting.segments[*i].text != *text)
        .map(|(i, text)| (text_position(&meeting.segments[*i], text), *i))
        .collect();
    let mut has_non_empty_result = false;
    for (i, s) in meeting.segments.iter().enumerate() {
        let text = new_text_by_idx.get(&i).copied().unwrap_or(&s.text);
        has_non_empty_result |= !text.trim().is_empty();
        if destinations
            .get(&text_position(s, text))
            .is_some_and(|&other| other != i)
        {
            return Err(Error::InvalidInput(
                "the edit would create duplicate transcript segments".into(),
            ));
        }
    }
    if !has_non_empty_result {
        return Err(Error::InvalidInput(
            "Transcript text can't be empty.".into(),
        ));
    }

    // Emptied text also withdraws samples of the meeting's other lines.
    if empties_text {
        super::check_sample_owners(&lib, &meeting)?;
    }
    // Preflight voiceprint ownership for any person with line attributions on
    // the edited segments before writing.
    let mut affected_people = BTreeSet::new();
    for &(idx, _) in &resolved_plan {
        let old_fp = segment_fingerprint(&meeting.segments[idx]);
        for up in &meeting.utterance_people {
            if old_fp.matches_utterance(up) && up.live_decision.is_none() {
                affected_people.insert(up.person_id.clone());
            }
        }
    }
    let mut preflight_line_fps: std::collections::HashMap<PersonId, Vec<SegmentFingerprint>> =
        std::collections::HashMap::with_capacity(affected_people.len());
    for person in &affected_people {
        let prints = lib.load_voiceprints(person)?;
        validate_voiceprints_owner(person, &prints)?;
        let fps: Vec<SegmentFingerprint> = prints
            .embeddings
            .iter()
            .filter(|vp| vp.source.meeting_id.as_ref() == Some(meeting_id))
            .filter_map(|vp| vp.source.line.clone())
            .collect();
        preflight_line_fps.insert(person.clone(), fps);
        let _ = live_identity::forget_fence(&lib, person.as_str())?;
        if let Some(capture) = &mut tx.review_edit {
            capture.person(&lib, person)?;
        }
    }

    let mut rekeys = HashMap::new();
    let mut line_fp_updates: Vec<(PersonId, SegmentFingerprint, SegmentFingerprint)> = Vec::new();
    let mut rekeyed_utterances: Vec<UtterancePerson> = Vec::new();

    for &(idx, ref new_text) in &resolved_plan {
        let seg = &mut meeting.segments[idx];
        if seg.text == *new_text {
            continue;
        }
        let old_fp = segment_fingerprint(seg);
        match &seg.original_text {
            None => {
                seg.original_text = Some(seg.text.clone());
            }
            Some(orig) if orig == new_text => {
                seg.original_text = None;
            }
            Some(_) => {}
        }
        seg.words = realign_words(&seg.words, seg.start, seg.end, new_text);
        seg.text.clone_from(new_text);
        rekeys.insert(
            old_fp.key(),
            (!new_text.is_empty()).then(|| segment_fingerprint(seg)),
        );
    }

    if rekeys.is_empty() {
        return Ok(EditTextOutcome {
            meeting_id: meeting.id,
            segments: all_segment_ids,
            changed: false,
            followup_warnings: Vec::new(),
        });
    }

    // Match each original attribution once, even if its new fingerprint
    // is another edit's source (A -> B, B -> C).
    let before_utterance_people = rekeys
        .values()
        .any(Option::is_none)
        .then(|| meeting.utterance_people.clone());
    meeting.utterance_people.retain_mut(|up| {
        let Some(rekey) = rekeys.get(&up.fingerprint_key()) else {
            return true;
        };
        let Some(new_fp) = rekey else {
            return false;
        };
        let old_fp = SegmentFingerprint::from(&*up);
        up.text_sha256.clone_from(&new_fp.text_sha256);
        if up.live_decision.is_none() {
            // Editing text preserves the name, but cannot renew voice consent.
            if preflight_line_fps
                .get(&up.person_id)
                .is_some_and(|fps| fps.contains(&old_fp))
            {
                rekeyed_utterances.push(up.clone());
            }
            line_fp_updates.push((up.person_id.clone(), old_fp, new_fp.clone()));
        }
        true
    });

    // Voice samples follow the new words before the meeting is saved. If it
    // isn't, they go back.
    tx.begin_transcript_merge(meeting_id)?;
    let published = (|| {
        rekey_line_samples(tx, &meeting, line_fp_updates)?;
        if let Some(before) = &before_utterance_people {
            let _ = live_speaker::line_evidence_changed(tx, &mut meeting)?;
            let revision = TranscriptRevision::capture(&meeting)?;
            let _ = withdraw_line_samples(tx, before, &meeting, Some(&revision))?;
        }
        mark_generated_stale(&mut meeting);
        // A replacement job must not bypass the sample cap on pending merge work.
        let requests = match model {
            Some(model) => {
                line_confirmation_requests(tx, &meeting, model, rekeyed_utterances.iter(), true)?
            }
            None => Vec::new(),
        };
        publish_with_confirmations(tx, index, &mut meeting, requests)
    })();
    let (_, followup_warnings) = tx.finish_transcript_merge(published)?;

    Ok(EditTextOutcome {
        meeting_id: meeting.id,
        segments: all_segment_ids,
        changed: true,
        followup_warnings,
    })
}

/// Keep the sample ID and any review decisions in sync with a spelling edit,
/// including evidence learned after the edit's Undo receipt was captured.
pub(super) fn rekey_line_samples(
    tx: &mut WriteTx<'_>,
    meeting: &Meeting,
    line_fp_updates: Vec<(PersonId, SegmentFingerprint, SegmentFingerprint)>,
) -> Result<()> {
    let origin = schema::VoiceprintOrigin::of_meeting(meeting);
    let mut by_person: BTreeMap<PersonId, Vec<(SegmentFingerprint, SegmentFingerprint)>> =
        BTreeMap::new();
    for (person, old_fp, new_fp) in line_fp_updates {
        by_person.entry(person).or_default().push((old_fp, new_fp));
    }
    for (person, pairs) in by_person {
        let mut prints = tx.library().load_voiceprints(&person)?;
        validate_voiceprints_owner(&person, &prints)?;
        let rekey = |prints: &mut schema::Voiceprints| {
            let mut id_renames: Vec<(String, String)> = Vec::new();
            for print in &mut prints.embeddings {
                if print.source.meeting_id.as_ref() == Some(&meeting.id)
                    && let Some(line) = &mut print.source.line
                    && let Some((_, new_fp)) = pairs.iter().find(|(old_fp, _)| old_fp == line)
                {
                    let old_id = print.id.clone();
                    *line = new_fp.clone();
                    let new_id = print.source.id_for(&person, &print.model, origin);
                    print.id.clone_from(&new_id);
                    if old_id != new_id {
                        id_renames.push((old_id, new_id));
                    }
                }
            }
            if !id_renames.is_empty() {
                let mut seen = BTreeSet::new();
                prints.embeddings.retain(|vp| seen.insert(vp.id.clone()));
            }
            id_renames
        };
        let id_renames = rekey(&mut prints);
        if !id_renames.is_empty() {
            tx.save_voiceprints(&prints)?;
            identity_checks::rename_sample_kept_checks(tx, &person, &id_renames)?;
            if let Some(capture) = &mut tx.review_edit {
                capture.rekey_line_samples(&person, rekey);
            }
        }
    }
    Ok(())
}

// ---- Speech-turn splitting ----

/// Where the second half of a split turn goes.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum SplitSpeakerTarget {
    /// Create a new unnamed speaker on the same track (`Voice N`).
    #[default]
    NewSpeaker,
    /// Move the second half to an existing speaker on the same track.
    Speaker { speaker_id: SpeakerId },
}

/// The exact segment and word boundary where a split cuts.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SegmentSplitPoint {
    pub fingerprint: SegmentFingerprint,
    /// Zero-based word index where the second half starts (`1 <= word_index < word_count`).
    pub word_index: usize,
    /// Optional explicit timestamp (seconds) when the segment has no word timings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub split_at_s: Option<f64>,
}

/// Request to split a transcript segment (and/or move trailing segments of the
/// same merged line) into a separate turn owned by another speaker.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SplitSegmentSpec {
    /// Segment to split in two; `None` when splitting cleanly between two
    /// existing segments of a merged line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub split_segment: Option<SegmentSplitPoint>,
    /// Subsequent segments from the same merged line that move with the second turn.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trailing_fingerprints: Vec<SegmentFingerprint>,
    /// Target speaker for the second turn (default: new speaker on the same track).
    #[serde(default)]
    pub target: SplitSpeakerTarget,
    /// Optional speaker fence from the caller's view.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fence: Option<SpeakerFence>,
}

/// Result of [`split_transcript_line`].
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SplitOutcome {
    pub meeting_id: MeetingId,
    /// The split segment that stayed in the first turn (keeps its original ID).
    pub left_segment_id: Option<u32>,
    /// Segment IDs now belonging to the second turn.
    pub right_segment_ids: Vec<u32>,
    /// Original shown speaker of the split line, if any.
    pub original_speaker: Option<SpeakerId>,
    /// Shown speaker now owning the second turn.
    pub new_speaker: SpeakerId,
    /// Whether a new speaker was added to `meeting.speakers`.
    pub speaker_created: bool,
    /// Timestamp (seconds) where the second turn starts.
    pub split_at_s: f64,
    /// Contaminated voiceprints withdrawn from the original speaker's person.
    pub voiceprints_withdrawn: usize,
    /// Whether a background centroid/voice-learning refresh job was queued.
    pub reembed_queued: bool,
    /// Problems with follow-up work after the split was published.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub followup_warnings: Vec<&'static str>,
}

/// Unique queue key for a post-split confirmation refresh so a still-running
/// pre-split confirmation job for the same speaker can never swallow it.
pub fn reconfirm_job_key(
    meeting_id: &MeetingId,
    speaker_id: SpeakerId,
    person_id: &PersonId,
    model: &str,
) -> String {
    format!(
        "{meeting_id}/reconfirm/{speaker_id}/{person_id}/{model}/{:032x}",
        rand::random::<u128>()
    )
}

/// Queue input (`CONFIRM_KIND`) to recompute clean centroids for specific
/// speakers of a meeting (e.g. after a split) and trigger identity reevaluation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SpeakerCentroidsInput {
    pub meeting_id: MeetingId,
    pub model: String,
    pub speaker_namespace: String,
    pub speakers: Vec<SpeakerId>,
    /// Covers speakers that were unnamed both at enqueue and after a forget.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub speaker_forget_revisions: BTreeMap<SpeakerId, String>,
    /// Per-speaker `(person_id, forget_fence)` captured for speakers that were
    /// already named when the job was queued, so `forget-voice` / `forget-person`
    /// running meanwhile blocks rebuilding a forgotten centroid.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub forget_fences: BTreeMap<SpeakerId, (PersonId, String)>,
    /// Library-wide forget fences (`people/.forgotten/`) captured at enqueue time,
    /// protecting speakers that are confirmed and then forgotten before commit.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub person_forget_fences: BTreeMap<PersonId, String>,
    /// Confirmed speakers whose centroids were cleared by this edit and should
    /// queue a fresh confirmation job immediately after their clean centroid saves.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub reconfirm_speakers: BTreeMap<SpeakerId, (PersonId, String)>,
    /// Live-promotion timestamps for confirmed speakers carried in
    /// [`Self::reconfirm_speakers`] so background confirmation preserves
    /// `LiveConfirmation` provenance and fences.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub reconfirm_live_promotions: BTreeMap<SpeakerId, chrono::DateTime<chrono::FixedOffset>>,
}

/// Shared word-span interpolation used by [`realign_words`],
/// [`line_word_slots`], [`fit_words_in_span`], and [`split_segment_at_word`].
fn interpolated_word_bounds(
    seg_start: f64,
    seg_end: f64,
    tokens: &[&str],
) -> impl Iterator<Item = (f64, f64)> + use<> {
    let weights: Vec<usize> = tokens.iter().map(|t| t.chars().count().max(1)).collect();
    let total: usize = weights.iter().sum::<usize>().max(1);
    let span = (seg_end - seg_start).max(0.0);
    let mut cursor = 0usize;
    weights.into_iter().map(move |weight| {
        let start = seg_start + span * (cursor as f64 / total as f64);
        cursor += weight;
        let end = if cursor == total {
            seg_end
        } else {
            seg_start + span * (cursor as f64 / total as f64)
        };
        (start, end.max(start))
    })
}

/// Clamps or proportionally rescales `words` so every word lies inside
/// `[start, end]` in monotonic order.
fn fit_words_in_span(words: &mut [Word], start: f64, end: f64) {
    if words.is_empty() {
        return;
    }
    let lo = start.min(end);
    let hi = start.max(end);
    let in_bounds = words
        .iter()
        .all(|w| w.start >= lo && w.end <= hi && w.end >= w.start);
    if in_bounds {
        return;
    }
    let tok_refs: Vec<&str> = words.iter().map(|w| w.text.as_str()).collect();
    let bounds = interpolated_word_bounds(lo, hi, &tok_refs);
    for (w, (ws, we)) in words.iter_mut().zip(bounds) {
        w.start = ws;
        w.end = we;
    }
}

/// One displayed word in a merged `TranscriptLine`, used by the split UI and
/// [`plan_line_split`].
#[derive(Clone, Debug, PartialEq)]
pub struct LineWordSlot {
    pub segment_id: u32,
    /// Zero-based word index within `segment_id`.
    pub word_index: usize,
    pub text: String,
    pub start: f64,
    pub end: f64,
}

/// Expands a `TranscriptLine`'s segments into its ordered word slots with
/// exact or interpolated timestamps, skipping any missing segment IDs.
pub fn line_word_slots(meeting: &Meeting, segment_ids: &[u32]) -> Vec<LineWordSlot> {
    let indices: Vec<usize> = crate::transcript::segment_positions(meeting, segment_ids)
        .into_iter()
        .flatten()
        .collect();
    line_word_slots_at(meeting, &indices)
}

/// Expands already-resolved segment positions into ordered word slots.
pub fn line_word_slots_at(meeting: &Meeting, seg_indices: &[usize]) -> Vec<LineWordSlot> {
    let mut slots = Vec::new();
    for seg in seg_indices
        .iter()
        .filter_map(|&idx| meeting.segments.get(idx))
    {
        let tokens: Vec<&str> = seg.text.split_whitespace().collect();
        if tokens.is_empty() {
            continue;
        }
        if seg.words.len() == tokens.len() {
            for (i, (tok, w)) in tokens.iter().zip(&seg.words).enumerate() {
                slots.push(LineWordSlot {
                    segment_id: seg.id,
                    word_index: i,
                    text: (*tok).to_owned(),
                    start: w.start.clamp(seg.start, seg.end),
                    end: w.end.clamp(seg.start, seg.end),
                });
            }
        } else {
            for (i, (tok, (start, end))) in tokens
                .iter()
                .zip(interpolated_word_bounds(seg.start, seg.end, &tokens))
                .enumerate()
            {
                slots.push(LineWordSlot {
                    segment_id: seg.id,
                    word_index: i,
                    text: (*tok).to_owned(),
                    start,
                    end,
                });
            }
        }
    }
    slots
}

/// Plans a [`SplitSegmentSpec`] for splitting a merged `TranscriptLine`
/// (`segment_ids`) right before `flat_word_index` in [`line_word_slots`].
pub fn plan_line_split(
    meeting: &Meeting,
    segment_ids: &[u32],
    flat_word_index: usize,
    target: SplitSpeakerTarget,
) -> Result<SplitSegmentSpec> {
    super::attribution::require_speaker_assignments(meeting)?;
    if segment_ids.is_empty() {
        return Err(Error::InvalidInput("no transcript line given".into()));
    }
    let seg_indices = resolve_segment_indices(meeting, segment_ids)?;
    if seg_indices.len() > 1 {
        let line_runs = chronological_line_runs(meeting, false);
        let contiguous = line_runs.iter().any(|run| {
            run.windows(seg_indices.len())
                .any(|window| window == seg_indices.as_slice())
        });
        if !contiguous {
            return Err(Error::InvalidInput(
                "All segments in a split must be consecutive segments of the same transcript line."
                    .into(),
            ));
        }
    }
    let slots = line_word_slots_at(meeting, &seg_indices);
    if slots.len() < 2 {
        return Err(Error::InvalidInput(
            "Need at least two words to split a transcript line.".into(),
        ));
    }
    if flat_word_index == 0 || flat_word_index >= slots.len() {
        return Err(Error::InvalidInput(
            "Choose a word after the first word to split the line.".into(),
        ));
    }
    let chosen = &slots[flat_word_index];
    let seg_pos = segment_ids
        .iter()
        .position(|&id| id == chosen.segment_id)
        .ok_or_else(|| Error::InvalidInput("the transcript changed; reload".into()))?;
    let (split_segment, trailing_start) = if chosen.word_index == 0 {
        (None, seg_pos)
    } else {
        (
            Some(SegmentSplitPoint {
                fingerprint: segment_fingerprint(&meeting.segments[seg_indices[seg_pos]]),
                word_index: chosen.word_index,
                split_at_s: None,
            }),
            seg_pos + 1,
        )
    };
    let trailing_fingerprints = seg_indices[trailing_start..]
        .iter()
        .map(|&idx| segment_fingerprint(&meeting.segments[idx]))
        .collect();
    Ok(SplitSegmentSpec {
        split_segment,
        trailing_fingerprints,
        target,
        fence: Some(SpeakerFence::of(meeting)),
    })
}

/// A moved line loses its previous correction. Settle every recording-time
/// decision claiming its audio so a background recheck cannot add it back.
fn clear_moved_lines(meeting: &mut Meeting, moved_fps: &[SegmentFingerprint]) {
    let mut overridden: BTreeSet<u64> = BTreeSet::new();
    meeting.utterance_people.retain(|up| {
        if moved_fps.iter().any(|fp| fp.matches_utterance(up)) {
            overridden.extend(up.live_decision);
            false
        } else {
            true
        }
    });
    overridden.extend(
        meeting
            .live_attributions
            .iter()
            .filter(|a| super::attribution::claims_any_line(a, moved_fps))
            .map(|a| a.decision),
    );
    for a in &mut meeting.live_attributions {
        if overridden.contains(&a.decision) {
            a.user_override = true;
        }
    }
}

/// Splits a speech turn into two segments/turns with separate speakers,
/// isolating clean audio ranges, withdrawing contaminated voiceprints, and
/// queuing background embedding refreshes.
pub fn split_transcript_line(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
    meeting_id: &MeetingId,
    spec: &SplitSegmentSpec,
    model: &str,
) -> Result<SplitOutcome> {
    if spec.split_segment.is_none() && spec.trailing_fingerprints.is_empty() {
        return Err(Error::InvalidInput(
            "Supply a segment split point or trailing segments to split.".into(),
        ));
    }
    let lib = tx.library().clone();
    let before_meeting = editable_meeting(
        tx,
        meeting_id,
        "splitting a transcript line",
        EditBusy::ExceptConfirmAndVectors,
    )?;
    super::attribution::require_speaker_assignments(&before_meeting)?;
    if let Some(fence) = &spec.fence {
        check_speaker_fence(&before_meeting, fence)?;
    }
    let mut meeting = before_meeting.clone();

    // Resolve all referenced segments and validate consistency.
    let lookup = SegmentLookup::for_count(
        &meeting,
        usize::from(spec.split_segment.is_some()) + spec.trailing_fingerprints.len(),
    );
    let mut seen_indices = BTreeSet::new();
    let split_idx = match &spec.split_segment {
        Some(point) => Some(lookup.resolve_one(
            &point.fingerprint,
            &mut seen_indices,
            "duplicate segment in transcript split",
        )?),
        None => None,
    };
    let mut trailing_indices = Vec::with_capacity(spec.trailing_fingerprints.len());
    for fp in &spec.trailing_fingerprints {
        trailing_indices.push(lookup.resolve_one(
            fp,
            &mut seen_indices,
            "duplicate segment in transcript split",
        )?);
    }

    // Verify one track, one shown speaker, no overlapping speech, and that all
    // affected segments form an ordered, contiguous slice of one displayed line.
    let mut affected_indices = Vec::with_capacity(trailing_indices.len() + 1);
    if let Some(idx) = split_idx {
        affected_indices.push(idx);
    }
    affected_indices.extend_from_slice(&trailing_indices);
    ensure_unique_segment_ids(
        &meeting,
        affected_indices.iter().map(|&idx| meeting.segments[idx].id),
    )?;

    let first_idx = affected_indices[0];
    let track = meeting.segments[first_idx].track.clone();
    let orig_shown = meeting.segments[first_idx]
        .speaker
        .map(|id| effective_speaker(&meeting, id));
    for &idx in &affected_indices {
        let seg = &meeting.segments[idx];
        if !seg.speech_overlap.is_empty() {
            return Err(Error::InvalidInput(
                "Overlapping speech lines can't be split.".into(),
            ));
        }
        if seg.track != track {
            return Err(Error::InvalidInput(
                "All segments in a split must come from the same audio track.".into(),
            ));
        }
        let shown = seg.speaker.map(|id| effective_speaker(&meeting, id));
        if shown != orig_shown {
            return Err(Error::InvalidInput(
                "All segments in a split must belong to the same speaker.".into(),
            ));
        }
    }
    if affected_indices.len() > 1 {
        let line_runs = chronological_line_runs(&meeting, false);
        let contiguous_in_line = line_runs.iter().any(|run| {
            run.windows(affected_indices.len())
                .any(|window| window == affected_indices.as_slice())
        });
        if !contiguous_in_line {
            return Err(Error::InvalidInput(
                "All segments in a split must be consecutive segments of the same transcript line."
                    .into(),
            ));
        }
    }

    // If moving whole segments (no intra-segment split) to a brand-new speaker,
    // require at least one other segment to remain on the original speaker so we
    // never leave a hollow speaker behind.
    if split_idx.is_none()
        && matches!(spec.target, SplitSpeakerTarget::NewSpeaker)
        && let Some(shown) = orig_shown
    {
        let remaining = meeting
            .segments
            .iter()
            .enumerate()
            .filter(|(i, s)| {
                !seen_indices.contains(i)
                    && !s.text.trim().is_empty()
                    && s.speaker
                        .is_some_and(|id| effective_speaker(&meeting, id) == shown)
            })
            .count();
        if remaining == 0 {
            return Err(Error::InvalidInput(
                "Can't move all of a speaker's lines to a new voice; split inside a line or choose another speaker.".into(),
            ));
        }
    }

    // Resolve destination speaker.
    let (target_speaker_id, speaker_created) = match spec.target {
        SplitSpeakerTarget::NewSpeaker => {
            let next_num = max_referenced_speaker_number(&meeting)
                .checked_add(1)
                .ok_or_else(|| Error::InvalidInput("too many speakers in meeting".into()))?;
            (SpeakerId::new(next_num)?, true)
        }
        SplitSpeakerTarget::Speaker { speaker_id } => {
            if meeting.speaker(speaker_id).is_none() {
                return Err(super::speaker_not_found(meeting_id, speaker_id));
            }
            let effective = effective_speaker(&meeting, speaker_id);
            let target_speaker = meeting
                .speaker(effective)
                .ok_or_else(|| super::speaker_not_found(meeting_id, effective))?;
            if target_speaker.track != track {
                return Err(Error::InvalidInput(format!(
                    "Speaker {effective} is on another audio track."
                )));
            }
            if Some(effective) == orig_shown {
                return Err(Error::InvalidInput(
                    "Choose a different speaker for the second part.".into(),
                ));
            }
            (effective, false)
        }
    };

    // Perform pure split calculation before preflighting people/writes.
    let next_seg_id = meeting
        .segments
        .iter()
        .map(|s| s.id)
        .max()
        .unwrap_or(0)
        .checked_add(1)
        .ok_or_else(|| Error::InvalidInput("too many segments in meeting".into()))?;

    let split_result = match (split_idx, &spec.split_segment) {
        (Some(idx), Some(point)) => {
            let orig = &meeting.segments[idx];
            let (left, mut right, split_at) =
                split_segment_at_word(orig, point.word_index, point.split_at_s, next_seg_id)?;
            right.speaker = Some(target_speaker_id);
            Some((idx, orig.clone(), left, right, split_at))
        }
        _ => None,
    };

    // Collect every original raw speaker and time range removed from them.
    let mut removed_by_speaker: BTreeMap<SpeakerId, Vec<(f64, f64)>> = BTreeMap::new();
    let mut added_by_speaker: BTreeMap<SpeakerId, Vec<(f64, f64)>> = BTreeMap::new();
    let mut lost_talk_by_speaker: BTreeMap<SpeakerId, f64> = BTreeMap::new();
    let mut gained_talk_s: f64 = 0.0;

    if let Some((_, ref orig, ref left, ref right, _)) = split_result {
        let right_len = (right.end - right.start).max(0.0);
        gained_talk_s += right_len;
        if let Some(sp) = orig.speaker {
            let lost_len = ((orig.end - orig.start) - (left.end - left.start)).max(0.0);
            *lost_talk_by_speaker.entry(sp).or_default() += lost_len;
            if orig.end > left.end {
                removed_by_speaker
                    .entry(sp)
                    .or_default()
                    .push((left.end, orig.end));
            }
            if right.end > right.start {
                added_by_speaker
                    .entry(sp)
                    .or_default()
                    .push((right.start, right.end));
            }
        }
    }
    for &idx in &trailing_indices {
        let seg = &meeting.segments[idx];
        let dur = (seg.end - seg.start).max(0.0);
        gained_talk_s += dur;
        if let Some(sp) = seg.speaker {
            *lost_talk_by_speaker.entry(sp).or_default() += dur;
            if seg.end > seg.start {
                removed_by_speaker
                    .entry(sp)
                    .or_default()
                    .push((seg.start, seg.end));
                added_by_speaker
                    .entry(sp)
                    .or_default()
                    .push((seg.start, seg.end));
            }
        }
    }

    // Collect the people to preflight before writing voiceprints.
    let mut people_to_check: BTreeSet<PersonId> = BTreeSet::new();
    let mut candidate_speakers: BTreeSet<SpeakerId> = removed_by_speaker.keys().copied().collect();
    if let Some(shown) = orig_shown {
        candidate_speakers.insert(shown);
    }
    let forgotten = forgotten_speakers(
        &lib,
        &before_meeting,
        model,
        candidate_speakers
            .iter()
            .copied()
            .chain([target_speaker_id]),
    )?;
    let owners = speech_sample_owners(&lib, &before_meeting, &candidate_speakers, None)?;
    people_to_check.extend(owners.iter().map(|o| o.person.clone()));
    // Also capture an existing target speaker's person so Undo can withdraw
    // confirmation samples learned from the newly moved speech.
    if !speaker_created
        && let Some(person) = meeting
            .speaker(target_speaker_id)
            .and_then(Speaker::named_person)
    {
        people_to_check.insert(person.clone());
    }
    for up in &meeting.utterance_people {
        if up.live_decision.is_none() {
            people_to_check.insert(up.person_id.clone());
        }
    }
    // Apply segment mutations.
    let mut right_segment_ids = Vec::new();
    let left_segment_id = split_result.as_ref().map(|(_, _, left, _, _)| left.id);
    let split_at_s = match &split_result {
        Some((_, _, _, _, t)) => *t,
        None => trailing_indices
            .iter()
            .map(|&i| meeting.segments[i].start)
            .fold(f64::INFINITY, f64::min),
    };

    for &idx in &trailing_indices {
        meeting.segments[idx].speaker = Some(target_speaker_id);
        right_segment_ids.push(meeting.segments[idx].id);
    }
    if let Some((idx, _, left, right, _)) = split_result.clone() {
        right_segment_ids.insert(0, right.id);
        meeting.segments[idx] = left;
        meeting.segments.insert(idx + 1, right);
    }

    // Update speakers: create target if new, carve clean_speech & talk_s, clear
    // contaminated centroids and stale voice auto-names/suggestions.
    if speaker_created {
        meeting
            .speakers
            .push(Speaker::new(target_speaker_id, &track));
    }

    let mut carved_clean: Vec<[f64; 2]> = Vec::new();
    let mut speakers_to_reembed: BTreeSet<SpeakerId> = BTreeSet::new();

    for (&sp_id, removed_spans) in &removed_by_speaker {
        if let Some(orig_before) = before_meeting.speaker(sp_id)
            && let Some(added_spans) = added_by_speaker.get(&sp_id)
        {
            carved_clean.extend(intersect_ranges(&orig_before.clean_speech, added_spans));
        }
        if let Some(sp) = meeting.speaker_mut(sp_id) {
            sp.clean_speech = subtract_ranges(&sp.clean_speech, removed_spans);
            let lost = lost_talk_by_speaker.get(&sp_id).copied().unwrap_or(0.0);
            sp.talk_s = (sp.talk_s - lost).max(0.0);
            if centroid_is_contaminated(sp.centroid.as_ref(), removed_spans) {
                drop_contaminated_identity(sp);
                speakers_to_reembed.insert(sp_id);
            }
        }
    }

    // If the split moved any spans from a grouped line (including mixed kept +
    // member runs or member-only runs), apply the full removed union to the
    // shown speaker's clean speech and centroid, transferring only actual added
    // ranges so intra-segment gaps stay out and raw talk time is charged once.
    let all_removed: Vec<(f64, f64)> = removed_by_speaker.values().flatten().copied().collect();
    let all_added: Vec<(f64, f64)> = added_by_speaker.values().flatten().copied().collect();
    if let Some(shown) = orig_shown
        && !all_removed.is_empty()
    {
        if !all_added.is_empty()
            && let Some(orig_before) = before_meeting.speaker(shown)
        {
            carved_clean.extend(intersect_ranges(&orig_before.clean_speech, &all_added));
        }
        if let Some(sp) = meeting.speaker_mut(shown) {
            sp.clean_speech = subtract_ranges(&sp.clean_speech, &all_removed);
            if centroid_is_contaminated(sp.centroid.as_ref(), &all_removed) {
                drop_contaminated_identity(sp);
                speakers_to_reembed.insert(shown);
            }
        }
    }

    if let Some(target_sp) = meeting.speaker_mut(target_speaker_id) {
        let mut combined = std::mem::take(&mut target_sp.clean_speech);
        combined.extend(carved_clean);
        target_sp.clean_speech = merge_ranges(combined);
        target_sp.talk_s += gained_talk_s;
        if target_sp.centroid.is_none() {
            speakers_to_reembed.insert(target_speaker_id);
        }
    }

    // Update utterance_people: keep attribution on left half of split segment
    // with its new fingerprint; drop attributions on moved trailing segments.
    let before_utterance_people = meeting.utterance_people.clone();
    let mut left_attributed: Option<UtterancePerson> = None;
    if let Some((_, ref orig, ref left, _, _)) = split_result {
        let orig_fp = segment_fingerprint(orig);
        let left_fp = segment_fingerprint(left);
        for up in &mut meeting.utterance_people {
            if orig_fp.matches_utterance(up) {
                up.start = left_fp.start;
                up.end = left_fp.end;
                up.text_sha256.clone_from(&left_fp.text_sha256);
                if up.live_decision.is_none()
                    && line_learning_authorized(
                        &lib,
                        &before_meeting,
                        model,
                        std::slice::from_ref(&orig_fp),
                        &up.person_id,
                    )?
                {
                    if let Some(capture) = &mut tx.review_edit {
                        capture.mark_explicit_line_consent(&lib, &up.person_id)?;
                    }
                    left_attributed = Some(up.clone());
                }
            }
        }
    }
    let mut moved_fps = spec.trailing_fingerprints.clone();
    if let Some((_, _, _, right, _)) = &split_result {
        moved_fps.push(segment_fingerprint(right));
    }
    clear_moved_lines(&mut meeting, &moved_fps);
    meeting.utterance_people.sort_by(|a, b| {
        a.start
            .total_cmp(&b.start)
            .then(a.track.cmp(&b.track))
            .then(a.end.total_cmp(&b.end))
    });

    if !meeting.live_attributions.is_empty() {
        live_identity::recheck_meeting(&lib, &mut meeting)?;
        // A shared decision can also retract another speaker's promotion.
        let mut affected = BTreeSet::new();
        live_speaker::include_changed_live_speakers(&before_meeting, &meeting, &mut affected);
        for id in affected {
            if let Some(person) = before_meeting.speaker(id).and_then(Speaker::named_person) {
                people_to_check.insert(person.clone());
            }
        }
    }
    for person in &people_to_check {
        let prints = lib.load_voiceprints(person)?;
        validate_voiceprints_owner(person, &prints)?;
        if let Some(capture) = &mut tx.review_edit {
            capture.person(&lib, person)?;
        }
    }

    tx.begin_transcript_merge(meeting_id)?;
    let result = (|| -> Result<SplitOutcome> {
        // Revalidate live promotions and speaker identity conflicts against the new lines.
        let _ = live_speaker::line_evidence_changed(tx, &mut meeting)?;

        // Capture publication revision after meeting state changes (used by learning/confirm jobs).
        let revision = TranscriptRevision::capture(&meeting)?;

        // Withdraw any line samples whose audio/attribution changed.
        let _ = withdraw_line_samples(tx, &before_utterance_people, &meeting, Some(&revision))?;

        // Withdraw contaminated speaker voiceprints from original speaker(s)'s person(s).
        let mut voiceprints_withdrawn = 0usize;
        let mut reconfirm_speakers: BTreeSet<(SpeakerId, PersonId)> = BTreeSet::new();

        for owner in &owners {
            let sp_id = owner.speaker;
            let person_id = &owner.person;
            let auto_id = unique_weak_sample_id(&before_meeting, sp_id, person_id)?;
            let mut prints = lib.load_voiceprints(person_id)?;
            let mut removed_ids = BTreeSet::new();
            let mut affected_models = BTreeSet::new();
            prints.embeddings.retain(|vp| {
                let contaminated = sample_of_speaker(vp, &before_meeting, sp_id, auto_id.as_ref())
                    && (vp.source.ranges.is_empty()
                        || ranges_overlap_any(vp.source.audio_ranges(), &all_removed));
                if contaminated {
                    removed_ids.insert(vp.id.clone());
                    affected_models.insert(vp.model.clone());
                }
                !contaminated
            });
            if !removed_ids.is_empty() {
                voiceprints_withdrawn += removed_ids.len();
                for m in affected_models {
                    learning::request_for_publication(tx, &m, &revision)?;
                }
                tx.save_voiceprints(&prints)?;
                identity_checks::clear_sample_kept_checks(tx, person_id, &removed_ids)?;
            }
        }

        // A previous edit can still be waiting for either stage of learning.
        // Replace the stale request even when this split withdrew no sample itself.
        for id in candidate_speakers
            .iter()
            .copied()
            .chain([target_speaker_id])
        {
            if let Some(sp) = meeting.speaker(id)
                && has_eligible_turn(&meeting, id)
            {
                if sp.centroid.is_none() {
                    speakers_to_reembed.insert(id);
                }
                if sp.assignment == Assignment::Confirmed
                    && let Some(pid) = sp.named_person()
                {
                    reconfirm_speakers.insert((id, pid.clone()));
                }
            }
        }

        speakers_to_reembed.retain(|id| !forgotten.contains(id));
        reconfirm_speakers.retain(|(id, _)| !forgotten.contains(id));

        meeting.set_generated_stale();
        let mut requests = Vec::new();
        if meeting
            .recording
            .as_ref()
            .is_some_and(|r| r.state == RecordingState::Available)
        {
            requests = speaker_refresh_requests(
                tx,
                &meeting,
                model,
                &revision,
                speakers_to_reembed,
                reconfirm_speakers,
            )?;
            requests.extend(line_confirmation_requests(
                tx,
                &meeting,
                model,
                left_attributed.iter(),
                true,
            )?);
        }
        let (reembed_queued, followup_warnings) =
            publish_with_confirmations(tx, index, &mut meeting, requests)?;
        Ok(SplitOutcome {
            meeting_id: meeting.id,
            left_segment_id,
            right_segment_ids,
            original_speaker: orig_shown,
            new_speaker: target_speaker_id,
            speaker_created,
            split_at_s,
            voiceprints_withdrawn,
            reembed_queued,
            followup_warnings,
        })
    })();
    tx.finish_transcript_merge(result)
}

// The meeting rename commits the edit and its follow-ups together. Failures
// after that point must still return a receipt to the session's Undo stack.
pub(super) fn publish_with_confirmations(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
    meeting: &mut Meeting,
    requests: Vec<queue::ConfirmationRequest>,
) -> Result<(bool, Vec<&'static str>)> {
    let has_requests = !requests.is_empty();
    meeting.pending_confirmations.extend(requests);
    let mut followup_warnings = super::publish_and_index(tx, index, meeting)?;
    let reembed_queued = match queue::dispatch_confirmations(tx, meeting) {
        Ok(()) => has_requests,
        Err(error) => {
            tracing::warn!(
                code = error.code(),
                "transcript edit saved; confirmation requests will retry"
            );
            followup_warnings.push("voice_refresh_pending");
            false
        }
    };

    Ok((reembed_queued, followup_warnings))
}

// ---- Merging adjacent lines ----

/// Which of two adjacent displayed lines keeps its speaker and line attribution.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeKeep {
    /// The earlier line's speaker and attribution win (default).
    #[default]
    First,
    /// The later line's speaker and attribution win.
    Second,
}

/// Request to merge two adjacent displayed lines into one by giving the moved
/// line's segments the kept line's speaker and line attribution.
///
/// Segments are only reassigned: IDs, word timings, `original_text` and voice
/// sample spans stay intact.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MergeLinesSpec {
    /// Every non-empty segment of the earlier displayed line, in order.
    pub first: Vec<SegmentFingerprint>,
    /// Every non-empty segment of the following displayed line, in order.
    pub second: Vec<SegmentFingerprint>,
    #[serde(default)]
    pub keep: MergeKeep,
    /// Line correction the earlier line shows (`None`: none).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_person: Option<PersonId>,
    /// Line correction the later line shows (`None`: none).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub second_person: Option<PersonId>,
    /// [`speaker_revision`](super::speaker_revision) of each shown speaker, as read.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub speaker_revisions: BTreeMap<SpeakerId, String>,
    /// Optional speaker fence from the caller's view.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fence: Option<SpeakerFence>,
}

impl MergeLinesSpec {
    /// Like [`Self::ordered`], ordered against `meeting`'s displayed line runs
    /// so adjacent lines sharing a `start` timestamp break ties by segment ID.
    pub fn joining_in(
        meeting: &Meeting,
        into: Vec<SegmentFingerprint>,
        from: Vec<SegmentFingerprint>,
        into_person: Option<PersonId>,
        from_person: Option<PersonId>,
        speaker_revisions: BTreeMap<SpeakerId, String>,
        fence: Option<SpeakerFence>,
    ) -> Self {
        let into_first = Self::into_precedes_from(meeting, &into, &from)
            .unwrap_or_else(|| Self::into_precedes_from_starts(&into, &from));
        Self::ordered(
            into,
            from,
            into_person,
            from_person,
            speaker_revisions,
            fence,
            into_first,
        )
    }

    fn into_precedes_from(
        meeting: &Meeting,
        into: &[SegmentFingerprint],
        from: &[SegmentFingerprint],
    ) -> Option<bool> {
        let indices = SegmentLookup::for_count(meeting, into.len() + from.len());
        let runs = chronological_line_runs(meeting, false);
        let resolve = |fps: &[SegmentFingerprint]| -> Option<usize> {
            let indices = indices.resolve_unique(fps).ok()?;
            runs.iter().position(|run| *run == indices)
        };
        Some(resolve(into)? <= resolve(from)?)
    }

    fn into_precedes_from_starts(into: &[SegmentFingerprint], from: &[SegmentFingerprint]) -> bool {
        match (into.first(), from.first()) {
            (Some(i), Some(f)) => i.start.total_cmp(&f.start).is_le(),
            _ => true,
        }
    }

    fn ordered(
        into: Vec<SegmentFingerprint>,
        from: Vec<SegmentFingerprint>,
        into_person: Option<PersonId>,
        from_person: Option<PersonId>,
        speaker_revisions: BTreeMap<SpeakerId, String>,
        fence: Option<SpeakerFence>,
        into_first: bool,
    ) -> Self {
        let (first, second, first_person, second_person, keep) = if into_first {
            (into, from, into_person, from_person, MergeKeep::First)
        } else {
            (from, into, from_person, into_person, MergeKeep::Second)
        };
        Self {
            first,
            second,
            keep,
            first_person,
            second_person,
            speaker_revisions,
            fence,
        }
    }
}

/// Result of [`merge_transcript_lines`].
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct MergeLinesOutcome {
    pub meeting_id: MeetingId,
    /// Shown speaker of the merged line.
    pub speaker: SpeakerId,
    /// Segment IDs given the kept line's speaker and attribution.
    pub moved_segment_ids: Vec<u32>,
    /// Shown speaker of the moved line before the merge.
    pub previous_speaker: SpeakerId,
    /// Whether the previous speaker was left without lines and removed.
    pub speaker_removed: bool,
    /// Contaminated speaker and line voiceprints withdrawn from affected people.
    pub voiceprints_withdrawn: usize,
    /// Whether a background centroid/voice-learning refresh job was queued.
    pub reembed_queued: bool,
    /// A saved merge may still have follow-up work queued for retry on disk.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub followup_warnings: Vec<&'static str>,
    #[serde(skip)]
    pub publication: TranscriptRevision,
    /// Whether any background voice-learning / forget refresh was requested.
    #[serde(skip)]
    pub learning_requested: bool,
}

/// Plans a [`MergeLinesSpec`] merging the displayed line holding
/// `first_line_segment_ids` (all within one line) with the line right after it.
pub fn plan_line_merge(
    meeting: &Meeting,
    first_line_segment_ids: &[u32],
    keep: MergeKeep,
) -> Result<MergeLinesSpec> {
    super::attribution::require_speaker_assignments(meeting)?;
    let stale = || Error::InvalidInput("the transcript changed; reload".into());
    if first_line_segment_ids.is_empty() {
        return Err(Error::InvalidInput("no transcript line given".into()));
    }
    let wanted = resolve_segment_indices(meeting, first_line_segment_ids)?;
    let runs = chronological_line_runs(meeting, false);
    let at = runs
        .iter()
        .position(|run| wanted.iter().all(|idx| run.contains(idx)))
        .ok_or_else(stale)?;
    let second = runs
        .get(at + 1)
        .ok_or_else(|| Error::InvalidInput("There is no following line to merge with.".into()))?;
    ensure_unique_segment_ids(
        meeting,
        runs[at]
            .iter()
            .chain(second)
            .map(|&i| meeting.segments[i].id),
    )?;
    let attribution = super::effective_attribution(meeting);
    let fps = |run: &[usize]| -> Vec<SegmentFingerprint> {
        run.iter()
            .map(|&i| segment_fingerprint(&meeting.segments[i]))
            .collect()
    };
    let person = |run: &[usize]| attribution[run[0]].line_person().cloned();
    let mut speaker_revisions = BTreeMap::new();
    for run in [&runs[at], second] {
        if let Some(id) = meeting.segments[run[0]]
            .speaker
            .map(|s| effective_speaker(meeting, s))
            && let Some(speaker) = meeting.speaker(id)
        {
            speaker_revisions.insert(id, super::speaker_revision(meeting, speaker));
        }
    }
    Ok(MergeLinesSpec {
        first: fps(&runs[at]),
        second: fps(second),
        keep,
        first_person: person(&runs[at]),
        second_person: person(second),
        speaker_revisions,
        fence: Some(SpeakerFence::of(meeting)),
    })
}

/// Segments with no text that sit inside or right beside `run` and are shown
/// as `shown`: they move with their line so Restore keeps finding them.
fn attached_empty_segments(
    meeting: &Meeting,
    run: &[usize],
    shown: Option<SpeakerId>,
) -> Vec<usize> {
    let mut order: Vec<usize> = (0..meeting.segments.len()).collect();
    order.sort_by(|&a, &b| {
        crate::transcript::compare_segments(&meeting.segments[a], &meeting.segments[b])
    });
    let mut inv_pos = vec![0usize; order.len()];
    for (pos, &seg_idx) in order.iter().enumerate() {
        inv_pos[seg_idx] = pos;
    }
    let (Some(lo), Some(hi)) = (
        run.iter().filter_map(|&i| inv_pos.get(i).copied()).min(),
        run.iter().filter_map(|&i| inv_pos.get(i).copied()).max(),
    ) else {
        return Vec::new();
    };
    let empty = |i: usize| meeting.segments[i].text.trim().is_empty();
    let (mut from, mut to) = (lo, hi);
    while from > 0 && empty(order[from - 1]) {
        from -= 1;
    }
    while to + 1 < order.len() && empty(order[to + 1]) {
        to += 1;
    }
    order[from..=to]
        .iter()
        .copied()
        .filter(|&i| {
            let seg = &meeting.segments[i];
            empty(i)
                && !run.contains(&i)
                && seg.speech_overlap.is_empty()
                && seg.speaker.map(|id| effective_speaker(meeting, id)) == shown
        })
        .collect()
}

/// Whether `meeting` refers to `id` in current or previous generated content
/// (structured decision/action speaker fields or `{{S#}}` prose placeholders).
pub(crate) fn speaker_referenced_in_generated(meeting: &Meeting, id: SpeakerId) -> bool {
    let mut referenced = false;
    for generated in meeting.generated() {
        generated.for_each_speaker_ref(&mut |_, speaker_ref| {
            referenced |= speaker_ref == Some(id);
        });
        generated.for_each_text(&mut |_, text| {
            let _ = crate::render::map_placeholders(text, |inner| {
                if SpeakerId::parse(inner).ok() == Some(id) {
                    referenced = true;
                }
                None
            });
        });
    }
    referenced
}

/// Highest speaker number still referenced anywhere in `meeting` (active speakers,
/// forget revisions, segments, groups, separations or generated content).
pub fn max_referenced_speaker_number(meeting: &Meeting) -> u32 {
    let mut max = meeting
        .speakers
        .iter()
        .map(|s| s.id.number())
        .chain(
            meeting
                .speaker_forget_revisions
                .keys()
                .map(|id| id.number()),
        )
        .chain(
            meeting
                .segments
                .iter()
                .filter_map(|s| s.speaker)
                .map(SpeakerId::number),
        )
        .chain(meeting.speaker_groups.iter().flat_map(|g| {
            std::iter::once(g.kept.number()).chain(g.members.iter().map(|m| m.number()))
        }))
        .chain(
            meeting
                .not_same
                .iter()
                .flat_map(|pair| pair.iter().map(|id| id.number())),
        )
        .max()
        .unwrap_or(0);
    for generated in meeting.generated() {
        generated.for_each_speaker_ref(&mut |_, speaker_ref| {
            if let Some(id) = speaker_ref {
                max = max.max(id.number());
            }
        });
        generated.for_each_text(&mut |_, text| {
            let _ = crate::render::map_placeholders(text, |inner| {
                if let Ok(id) = SpeakerId::parse(inner) {
                    max = max.max(id.number());
                }
                None
            });
        });
    }
    max
}

/// Check before any samples are withdrawn. A reanalysis can regenerate a
/// centroid, but only confirmed samples or their authorized replacement
/// request can renew learning after a forget.
fn forgotten_speakers(
    lib: &Library,
    meeting: &Meeting,
    model: &str,
    speakers: impl IntoIterator<Item = SpeakerId>,
) -> Result<BTreeSet<SpeakerId>> {
    let mut forgotten = BTreeSet::new();
    for id in speakers {
        if let Some(sp) = meeting.speaker(id)
            && speaker_voice_is_forgotten(lib, meeting, sp, model)?
        {
            forgotten.insert(id);
        }
    }
    Ok(forgotten)
}

/// A matching forget stamp rules out a later Forget. It cannot by itself
/// authorize learning again, including for splits queued by older versions.
pub fn speaker_voice_is_forgotten(
    lib: &Library,
    meeting: &Meeting,
    sp: &Speaker,
    model: &str,
) -> Result<bool> {
    let forgotten_here = meeting.speaker_forget_revisions.contains_key(&sp.id);
    let Some(pid) = sp.named_person() else {
        return Ok(forgotten_here);
    };
    let fence = live_identity::forget_fence(lib, pid.as_str())?;
    if !forgotten_here && fence == live_identity::NEVER_FORGOTTEN {
        return Ok(false);
    }
    let prints = lib.load_voiceprints(pid)?;
    validate_voiceprints_owner(pid, &prints)?;
    // An automatic match in another meeting has no confirmed local sample.
    // An explicit renewal elsewhere can support it, but never erase a local forget.
    let automatic_match = !forgotten_here && sp.assignment == Assignment::Auto;
    if prints.embeddings.iter().any(|vp| {
        vp.strength == schema::Strength::Confirmed
            && (automatic_match || sample_of_speaker(vp, meeting, sp.id, None))
    }) {
        return Ok(false);
    }
    // A previous merge may have withdrawn all the renewed evidence while
    // the replacement centroid is still waiting for its worker.
    Ok(!queue::pending_reconfirmation(
        lib, meeting, sp.id, pid, &fence, model,
    )?)
}

/// A profile merge can move a correction onto a person who has never
/// been forgotten. The name alone cannot authorize fresh learning.
fn line_has_voice_sample(
    lib: &Library,
    meeting_id: &MeetingId,
    source_fps: &[SegmentFingerprint],
    person: &PersonId,
) -> Result<bool> {
    let prints = lib.load_voiceprints(person)?;
    validate_voiceprints_owner(person, &prints)?;
    Ok(prints.embeddings.iter().any(|vp| {
        vp.source.meeting_id.as_ref() == Some(meeting_id)
            && vp
                .source
                .line
                .as_ref()
                .is_some_and(|fp| source_fps.contains(fp))
    }))
}

/// A pending explicit renewal can precede its first stored sample. Resolve
/// it against the original attribution and audio, before moving any turns.
fn line_learning_authorized(
    lib: &Library,
    meeting: &Meeting,
    model: &str,
    source_fps: &[SegmentFingerprint],
    person: &PersonId,
) -> Result<bool> {
    if line_has_voice_sample(lib, &meeting.id, source_fps, person)? {
        return Ok(true);
    }
    Ok(queue::pending_line_confirmations(lib, meeting, model)?
        .iter()
        .any(|line| {
            &line.person_id == person && source_fps.contains(&SegmentFingerprint::from(line))
        }))
}

/// Capture authorization while the edit still owns the original evidence.
/// A later edit can follow either the centroid request or its confirmation.
fn speaker_refresh_requests(
    tx: &mut WriteTx<'_>,
    meeting: &Meeting,
    model: &str,
    revision: &TranscriptRevision,
    speakers_to_reembed: BTreeSet<SpeakerId>,
    reconfirm_speakers: BTreeSet<(SpeakerId, PersonId)>,
) -> Result<Vec<queue::ConfirmationRequest>> {
    let mut requests = Vec::new();
    if let Some(capture) = &mut tx.review_edit {
        capture.refresh_centroids.clone_from(&speakers_to_reembed);
    }
    let mut deferred_reconfirm = BTreeMap::new();
    let mut reconfirm_live_promotions = BTreeMap::new();
    let mut immediate_reconfirm = Vec::new();
    for (sp_id, pid) in reconfirm_speakers {
        let Some(speaker) = meeting.speaker(sp_id) else {
            continue;
        };
        let shown = effective_speaker(meeting, sp_id);
        if shown != sp_id && group_of(meeting, sp_id).is_some() {
            continue;
        }
        if let Some(capture) = &mut tx.review_edit {
            let promotion_at = speaker.live_promotion.as_ref().map(|promo| promo.at);
            capture
                .refresh_confirmations
                .insert(sp_id, (pid.clone(), promotion_at));
        }
        if speakers_to_reembed.contains(&sp_id) {
            let fence = live_identity::forget_fence(tx.library(), pid.as_str())?;
            deferred_reconfirm.insert(sp_id, (pid, fence));
            if let Some(promo) = meeting
                .speaker(sp_id)
                .and_then(|s| s.live_promotion.as_ref())
            {
                reconfirm_live_promotions.insert(sp_id, promo.at);
            }
        } else {
            immediate_reconfirm.push((sp_id, pid));
        }
    }
    if !speakers_to_reembed.is_empty() {
        let mut forget_fences = BTreeMap::new();
        for &sp_id in &speakers_to_reembed {
            if let Some(pid) = meeting.speaker(sp_id).and_then(Speaker::named_person) {
                let fence = live_identity::forget_fence(tx.library(), pid.as_str())?;
                forget_fences.insert(sp_id, (pid.clone(), fence));
            }
        }
        let input = SpeakerCentroidsInput {
            meeting_id: meeting.id.clone(),
            model: model.to_owned(),
            speaker_namespace: meeting.speaker_namespace.clone(),
            speakers: speakers_to_reembed.into_iter().collect(),
            speaker_forget_revisions: meeting.speaker_forget_revisions.clone(),
            forget_fences,
            person_forget_fences: live_identity::forget_fences(tx.library())?,
            reconfirm_speakers: deferred_reconfirm,
            reconfirm_live_promotions,
        };
        let value = serde_json::to_value(&input)
            .map_err(|e| Error::Internal(format!("speaker centroids input: {e}")))?;
        let key = format!("{}/centroids/{:032x}", meeting.id, rand::random::<u128>());
        let targets = input.speakers.iter().copied();
        requests.push(
            queue::ConfirmationRequest::new(tx, key, value, revision.clone())
                .bind_speakers(meeting, targets)?,
        );
    }
    for (sp_id, pid) in immediate_reconfirm {
        requests.push(reconfirm_request(
            tx, meeting, sp_id, &pid, model, revision,
        )?);
    }
    Ok(requests)
}

pub(super) fn reconfirm_request(
    tx: &WriteTx<'_>,
    meeting: &Meeting,
    sp_id: SpeakerId,
    pid: &PersonId,
    model: &str,
    revision: &TranscriptRevision,
) -> Result<queue::ConfirmationRequest> {
    let key = reconfirm_job_key(&meeting.id, sp_id, pid, model);
    let mut payload = serde_json::json!({
        "meeting_id": meeting.id,
        "speaker_id": sp_id,
        "person_id": pid,
        "model": model,
    });
    if let Some(promo) = meeting
        .speaker(sp_id)
        .and_then(|s| s.live_promotion.as_ref())
    {
        payload["live_promotion_at"] = serde_json::json!(promo.at);
        payload["live_speaker_namespace"] = serde_json::json!(meeting.speaker_namespace);
    }
    payload["forget_fence"] = live_identity::forget_fence(tx.library(), pid.as_str())?.into();
    queue::ConfirmationRequest::new(tx, key, payload, revision.clone())
        .bind_speakers(meeting, [sp_id])
}

/// An emptied speaker may be removed only when nothing else refers to it and
/// nobody decided anything about it.
fn speaker_is_removable(meeting: &Meeting, id: SpeakerId) -> bool {
    let Some(speaker) = meeting.speaker(id) else {
        return false;
    };
    if meeting.segments.iter().any(|s| s.speaker == Some(id))
        || meeting.speaker_groups.iter().any(|g| g.contains(id))
        || meeting.not_same.iter().any(|pair| pair.contains(&id))
        || speaker.assignment == Assignment::Confirmed
        || !speaker.rejected_person_ids.is_empty()
        || speaker.review_dismissed_at.is_some()
        || speaker.live_promotion.is_some()
        || speaker.live_suggestion_lines.is_some()
        || speaker.live_speaker_override
        || speaker.identity_conflict.is_some()
    {
        return false;
    }
    !speaker_referenced_in_generated(meeting, id)
}

pub(super) fn has_eligible_turn(meeting: &Meeting, id: SpeakerId) -> bool {
    meeting
        .segments
        .iter()
        .any(|s| s.speaker == Some(id) && s.speech_overlap.is_empty())
}

pub(super) struct SpeechSampleOwner {
    pub speaker: SpeakerId,
    pub person: PersonId,
    pub conflicting_lines: Vec<(f64, f64)>,
}

/// Reader agreement can confirm samples across meetings. They survive a
/// later loss of the automatic name, so the speaker label alone cannot
/// tell us which profiles to capture and update when speech changes hands.
pub(super) fn speech_sample_owners(
    lib: &Library,
    before: &Meeting,
    moved: &BTreeSet<SpeakerId>,
    merged: Option<&Meeting>,
) -> Result<Vec<SpeechSampleOwner>> {
    let mut ids = moved.clone();
    let mut lines = BTreeMap::<_, Vec<_>>::new();
    if let Some(after) = merged {
        changed_line_names(before, after, |id, person, span| {
            ids.insert(id);
            lines.entry(id).or_default().push((person.clone(), span));
        });
    }
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut owners = BTreeSet::new();
    for &id in &ids {
        if let Some(person) = before.speaker(id).and_then(Speaker::named_person) {
            owners.insert((id, person.clone()));
        }
    }
    for person in lib.list_people()? {
        let prints = match lib.load_voiceprints(&person.id) {
            Ok(prints) => prints,
            // Named owners and known corrections are checked separately.
            // A broken profile elsewhere must not make all speech uneditable.
            Err(error)
                if !ids.iter().filter_map(|&id| before.speaker(id)).any(|sp| {
                    sp.named_person() == Some(&person.id)
                        || sp
                            .suggestion
                            .as_ref()
                            .is_some_and(|s| s.person_id == person.id)
                        || sp.rejected_person_ids.contains(&person.id)
                }) =>
            {
                tracing::warn!(
                    code = error.code(),
                    "could not inspect a voice profile with no known link to the affected speakers"
                );
                continue;
            }
            Err(error) => return Err(error),
        };
        for sample in prints.embeddings.iter().filter(|p| {
            p.source.meeting_id.as_ref() == Some(&before.id)
                && matches!(
                    p.source.kind,
                    schema::VoiceprintKind::Captions | schema::VoiceprintKind::UiActivity
                )
        }) {
            for &id in &ids {
                if sample_of_speaker(sample, before, id, None) {
                    owners.insert((id, person.id.clone()));
                }
            }
        }
    }
    Ok(owners
        .into_iter()
        .filter_map(|(speaker, person)| {
            let conflicting_lines: Vec<_> = lines
                .get(&speaker)
                .into_iter()
                .flatten()
                .filter_map(|(name, span)| (name != &person).then_some(*span))
                .collect();
            (moved.contains(&speaker) || !conflicting_lines.is_empty()).then_some(
                SpeechSampleOwner {
                    speaker,
                    person,
                    conflicting_lines,
                },
            )
        })
        .collect())
}

/// A changed line can invalidate speaker samples without moving any segments
/// between speakers. Include both raw and shown speaker evidence.
fn changed_line_names(
    before: &Meeting,
    after: &Meeting,
    mut add: impl FnMut(SpeakerId, &PersonId, (f64, f64)),
) {
    let before_attribution = super::effective_attribution(before);
    let after_attribution = super::effective_attribution(after);
    // Merge and its replay preserve the segment order and IDs.
    for ((segment, after_segment), (old, new)) in before
        .segments
        .iter()
        .zip(&after.segments)
        .zip(before_attribution.iter().zip(&after_attribution))
    {
        let Some(person) = new.line_person().filter(|_| {
            old.line_person() != new.line_person() || segment.speaker != after_segment.speaker
        }) else {
            continue;
        };
        let ids = [(before, segment), (after, after_segment)]
            .into_iter()
            .filter_map(|(meeting, segment)| {
                let raw = segment.speaker?;
                Some([raw, effective_speaker(meeting, raw)])
            })
            .flatten()
            .collect::<BTreeSet<_>>();
        for id in ids {
            add(id, person, (segment.start, segment.end));
        }
    }
}

pub(super) fn sample_overlaps_merge_lines(
    print: &schema::Voiceprint,
    spans: &[(f64, f64)],
) -> bool {
    !spans.is_empty()
        && ((print.source.ranges.is_empty() && print.source.end <= print.source.start)
            || ranges_overlap_any(print.source.audio_ranges(), spans))
}

/// A moved-from speaker whose centroid includes the moved speech loses it,
/// and any voice-derived name or suggestion built on it.
fn drop_contaminated_identity(sp: &mut Speaker) {
    sp.centroid = None;
    // The old voice can survive as a blocked match. Recheck the remaining
    // lines without that candidate, retaining rejections and caption evidence.
    if let Some(conflict) = &mut sp.identity_conflict
        && !conflict.rejected
        && conflict.unlinked_caption.is_none()
    {
        conflict.candidate = None;
    }
    if (sp.assignment == Assignment::Auto && sp.auto_source == Some(AutoNameSource::Voice))
        || (sp.assignment == Assignment::Suggested && sp.live_suggestion_lines.is_none())
    {
        live_speaker::clear_name(sp);
    }
}

/// Merges two adjacent displayed lines by giving the moved line's segments the
/// kept line's speaker and line attribution. Nothing is concatenated or
/// deleted: segment IDs, words, `original_text` and sample spans stay.
///
/// Fenced by both lines' complete segment fingerprints (rechecked as full
/// displayed runs against the whole transcript), their line corrections, the
/// speakers' revisions and the speaker fence. Refuses non-adjacent lines,
/// overlapping speech, lines without a speaker, another audio track and
/// merges that change nothing. Voice evidence follows [`split_transcript_line`]:
/// moved audio leaves the previous speaker's clean speech, talk time,
/// centroid and voiceprints, and joins the kept speaker's. A previous speaker
/// left without lines is removed only when nothing refers to it. Queues
/// `CONFIRM_KIND` follow-ups only; the caller schedules search vectors.
pub fn merge_transcript_lines(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
    meeting_id: &MeetingId,
    spec: &MergeLinesSpec,
    model: &str,
    live: &crate::config::LiveConfig,
) -> Result<MergeLinesOutcome> {
    tx.begin_transcript_merge(meeting_id)?;
    let result = merge_lines_locked(tx, index, meeting_id, spec, model, live);
    tx.finish_transcript_merge(result)
}

fn merge_lines_locked(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
    meeting_id: &MeetingId,
    spec: &MergeLinesSpec,
    model: &str,
    live: &crate::config::LiveConfig,
) -> Result<MergeLinesOutcome> {
    let stale = || Error::InvalidInput("the transcript changed; reload".into());
    if spec.first.is_empty() || spec.second.is_empty() {
        return Err(Error::InvalidInput(
            "Give both lines to merge as their segment fingerprints.".into(),
        ));
    }
    let lib = tx.library().clone();
    let before_meeting = editable_meeting(
        tx,
        meeting_id,
        "merging transcript lines",
        EditBusy::ExceptConfirmAndVectors,
    )?;
    super::attribution::require_speaker_assignments(&before_meeting)?;
    if let Some(fence) = &spec.fence {
        check_speaker_fence(&before_meeting, fence)?;
    }
    for (&id, revision) in &spec.speaker_revisions {
        super::check_speaker_revision(&before_meeting, id, revision)?;
    }
    let mut meeting = before_meeting.clone();

    // Revalidate both complete displayed runs against the whole transcript.
    let indices = SegmentLookup::for_count(&meeting, spec.first.len() + spec.second.len());
    let first = indices.resolve_unique(&spec.first)?;
    let second = indices.resolve_unique(&spec.second)?;
    ensure_unique_segment_ids(
        &meeting,
        first.iter().chain(&second).map(|&i| meeting.segments[i].id),
    )?;
    let runs = chronological_line_runs(&meeting, false);
    let first_at = runs.iter().position(|r| *r == first).ok_or_else(stale)?;
    let second_at = runs.iter().position(|r| *r == second).ok_or_else(stale)?;
    if second_at != first_at + 1 {
        return Err(Error::InvalidInput(
            "Only adjacent transcript lines can be merged.".into(),
        ));
    }
    let attribution = super::effective_attribution(&meeting);
    let person_of = |run: &[usize]| attribution[run[0]].line_person().cloned();
    if person_of(&first) != spec.first_person || person_of(&second) != spec.second_person {
        return Err(stale());
    }
    let shown_of = |idx: usize| {
        meeting.segments[idx]
            .speaker
            .map(|id| effective_speaker(&meeting, id))
    };
    for &idx in first.iter().chain(&second) {
        if !meeting.segments[idx].speech_overlap.is_empty() {
            return Err(Error::InvalidInput(
                "Overlapping speech lines can't be merged.".into(),
            ));
        }
    }
    let (Some(first_shown), Some(second_shown)) = (shown_of(first[0]), shown_of(second[0])) else {
        return Err(Error::InvalidInput(
            "Lines without a speaker can't be merged.".into(),
        ));
    };
    if !spec.speaker_revisions.is_empty()
        && (!spec.speaker_revisions.contains_key(&first_shown)
            || !spec.speaker_revisions.contains_key(&second_shown))
    {
        return Err(stale());
    }
    let (kept_run, moved_run, kept_shown, moved_shown) = match spec.keep {
        MergeKeep::First => (&first, &second, first_shown, second_shown),
        MergeKeep::Second => (&second, &first, second_shown, first_shown),
    };
    let kept_person = person_of(kept_run);
    let moved_person = person_of(moved_run);
    if kept_shown == moved_shown && kept_person == moved_person {
        return Err(Error::InvalidInput(
            "These lines already share one speaker.".into(),
        ));
    }
    let track = meeting.segments[kept_run[0]].track.clone();
    if first
        .iter()
        .chain(&second)
        .any(|&i| meeting.segments[i].track != track)
        || meeting
            .speaker(kept_shown)
            .is_none_or(|speaker| speaker.track != track)
    {
        return Err(Error::InvalidInput(
            "Lines on different audio tracks can't be merged.".into(),
        ));
    }

    // Every segment of the moved line (and its emptied neighbours) now shown as
    // another speaker is reassigned; the voice evidence moves with it.
    let mut moved_all: Vec<usize> = moved_run.clone();
    moved_all.extend(attached_empty_segments(
        &meeting,
        moved_run,
        Some(moved_shown),
    ));
    ensure_unique_segment_ids(&meeting, moved_all.iter().map(|&i| meeting.segments[i].id))?;
    let reassigned: Vec<usize> = moved_all
        .iter()
        .copied()
        .filter(|&i| shown_of(i) != Some(kept_shown))
        .collect();
    let moved_fps: Vec<SegmentFingerprint> = moved_run
        .iter()
        .map(|&i| segment_fingerprint(&meeting.segments[i]))
        .collect();
    let kept_fps: Vec<SegmentFingerprint> = kept_run
        .iter()
        .map(|&i| segment_fingerprint(&meeting.segments[i]))
        .collect();

    let mut removed_by_speaker: BTreeMap<SpeakerId, Vec<(f64, f64)>> = BTreeMap::new();
    let mut lost_talk_by_speaker: BTreeMap<SpeakerId, f64> = BTreeMap::new();
    let mut gained_talk_s = 0.0_f64;
    for &idx in &reassigned {
        let seg = &meeting.segments[idx];
        let dur = (seg.end - seg.start).max(0.0);
        gained_talk_s += dur;
        if let Some(sp) = seg.speaker {
            *lost_talk_by_speaker.entry(sp).or_default() += dur;
            if seg.end > seg.start {
                removed_by_speaker
                    .entry(sp)
                    .or_default()
                    .push((seg.start, seg.end));
            }
        }
    }

    let mut candidate_speakers: BTreeSet<SpeakerId> = removed_by_speaker.keys().copied().collect();
    candidate_speakers.insert(moved_shown);
    let mut affected: BTreeSet<_> = candidate_speakers
        .iter()
        .copied()
        .chain(std::iter::once(kept_shown))
        .chain(
            moved_run
                .iter()
                .filter_map(|&idx| meeting.segments[idx].speaker),
        )
        .collect();
    // Reassign the segments (or report the moved line's segments when only
    // its line correction changed under the same shown speaker).
    let moved_segment_ids: Vec<u32> = if reassigned.is_empty() {
        moved_run.iter().map(|&i| meeting.segments[i].id).collect()
    } else {
        reassigned.iter().map(|&i| meeting.segments[i].id).collect()
    };
    for &idx in &reassigned {
        meeting.segments[idx].speaker = Some(kept_shown);
    }

    // Carve clean speech and talk time from the previous raw speakers into the kept one.
    let mut carved_clean: Vec<[f64; 2]> = Vec::new();
    let mut speakers_to_reembed: BTreeSet<SpeakerId> = BTreeSet::new();
    let all_removed: Vec<(f64, f64)> = removed_by_speaker.values().flatten().copied().collect();
    for (&sp_id, removed_spans) in &removed_by_speaker {
        if let Some(orig_before) = before_meeting.speaker(sp_id) {
            carved_clean.extend(intersect_ranges(&orig_before.clean_speech, removed_spans));
        }
        if let Some(sp) = meeting.speaker_mut(sp_id) {
            sp.clean_speech = subtract_ranges(&sp.clean_speech, removed_spans);
            let lost = lost_talk_by_speaker.get(&sp_id).copied().unwrap_or(0.0);
            sp.talk_s = (sp.talk_s - lost).max(0.0);
            if centroid_is_contaminated(sp.centroid.as_ref(), removed_spans) {
                drop_contaminated_identity(sp);
                speakers_to_reembed.insert(sp_id);
            }
        }
    }
    if !reassigned.is_empty() && !all_removed.is_empty() {
        if let Some(orig_before) = before_meeting.speaker(moved_shown) {
            carved_clean.extend(intersect_ranges(&orig_before.clean_speech, &all_removed));
        }
        if let Some(sp) = meeting.speaker_mut(moved_shown) {
            sp.clean_speech = subtract_ranges(&sp.clean_speech, &all_removed);
            if centroid_is_contaminated(sp.centroid.as_ref(), &all_removed) {
                drop_contaminated_identity(sp);
                speakers_to_reembed.insert(moved_shown);
            }
        }
    }
    if let Some(kept) = meeting.speaker_mut(kept_shown) {
        let mut combined = std::mem::take(&mut kept.clean_speech);
        combined.extend(carved_clean);
        kept.clean_speech = merge_ranges(combined);
        kept.talk_s += gained_talk_s;
        if !reassigned.is_empty() && kept.centroid.is_none() {
            speakers_to_reembed.insert(kept_shown);
        }
    }

    // Harmonize line corrections: the moved line takes the kept line's.
    let before_utterance_people = meeting.utterance_people.clone();
    let mut added_lines: Vec<UtterancePerson> = Vec::new();
    if moved_person != kept_person {
        clear_moved_lines(&mut meeting, &moved_fps);
        if let Some(person) = &kept_person {
            let at = schema::now();
            for fp in &moved_fps {
                added_lines.push(UtterancePerson {
                    track: fp.track.clone(),
                    start: fp.start,
                    end: fp.end,
                    text_sha256: fp.text_sha256.clone(),
                    person_id: person.clone(),
                    at,
                    live_decision: None,
                });
            }
            meeting.utterance_people.extend(added_lines.iter().cloned());
        }
        meeting.utterance_people.sort_by(|a, b| {
            a.start
                .total_cmp(&b.start)
                .then(a.track.cmp(&b.track))
                .then(a.end.total_cmp(&b.end))
        });
        if !meeting.live_attributions.is_empty() {
            // The kept correction can turn a recording-time decision into
            // a conflict even when the segments themselves did not change.
            live_identity::recheck_meeting(&lib, &mut meeting)?;
            live_speaker::include_changed_live_speakers(&before_meeting, &meeting, &mut affected);
        }
    }

    // Remove previous speakers left with nothing at all.
    let mut speaker_removed = false;
    for &sp_id in removed_by_speaker.keys() {
        if speaker_is_removable(&meeting, sp_id) {
            meeting.speakers.retain(|s| s.id != sp_id);
            speakers_to_reembed.remove(&sp_id);
            speaker_removed |= sp_id == moved_shown;
        }
    }
    if let Err(why) = super::check_overlay(&meeting, None) {
        return Err(Error::InvalidInput(format!(
            "merging these lines would break the speaker groups: {why}"
        )));
    }

    let kept_line_consented = if !added_lines.is_empty()
        && let Some(person) = &kept_person
    {
        line_learning_authorized(&lib, &before_meeting, model, &kept_fps, person)?
    } else {
        false
    };
    if kept_line_consented
        && let Some(person) = &kept_person
        && let Some(capture) = &mut tx.review_edit
    {
        capture.mark_explicit_line_consent(&lib, person)?;
    }

    // Resolving a shared decision can confirm someone outside the merged lines.
    // Check both the old and new names before writing profiles or samples.
    let forgotten = forgotten_speakers(&lib, &before_meeting, model, affected.iter().copied())?;
    let plan = live_speaker::merged_line_evidence(&lib, &mut meeting, &affected, live)?;
    let moved_speakers = candidate_speakers
        .iter()
        .copied()
        .filter(|_| !reassigned.is_empty())
        .collect();
    let owners = speech_sample_owners(&lib, &before_meeting, &moved_speakers, Some(&meeting))?;
    let mut people_to_check: BTreeSet<_> = owners.iter().map(|o| o.person.clone()).collect();
    for &sp in &affected {
        if let Some(person) = before_meeting.speaker(sp).and_then(Speaker::named_person) {
            people_to_check.insert(person.clone());
        }
    }
    people_to_check.extend(plan.promoted.iter().map(|(_, person)| person.clone()));
    people_to_check.extend(kept_person.iter().chain(&moved_person).cloned());
    for up in &before_meeting.utterance_people {
        if up.live_decision.is_none() {
            people_to_check.insert(up.person_id.clone());
        }
    }
    for person in &people_to_check {
        let prints = lib.load_voiceprints(person)?;
        validate_voiceprints_owner(person, &prints)?;
        let _ = live_identity::forget_fence(&lib, person.as_str())?;
        if let Some(capture) = &mut tx.review_edit {
            capture.person(&lib, person)?;
        }
    }
    let mut reconfirm_speakers = plan.promoted.clone();
    let live_change = plan.publish(tx, &meeting)?;
    let revision = TranscriptRevision::capture(&meeting)?;
    // Moving a turn invalidates earlier work for this speaker, including
    // confirmations queued while the centroid was still valid. Recheck
    // consent before withdrawing samples and refresh only the remaining audio.
    for &id in &candidate_speakers {
        let Some(sp) = meeting.speaker(id) else {
            continue;
        };
        let Some(previous) = before_meeting.speaker(id) else {
            continue;
        };
        if forgotten.contains(&id) {
            continue;
        }
        if !has_eligible_turn(&meeting, id) {
            // Moving the last turn invalidates any queued confirmation, even
            // when no sample has been learned yet. Undo restores those turns.
            if previous.assignment == Assignment::Confirmed
                && let Some(pid) = previous.named_person()
                && let Some(capture) = &mut tx.review_edit
            {
                let promotion = previous.live_promotion.as_ref().map(|promo| promo.at);
                capture
                    .refresh_confirmations
                    .insert(id, (pid.clone(), promotion));
            }
            continue;
        }
        if sp.centroid.is_none() {
            speakers_to_reembed.insert(id);
        }
        if sp.assignment == Assignment::Confirmed
            && let Some(pid) = sp.named_person()
        {
            reconfirm_speakers.insert((id, pid.clone()));
        }
    }
    let mut voiceprints_withdrawn = live_change.voiceprints_withdrawn
        + withdraw_line_samples(tx, &before_utterance_people, &meeting, Some(&revision))?;

    // Withdraw speaker samples that lose their audio or conflict with its new line name.
    for owner in &owners {
        let sp_id = owner.speaker;
        let person_id = &owner.person;
        let auto_id = unique_weak_sample_id(&before_meeting, sp_id, person_id)?;
        let mut prints = lib.load_voiceprints(person_id)?;
        let speaker_gone = meeting.speaker(sp_id).is_none();
        let mut removed_ids = BTreeSet::new();
        let mut affected_models = BTreeSet::new();
        prints.embeddings.retain(|vp| {
            let moved_audio = moved_speakers.contains(&sp_id)
                && (speaker_gone
                    || vp.source.ranges.is_empty()
                    || ranges_overlap_any(vp.source.audio_ranges(), &all_removed));
            let conflicting_line = sample_overlaps_merge_lines(vp, &owner.conflicting_lines);
            let contaminated = (moved_audio || conflicting_line)
                && sample_of_speaker(vp, &before_meeting, sp_id, auto_id.as_ref());
            if contaminated {
                removed_ids.insert(vp.id.clone());
                affected_models.insert(vp.model.clone());
            }
            !contaminated
        });
        if !removed_ids.is_empty() {
            voiceprints_withdrawn += removed_ids.len();
            for m in affected_models {
                learning::request_for_publication(tx, &m, &revision)?;
            }
            tx.save_voiceprints(&prints)?;
            identity_checks::clear_sample_kept_checks(tx, person_id, &removed_ids)?;
            if let Some(after_sp) = meeting.speaker(sp_id)
                && after_sp.assignment == Assignment::Confirmed
                && let Some(pid) = after_sp.named_person()
            {
                reconfirm_speakers.insert((sp_id, pid.clone()));
            }
        }
    }
    // A confirmed kept speaker learns from the newly joined clean audio unless its voice was forgotten.
    if !reassigned.is_empty()
        && let Some(kept) = meeting.speaker(kept_shown)
        && kept.assignment == Assignment::Confirmed
        && let Some(pid) = kept.named_person()
    {
        reconfirm_speakers.insert((kept_shown, pid.clone()));
    }

    let eligible = |id: &SpeakerId| !forgotten.contains(id) && has_eligible_turn(&meeting, *id);
    speakers_to_reembed.retain(eligible);
    reconfirm_speakers.retain(|(id, _)| eligible(id));
    meeting.set_generated_stale();
    let mut requests = Vec::new();
    let audio_available = meeting
        .recording
        .as_ref()
        .is_some_and(|r| r.state == RecordingState::Available);
    if audio_available {
        requests = speaker_refresh_requests(
            tx,
            &meeting,
            model,
            &revision,
            speakers_to_reembed,
            reconfirm_speakers,
        )?;
        if kept_line_consented {
            requests.extend(line_confirmation_requests(
                tx,
                &meeting,
                model,
                added_lines.iter(),
                true,
            )?);
        }
    }

    let (reembed_queued, followup_warnings) =
        publish_with_confirmations(tx, index, &mut meeting, requests)?;
    if let Some(capture) = &mut tx.review_edit {
        capture.line_merge = true;
    }
    Ok(MergeLinesOutcome {
        meeting_id: meeting.id,
        speaker: kept_shown,
        moved_segment_ids,
        previous_speaker: moved_shown,
        speaker_removed,
        voiceprints_withdrawn,
        reembed_queued,
        followup_warnings,
        publication: revision,
        learning_requested: live_change.learning_requested || voiceprints_withdrawn > 0,
    })
}

/// Pure segment split at `word_index` (1-based boundary between words).
pub(crate) fn split_segment_at_word(
    seg: &Segment,
    word_index: usize,
    split_at_s: Option<f64>,
    right_id: u32,
) -> Result<(Segment, Segment, f64)> {
    let tokens: Vec<(usize, usize, &str)> = word_byte_spans(&seg.text);
    if tokens.len() < 2 {
        return Err(Error::InvalidInput(
            "Need at least two words to split a segment.".into(),
        ));
    }
    if word_index == 0 || word_index >= tokens.len() {
        return Err(Error::InvalidInput(format!(
            "Split word index {word_index} must be between 1 and {}.",
            tokens.len() - 1
        )));
    }
    if seg.end <= seg.start {
        return Err(Error::InvalidInput(
            "This line has no audio duration to split.".into(),
        ));
    }
    if let Some(t) = split_at_s
        && (!t.is_finite() || t <= seg.start || t >= seg.end)
    {
        return Err(Error::InvalidInput(
            "Explicit split time must lie strictly inside the segment.".into(),
        ));
    }

    let left_end_byte = tokens[word_index - 1].1;
    let right_start_byte = tokens[word_index].0;
    let left_text = seg.text[..left_end_byte].trim().to_owned();
    let right_text = seg.text[right_start_byte..].trim().to_owned();
    let tok_slices: Vec<&str> = tokens.iter().map(|(_, _, s)| *s).collect();
    let interpolated_split = interpolated_word_bounds(seg.start, seg.end, &tok_slices)
        .nth(word_index)
        .expect("word_index < tokens.len()")
        .0;

    let (left_words, right_words, left_end, right_start) = if seg.words.len() == tokens.len() {
        let mut left_w = seg.words[..word_index].to_vec();
        let mut right_w = seg.words[word_index..].to_vec();
        let l_end = left_w
            .last()
            .map_or(seg.start, |w| w.end)
            .clamp(seg.start, seg.end);
        let r_start = right_w
            .first()
            .map_or(seg.end, |w| w.start)
            .clamp(seg.start, seg.end);
        let (l_end, r_start) = if let Some(explicit) = split_at_s {
            (explicit, explicit)
        } else if l_end <= seg.start || r_start >= seg.end {
            // Guard against zero-duration halves from degenerate word boundaries.
            (interpolated_split, interpolated_split)
        } else if l_end <= r_start {
            (l_end, r_start)
        } else {
            let mid = ((l_end + r_start) / 2.0).clamp(seg.start, seg.end);
            (mid, mid)
        };
        fit_words_in_span(&mut left_w, seg.start, l_end);
        fit_words_in_span(&mut right_w, r_start, seg.end);
        (left_w, right_w, l_end, r_start)
    } else {
        let split_t = split_at_s.unwrap_or(interpolated_split);
        let mut left_w: Vec<Word> = seg
            .words
            .iter()
            .filter(|w| w.start < split_t)
            .cloned()
            .collect();
        let mut right_w: Vec<Word> = seg
            .words
            .iter()
            .filter(|w| w.start >= split_t)
            .cloned()
            .collect();
        fit_words_in_span(&mut left_w, seg.start, split_t);
        fit_words_in_span(&mut right_w, split_t, seg.end);
        (left_w, right_w, split_t, split_t)
    };

    let (left_original, right_original) = match &seg.original_text {
        None => (None, None),
        Some(orig) => {
            let orig_tokens = word_byte_spans(orig);
            if orig_tokens.len() >= 2 {
                let orig_split = if orig_tokens.len() == tokens.len() {
                    word_index
                } else {
                    ((word_index * orig_tokens.len()) / tokens.len())
                        .clamp(1, orig_tokens.len() - 1)
                };
                let left_orig = orig[..orig_tokens[orig_split - 1].1].trim().to_owned();
                let right_orig = orig[orig_tokens[orig_split].0..].trim().to_owned();
                (
                    (left_orig != left_text).then_some(left_orig),
                    (right_orig != right_text).then_some(right_orig),
                )
            } else {
                ((orig.trim() != left_text).then(|| orig.clone()), None)
            }
        }
    };

    let clip_overlap = |a: f64, b: f64| -> Vec<[f64; 2]> {
        seg.speech_overlap
            .iter()
            .filter_map(|&[s, e]| {
                let s = s.max(a);
                let e = e.min(b);
                (e > s).then_some([s, e])
            })
            .collect()
    };

    let left = Segment {
        id: seg.id,
        track: seg.track.clone(),
        speaker: seg.speaker,
        start: seg.start,
        end: left_end.max(seg.start),
        text: left_text,
        original_text: left_original,
        words: left_words,
        speech_overlap: clip_overlap(seg.start, left_end),
    };
    let right = Segment {
        id: right_id,
        track: seg.track.clone(),
        speaker: seg.speaker,
        start: right_start.min(seg.end),
        end: seg.end.max(right_start),
        text: right_text,
        original_text: right_original,
        words: right_words,
        speech_overlap: clip_overlap(right_start, seg.end),
    };
    let split_time = right.start;
    Ok((left, right, split_time))
}

/// Byte spans `(start, end, slice)` of whitespace-separated tokens in `text`.
fn word_byte_spans(text: &str) -> Vec<(usize, usize, &str)> {
    let mut spans = Vec::new();
    let mut start: Option<usize> = None;
    for (idx, ch) in text.char_indices() {
        if ch.is_whitespace() {
            if let Some(s) = start.take() {
                spans.push((s, idx, &text[s..idx]));
            }
        } else if start.is_none() {
            start = Some(idx);
        }
    }
    if let Some(s) = start {
        spans.push((s, text.len(), &text[s..]));
    }
    spans
}

/// Resolves segment fingerprints against one meeting snapshot, using a direct
/// scan for tiny batches and a span-bucketed index (hashing only candidates in
/// matching `(track, start, end)` spans) for larger batches.
pub(super) enum SegmentLookup<'a> {
    Direct(&'a Meeting),
    Indexed(&'a Meeting, HashMap<(&'a str, u64, u64), Vec<usize>>),
}

impl<'a> SegmentLookup<'a> {
    pub(super) fn for_count(meeting: &'a Meeting, queries: usize) -> Self {
        if queries <= 2 {
            return Self::Direct(meeting);
        }
        let mut by_span: HashMap<(&'a str, u64, u64), Vec<usize>> =
            HashMap::with_capacity(meeting.segments.len());
        for (index, segment) in meeting.segments.iter().enumerate() {
            by_span
                .entry((
                    segment.track.as_str(),
                    segment.start.to_bits(),
                    segment.end.to_bits(),
                ))
                .or_default()
                .push(index);
        }
        Self::Indexed(meeting, by_span)
    }

    pub(super) fn find(&self, fp: &SegmentFingerprint) -> Option<usize> {
        match self {
            Self::Direct(meeting) => find_segment_by_fingerprint(meeting, fp),
            Self::Indexed(meeting, by_span) => by_span
                .get(&(fp.track.as_str(), fp.start.to_bits(), fp.end.to_bits()))?
                .iter()
                .copied()
                .find(|&idx| sha256_hex(meeting.segments[idx].text.as_bytes()) == fp.text_sha256),
        }
    }

    fn resolve_one(
        &self,
        fp: &SegmentFingerprint,
        seen: &mut BTreeSet<usize>,
        duplicate_error: &str,
    ) -> Result<usize> {
        let index = self
            .find(fp)
            .ok_or_else(|| Error::InvalidInput("the transcript changed; reload".into()))?;
        if !seen.insert(index) {
            return Err(Error::InvalidInput(duplicate_error.into()));
        }
        Ok(index)
    }

    fn resolve_unique(&self, fingerprints: &[SegmentFingerprint]) -> Result<Vec<usize>> {
        let mut seen = BTreeSet::new();
        fingerprints
            .iter()
            .map(|fp| self.resolve_one(fp, &mut seen, "duplicate segment in transcript merge"))
            .collect()
    }
}

pub(super) fn find_segment_by_fingerprint(
    meeting: &Meeting,
    fp: &SegmentFingerprint,
) -> Option<usize> {
    meeting.segments.iter().position(|s| fp.matches_segment(s))
}

pub(super) fn centroid_is_contaminated(
    centroid: Option<&schema::Centroid>,
    removed_spans: &[(f64, f64)],
) -> bool {
    let Some(c) = centroid else {
        return false;
    };
    if removed_spans.is_empty() {
        return false;
    }
    c.ranges.is_empty() || ranges_overlap_any(c.ranges.iter().copied(), removed_spans)
}

fn ranges_overlap_any(ranges: impl Iterator<Item = [f32; 2]>, cut: &[(f64, f64)]) -> bool {
    let eps = live_identity::ROUNDING_S;
    ranges.into_iter().any(|[a, b]| {
        let (a, b) = (f64::from(a), f64::from(b));
        cut.iter().any(|&(cs, ce)| b.min(ce) - a.max(cs) > eps)
    })
}

pub(super) fn subtract_ranges(base: &[[f64; 2]], cut: &[(f64, f64)]) -> Vec<[f64; 2]> {
    let mut current: Vec<[f64; 2]> = base
        .iter()
        .copied()
        .filter(|&[a, b]| a.is_finite() && b.is_finite() && b - a >= MIN_CLEAN_FRAGMENT_S)
        .collect();
    for &(cs, ce) in cut {
        if !cs.is_finite() || !ce.is_finite() || ce <= cs {
            continue;
        }
        let mut next = Vec::with_capacity(current.len());
        for [a, b] in current {
            if ce <= a || cs >= b {
                next.push([a, b]);
            } else {
                if cs - a >= MIN_CLEAN_FRAGMENT_S {
                    next.push([a, cs]);
                }
                if b - ce >= MIN_CLEAN_FRAGMENT_S {
                    next.push([ce, b]);
                }
            }
        }
        current = next;
    }
    merge_ranges(current)
}

pub(super) fn intersect_ranges(base: &[[f64; 2]], keep: &[(f64, f64)]) -> Vec<[f64; 2]> {
    let mut out = Vec::new();
    for &[a, b] in base {
        if !a.is_finite() || !b.is_finite() || b <= a {
            continue;
        }
        for &(ks, ke) in keep {
            if !ks.is_finite() || !ke.is_finite() || ke <= ks {
                continue;
            }
            let s = a.max(ks);
            let e = b.min(ke);
            if e - s >= MIN_CLEAN_FRAGMENT_S {
                out.push([s, e]);
            }
        }
    }
    merge_ranges(out)
}

fn merge_ranges(mut ranges: Vec<[f64; 2]>) -> Vec<[f64; 2]> {
    ranges.retain(|&[a, b]| a.is_finite() && b.is_finite() && b - a >= MIN_CLEAN_FRAGMENT_S);
    ranges.sort_by(|x, y| x[0].total_cmp(&y[0]).then(x[1].total_cmp(&y[1])));
    let mut merged: Vec<[f64; 2]> = Vec::with_capacity(ranges.len());
    for [a, b] in ranges {
        match merged.last_mut() {
            Some(last) if a <= last[1] + MIN_CLEAN_FRAGMENT_S => last[1] = last[1].max(b),
            _ => merged.push([a, b]),
        }
    }
    merged
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue::Queue;
    use crate::schema::{
        Centroid, ProcessingStatus, Source, Strength, Voiceprint, VoiceprintKind, VoiceprintSource,
    };

    fn sid(n: u32) -> SpeakerId {
        SpeakerId::new(n).unwrap()
    }

    fn pid(hex: &str) -> PersonId {
        PersonId::parse(hex).unwrap()
    }

    fn make_words(pairs: &[(&str, f64, f64)]) -> Vec<Word> {
        pairs
            .iter()
            .map(|(text, start, end)| Word {
                text: (*text).to_owned(),
                start: *start,
                end: *end,
            })
            .collect()
    }

    fn test_meeting() -> Meeting {
        let mut m = Meeting::new(
            MeetingId::parse("m-112233").unwrap(),
            Source::Import,
            schema::now(),
        );
        m.processing.status = ProcessingStatus::Done;
        m.duration_s = 20.0;
        m.tracks = vec![schema::Track {
            id: "t0".into(),
            role: schema::TrackRole::Mixed,
        }];
        let mut s1 = Speaker::new(sid(1), "t0");
        s1.talk_s = 10.0;
        s1.clean_speech = vec![[1.0, 9.0], [12.0, 14.0]];
        let mut c1 = Centroid::new("nemo-titanet-large", &[0.6, 0.8], 2);
        c1.ranges = vec![[1.0, 9.0], [12.0, 14.0]];
        s1.centroid = Some(c1);

        let mut s2 = Speaker::new(sid(2), "t0");
        s2.talk_s = 3.0;
        s2.clean_speech = vec![[15.0, 18.0]];
        m.speakers = vec![s1, s2];

        let words = make_words(&[
            ("Sim,", 1.0, 1.5),
            ("concordo.", 1.5, 2.5),
            ("Beleza,", 3.0, 3.8),
            ("vou", 3.8, 4.5),
            ("enviar", 4.5, 6.0),
            ("hoje.", 6.0, 9.0),
        ]);
        m.segments = vec![
            Segment {
                words,
                ..Segment::new(
                    0,
                    "t0",
                    Some(sid(1)),
                    1.0,
                    9.0,
                    "Sim, concordo. Beleza, vou enviar hoje.",
                )
            },
            Segment::new(
                1,
                "t0",
                Some(sid(1)),
                12.0,
                14.0,
                "Outra fala da primeira pessoa.",
            ),
            Segment::new(2, "t0", Some(sid(2)), 15.0, 18.0, "Combinado então."),
        ];
        m
    }

    #[test]
    fn realign_words_preserves_prefix_and_suffix_timings() {
        let old = make_words(&[
            ("Oi", 0.0, 0.4),
            ("bro", 0.4, 0.7),
            ("script", 0.7, 1.1),
            ("tudo", 1.2, 1.6),
            ("bem?", 1.6, 2.0),
        ]);
        let aligned = realign_words(&old, 0.0, 2.0, "Oi BroScribe tudo bem?");
        assert_eq!(aligned.len(), 4);
        assert_eq!(aligned[0], old[0]);
        assert_eq!(aligned[1].text, "BroScribe");
        assert!((aligned[1].start - 0.4).abs() < 1e-6);
        assert!((aligned[1].end - 1.1).abs() < 1e-6);
        assert_eq!(aligned[2], old[3]);
        assert_eq!(aligned[3], old[4]);
    }

    #[test]
    fn edit_and_restore_text_updates_index_utterance_people_and_line_voiceprints() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = crate::Library::open(tmp.path()).unwrap();
        let mut m = test_meeting();
        let ana = schema::Person::new(pid("p-a1a1a1"), "Ana Example");
        let fp = segment_fingerprint(&m.segments[0]);
        m.utterance_people.push(UtterancePerson {
            track: fp.track.clone(),
            start: fp.start,
            end: fp.end,
            text_sha256: fp.text_sha256.clone(),
            person_id: ana.id.clone(),
            at: schema::now(),
            live_decision: None,
        });
        let mut prints = schema::Voiceprints::empty(ana.id.clone());
        prints.embeddings.push(Voiceprint {
            id: "vp-line-1".into(),
            model: "nemo-titanet-large".into(),
            dim: 2,
            vector_b64: schema::encode_vector(&[1.0, 0.0]),
            source: VoiceprintSource {
                meeting_id: Some(m.id.clone()),
                ranges: vec![[1.0, 9.0]],
                line: Some(fp.clone()),
                ..VoiceprintSource::new(VoiceprintKind::Confirmation, 1.0, 9.0)
            },
            device: None,
            strength: Strength::Confirmed,
            created_at: schema::now(),
        });

        lib.write(|tx| {
            tx.save_person(&ana)?;
            tx.save_voiceprints(&prints)?;
            tx.create_meeting_dir(&m)?;
            tx.save_meeting(&m)?;
            Index::rebuild(tx)?;
            Ok(())
        })
        .unwrap();

        let outcome = super::super::with_index(&lib, |tx, idx| {
            edit_transcript_text(
                tx,
                idx,
                &m.id,
                &[SegmentTextEdit {
                    fingerprint: fp.clone(),
                    text: "Sim, concordo! Beleza, vou enviar amanhã.".into(),
                }],
                None,
                Some("nemo-titanet-large"),
            )
        })
        .unwrap();
        assert!(outcome.changed);
        assert_eq!(outcome.segments, vec![0]);

        let loaded = lib.load_meeting(&m.id).unwrap();
        assert_eq!(
            loaded.segments[0].text,
            "Sim, concordo! Beleza, vou enviar amanhã."
        );
        assert_eq!(
            loaded.segments[0].original_text.as_deref(),
            Some("Sim, concordo. Beleza, vou enviar hoje.")
        );
        let new_fp = segment_fingerprint(&loaded.segments[0]);
        // Line attribution stayed matched to the edited segment.
        assert_eq!(loaded.utterance_people[0].text_sha256, new_fp.text_sha256);
        let attr = super::super::effective_attribution(&loaded);
        assert!(attr[0].line);
        assert_eq!(attr[0].person_id, Some(ana.id.clone()));

        // Line-derived voiceprint fingerprint AND derived ID updated cleanly.
        let updated_prints = lib.load_voiceprints(&ana.id).unwrap();
        assert_eq!(
            updated_prints.embeddings[0].source.line.as_ref(),
            Some(&new_fp)
        );
        let expected_id = updated_prints.embeddings[0].source.id_for(
            &ana.id,
            "nemo-titanet-large",
            schema::VoiceprintOrigin::of_meeting(&loaded),
        );
        assert_eq!(updated_prints.embeddings[0].id, expected_id);
        assert!(super::super::line_sample_supported(
            &loaded,
            &updated_prints.embeddings[0],
            &ana.id
        ));

        // Search finds the corrected text in SQLite FTS.
        let hits = Index::open_readonly(lib.root())
            .unwrap()
            .search(&crate::index::SearchQuery {
                text: Some("amanhã".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(hits.len(), 1);

        // Restore original text brings everything back cleanly.
        let restored = super::super::with_index(&lib, |tx, idx| {
            restore_transcript_text(tx, idx, &m.id, &[new_fp], None, Some("nemo-titanet-large"))
        })
        .unwrap();
        assert!(restored.changed);
        let loaded = lib.load_meeting(&m.id).unwrap();
        assert_eq!(
            loaded.segments[0].text,
            "Sim, concordo. Beleza, vou enviar hoje."
        );
        assert_eq!(loaded.segments[0].original_text, None);
        assert_eq!(loaded.utterance_people[0].text_sha256, fp.text_sha256);

        let prints = lib.load_voiceprints(&ana.id).unwrap();
        let replace = || {
            super::super::with_index(&lib, |tx, idx| {
                super::super::record_review_edit(tx, idx, "nemo-titanet-large", |tx, idx| {
                    let model = Some("nemo-titanet-large");
                    replace_transcript_text(tx, idx, &m.id, "hoje", "já", true, None, model)
                })
            })
        };
        // A failure before the meeting is saved puts the sample back.
        crate::fsutil::fail_next_dir_sync_for(Some(crate::paths::VOICEPRINTS_JSON));
        assert!(replace().is_err());
        assert_eq!(lib.load_voiceprints(&ana.id).unwrap(), prints);
        assert_eq!(lib.load_meeting(&m.id).unwrap(), loaded);
        // A failure after it is saved keeps the one Undo step.
        crate::library::FAIL_AFTER_MEETING_JSON.set(true);
        let (plan, edit) = replace().unwrap();
        assert_eq!(plan.replaced, 1);
        assert_eq!(plan.followup_warnings, ["meeting_save_incomplete"]);
        let saved = lib.load_meeting(&m.id).unwrap();
        assert_eq!(
            saved.segments[0].text,
            "Sim, concordo. Beleza, vou enviar já."
        );
        edit.unwrap().replay(&lib, false).unwrap();
        assert_eq!(lib.load_meeting(&m.id).unwrap().segments, loaded.segments);
        assert_eq!(
            lib.load_voiceprints(&ana.id).unwrap().embeddings,
            prints.embeddings
        );
    }

    #[test]
    fn replace_all_corrects_whole_words_once_and_undoes_in_one_step() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = crate::Library::open(tmp.path()).unwrap();
        let mut m = test_meeting();
        let say = |m: &mut Meeting, ix: usize, speaker: u32, text: &str| {
            let seg = &mut m.segments[ix];
            let word_s = (seg.end - seg.start) / text.split_whitespace().count() as f64;
            seg.words = text
                .split_whitespace()
                .enumerate()
                .map(|(n, word)| Word {
                    text: word.to_owned(),
                    start: seg.start + word_s * n as f64,
                    end: seg.start + word_s * (n + 1) as f64,
                })
                .collect();
            seg.text = text.to_owned();
            seg.speaker = Some(sid(speaker));
        };
        // "jóse", "JOSE\u{301}" and "Jose" are matches. "Joseph" is another
        // word, "Zé" is already right, and "Jose Lima" is split between the
        // two segments of one line.
        say(
            &mut m,
            0,
            1,
            "Oi jóse, a Joseph e JOSE\u{301} ligaram. Jose",
        );
        say(&mut m, 1, 1, "Lima e Zé saíram, Jose.");
        say(&mut m, 2, 2, "Nada aqui.");
        lib.write(|tx| {
            tx.create_meeting_dir(&m)?;
            tx.save_meeting(&m)?;
            Index::rebuild(tx)?;
            Ok(())
        })
        .unwrap();
        let before = lib.load_meeting(&m.id).unwrap();

        let split = plan_meeting_replacement(&before, "jose lima", "Zé Lima", true).unwrap();
        assert_eq!((split.replaced, split.skipped), (0, 1));
        let inside = plan_meeting_replacement(&before, "jose", "Zé", false).unwrap();
        assert_eq!((inside.replaced, inside.skipped), (5, 0));
        assert!(plan_meeting_replacement(&before, " ", "Zé", true).is_err());
        assert!(plan_meeting_replacement(&before, "jose", " ", true).is_err());

        let counted = plan_meeting_replacement(&before, "Jose", "Zé", true).unwrap();
        let revision = counted.revision(&before).unwrap();
        let replace = |revision: &str| {
            super::super::with_index(&lib, |tx, idx| {
                super::super::record_review_edit(tx, idx, "test", |tx, idx| {
                    replace_transcript_text(
                        tx,
                        idx,
                        &m.id,
                        "Jose",
                        "Zé",
                        true,
                        Some(revision),
                        None,
                    )
                })
            })
        };
        let (plan, edit) = replace(&revision).unwrap();
        assert_eq!((plan.replaced, plan.skipped), (4, 0));
        let after = lib.load_meeting(&m.id).unwrap();
        assert_eq!(after.segments[0].text, "Oi Zé, a Joseph e Zé ligaram. Zé");
        assert_eq!(after.segments[1].text, "Lima e Zé saíram, Zé.");
        for (was, now) in before.segments.iter().zip(&after.segments).take(2) {
            assert_eq!(now.original_text.as_deref(), Some(was.text.as_str()));
            assert_eq!((now.start, now.end), (was.start, was.end));
            assert_eq!(now.words[0], was.words[0]);
            assert_eq!(now.words.len(), was.words.len());
        }
        assert_eq!(after.segments[2], before.segments[2]);

        // A piece of a character, twins that no edit can tell apart, and text
        // that already reads right are left alone.
        let mut odd = before.clone();
        odd.segments[0].text = "½ and 1, ﬁle go".into();
        odd.segments[1].text = "Go Go Go".into();
        let one = plan_meeting_replacement(&odd, "1", "2", true).unwrap();
        assert_eq!((one.replaced, one.skipped), (1, 1));
        assert_eq!(one.edits[0].text, "½ and 2, ﬁle go");
        let ligature = plan_meeting_replacement(&odd, "file", "note", true).unwrap();
        assert_eq!(ligature.edits[0].text, "½ and 1, note go");
        let same = plan_meeting_replacement(&odd, "go go", "Go Go", true).unwrap();
        assert_eq!((same.edits.len(), same.replaced, same.skipped), (0, 0, 1));
        odd.segments[2].text = "Go Go Go".into();
        odd.segments[2].start = odd.segments[1].start;
        odd.segments[2].end = odd.segments[1].end;
        let twins = plan_meeting_replacement(&odd, "go", "Stop", true).unwrap();
        assert_eq!(
            (twins.edits.len(), twins.replaced, twins.skipped),
            (1, 1, 6)
        );
        // Nor is a segment corrected into the twin of another.
        for (one, other, skipped) in [("Acorn", "Acron", 1), ("ACRON", "Acron", 2)] {
            odd.segments[1].text = one.into();
            odd.segments[2].text = other.into();
            let twins = plan_meeting_replacement(&odd, "acron", "Acorn", true).unwrap();
            assert!(twins.edits.is_empty(), "{one} and {other} stay");
            assert_eq!((twins.replaced, twins.skipped), (0, skipped));
        }
        for refused in ["´Jose", ".", "Jose,", &"a".repeat(201)] {
            assert!(plan_meeting_replacement(&odd, refused, "x", true).is_err());
        }
        assert!(plan_meeting_replacement(&odd, "go", &"a".repeat(201), true).is_err());

        // The transcript is no longer the one that was previewed.
        assert!(replace(&revision).is_err());
        // What already reads "Zé" is not corrected again.
        let again = plan_meeting_replacement(&after, "ze", "Zé", true).unwrap();
        assert_eq!(again, TextReplacement::default());

        edit.unwrap().replay(&lib, false).unwrap();
        assert_eq!(lib.load_meeting(&m.id).unwrap().segments, before.segments);
    }

    #[test]
    fn split_separates_voices_cleans_speech_and_withdraws_contaminated_voiceprints() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = crate::Library::open(tmp.path()).unwrap();
        let mut m = test_meeting();
        let ana = schema::Person::new(pid("p-a1a1a1"), "Ana Example");
        m.speakers[0].person_id = Some(ana.id.clone());
        m.speakers[0].assignment = Assignment::Confirmed;
        m.recording = Some(schema::Recording {
            state: RecordingState::Available,
            handling: schema::Handling::Copy,
            path: "audio.wav".into(),
            original_path: None,
            sha256: "aa".repeat(32),
            bytes: 100,
            source_sha256: None,
            sources: Vec::new(),
            retention_override: None,
            delete_after: None,
        });

        let mut prints = schema::Voiceprints::empty(ana.id.clone());
        // Contaminated sample covering the merged segment [1.0..9.0]
        prints.embeddings.push(Voiceprint {
            id: "vp-mixed".into(),
            model: "nemo-titanet-large".into(),
            dim: 2,
            vector_b64: schema::encode_vector(&[0.6, 0.8]),
            source: VoiceprintSource {
                meeting_id: Some(m.id.clone()),
                sha256: Some("aa".repeat(32)),
                ranges: vec![[1.0, 9.0]],
                speaker_id: Some(sid(1)),
                ..VoiceprintSource::new(VoiceprintKind::Confirmation, 1.0, 9.0)
            },
            device: None,
            strength: Strength::Confirmed,
            created_at: schema::now(),
        });
        // Clean sample covering only [12.0..14.0]
        prints.embeddings.push(Voiceprint {
            id: "vp-clean".into(),
            model: "nemo-titanet-large".into(),
            dim: 2,
            vector_b64: schema::encode_vector(&[0.6, 0.8]),
            source: VoiceprintSource {
                meeting_id: Some(m.id.clone()),
                sha256: Some("aa".repeat(32)),
                ranges: vec![[12.0, 14.0]],
                speaker_id: Some(sid(1)),
                ..VoiceprintSource::new(VoiceprintKind::Confirmation, 12.0, 14.0)
            },
            device: None,
            strength: Strength::Confirmed,
            created_at: schema::now(),
        });

        lib.write(|tx| {
            tx.save_person(&ana)?;
            tx.save_voiceprints(&prints)?;
            tx.create_meeting_dir(&m)?;
            tx.save_meeting(&m)?;
            Index::rebuild(tx)?;
            Ok(())
        })
        .unwrap();

        let spec = plan_line_split(&m, &[0], 2, SplitSpeakerTarget::NewSpeaker).unwrap();
        let (outcome, edit) = super::super::with_index(&lib, |tx, idx| {
            super::super::record_review_edit(tx, idx, "nemo-titanet-large", |tx, idx| {
                split_transcript_line(tx, idx, &m.id, &spec, "nemo-titanet-large")
            })
        })
        .unwrap();

        assert!(outcome.speaker_created);
        assert_eq!(outcome.new_speaker, sid(3));
        assert_eq!(outcome.left_segment_id, Some(0));
        assert_eq!(outcome.right_segment_ids, vec![3]);
        assert!((outcome.split_at_s - 3.0).abs() < 1e-6);
        assert_eq!(outcome.voiceprints_withdrawn, 1);
        assert!(outcome.reembed_queued);

        let after = lib.load_meeting(&m.id).unwrap();
        assert_eq!(after.segments[0].text, "Sim, concordo.");
        assert_eq!(after.segments[0].speaker, Some(sid(1)));
        assert!((after.segments[0].end - 2.5).abs() < 1e-6);
        assert_eq!(after.segments[1].id, 3);
        assert_eq!(after.segments[1].text, "Beleza, vou enviar hoje.");
        assert_eq!(after.segments[1].speaker, Some(sid(3)));
        assert!((after.segments[1].start - 3.0).abs() < 1e-6);
        assert!((after.segments[1].end - 9.0).abs() < 1e-6);

        // S1 clean_speech no longer includes [2.5..9.0], centroid was cleared, S3 gained [3.0..9.0].
        let s1 = after.speaker(sid(1)).unwrap();
        assert_eq!(s1.clean_speech, vec![[1.0, 2.5], [12.0, 14.0]]);
        assert!(s1.centroid.is_none());
        let s3 = after.speaker(sid(3)).unwrap();
        assert_eq!(s3.clean_speech, vec![[3.0, 9.0]]);
        assert!((s3.talk_s - 6.0).abs() < 1e-6);

        // Contaminated voiceprint was withdrawn; clean sample [12.0..14.0] stayed.
        let vps = lib.load_voiceprints(&ana.id).unwrap();
        assert_eq!(vps.embeddings.len(), 1);
        assert_eq!(vps.embeddings[0].id, "vp-clean");

        // Transcript renders as distinct lines (does NOT re-merge!).
        let people = PeopleLookup::new(vec![ana.clone()]);
        let lines = merge_lines(&transcript(&after, &people, &TranscriptFilter::default()));
        assert_eq!(lines[0].text, "Sim, concordo.");
        assert_eq!(lines[0].speaker, Some(sid(1)));
        assert_eq!(lines[1].text, "Beleza, vou enviar hoje.");
        assert_eq!(lines[1].speaker, Some(sid(3)));

        // Undo restores the exact pre-split state including the withdrawn voiceprint!
        let mut edit = edit.expect("split produced a ReviewEdit");
        edit.replay(&lib, false).unwrap();
        let undone = lib.load_meeting(&m.id).unwrap();
        assert_eq!(undone.segments.len(), 3);
        assert_eq!(
            undone.segments[0].text,
            "Sim, concordo. Beleza, vou enviar hoje."
        );
        assert_eq!(undone.speakers.len(), 2);
        assert_eq!(
            undone.speaker(sid(1)).unwrap().clean_speech,
            vec![[1.0, 9.0], [12.0, 14.0]]
        );
        assert!(undone.speaker(sid(1)).unwrap().centroid.is_some());
        assert_eq!(lib.load_voiceprints(&ana.id).unwrap().embeddings.len(), 2);

        // Redo re-applies the split cleanly!
        edit.replay(&lib, true).unwrap();
        let redone = lib.load_meeting(&m.id).unwrap();
        assert_eq!(redone.segments.len(), 4);
        assert_eq!(redone.speakers.len(), 3);
        assert_eq!(lib.load_voiceprints(&ana.id).unwrap().embeddings.len(), 1);
    }

    #[test]
    fn split_multi_segment_line_between_segments_moves_tail_cleanly() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = crate::Library::open(tmp.path()).unwrap();
        let mut m = test_meeting();
        // Make segments 0 and 1 adjacent on S1 so merge_lines merges them into one line.
        m.segments[0].text = "First part.".into();
        m.segments[0].words = make_words(&[("First", 1.0, 1.5), ("part.", 1.5, 2.0)]);
        m.segments[0].end = 2.0;
        m.segments[1].start = 2.5;
        m.segments[1].end = 6.0;
        m.segments[1].text = "Second part.".into();
        m.segments[1].words = make_words(&[("Second", 2.5, 4.0), ("part.", 4.0, 6.0)]);
        m.speakers[0].clean_speech = vec![[1.0, 2.0], [2.5, 6.0]];

        lib.write(|tx| {
            tx.create_meeting_dir(&m)?;
            tx.save_meeting(&m)?;
            Index::rebuild(tx)?;
            Ok(())
        })
        .unwrap();

        // Split right before "Second" (flat word index 2 -> segment 1 word 0) into existing S2!
        let spec = plan_line_split(
            &m,
            &[0, 1],
            2,
            SplitSpeakerTarget::Speaker { speaker_id: sid(2) },
        )
        .unwrap();
        assert!(spec.split_segment.is_none());
        assert_eq!(spec.trailing_fingerprints.len(), 1);

        let outcome = super::super::with_index(&lib, |tx, idx| {
            split_transcript_line(tx, idx, &m.id, &spec, "nemo-titanet-large")
        })
        .unwrap();
        assert!(!outcome.speaker_created);
        assert_eq!(outcome.new_speaker, sid(2));
        assert_eq!(outcome.right_segment_ids, vec![1]);

        let after = lib.load_meeting(&m.id).unwrap();
        assert_eq!(after.segments[0].speaker, Some(sid(1)));
        assert_eq!(after.segments[1].speaker, Some(sid(2)));
        assert_eq!(
            after.speaker(sid(1)).unwrap().clean_speech,
            vec![[1.0, 2.0]]
        );
        assert_eq!(
            after.speaker(sid(2)).unwrap().clean_speech,
            vec![[2.5, 6.0], [15.0, 18.0]]
        );
    }

    #[test]
    fn plan_line_text_edits_keeps_unchanged_segments_untouched() {
        let mut m = test_meeting();
        m.segments[0].text = "Hello world.".into();
        m.segments[1].text = "Second sentence here.".into();
        let edits =
            plan_line_text_edits(&m, &[0, 1], "Hello BroScribe. Second sentence here.").unwrap();
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].fingerprint, segment_fingerprint(&m.segments[0]));
        assert_eq!(edits[0].text, "Hello BroScribe.");
    }

    #[test]
    fn split_without_word_timings_interpolates_and_accepts_explicit_time() {
        let seg = Segment::new(0, "t0", Some(sid(1)), 10.0, 20.0, "aa bbbbbbbb");
        let (left, right, split_t) = split_segment_at_word(&seg, 1, None, 1).unwrap();
        assert_eq!(left.text, "aa");
        assert_eq!(right.text, "bbbbbbbb");
        // Proportional: 2 / (2 + 8) = 0.2 -> 10.0 + 2.0 = 12.0
        assert!((split_t - 12.0).abs() < 1e-6);
        assert!((left.end - 12.0).abs() < 1e-6);
        assert!((right.start - 12.0).abs() < 1e-6);

        let (left2, right2, split_t2) = split_segment_at_word(&seg, 1, Some(14.5), 1).unwrap();
        assert!((split_t2 - 14.5).abs() < 1e-6);
        assert!((left2.end - 14.5).abs() < 1e-6);
        assert!((right2.start - 14.5).abs() < 1e-6);
    }

    #[test]
    fn split_refuses_overlapping_speech_and_non_contiguous_segments() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = crate::Library::open(tmp.path()).unwrap();
        let mut m = test_meeting();
        m.segments[0].speaker = None;
        m.segments[0].speech_overlap = vec![[2.0, 5.0]];
        m.speakers[0].clean_speech = vec![[12.0, 14.0]];
        // Add a third S1 segment after S2 (id=2) to test non-contiguous rejection.
        m.segments.push(Segment::new(
            3,
            "t0",
            Some(sid(1)),
            19.0,
            20.0,
            "Mais tarde pela primeira voz.",
        ));

        lib.write(|tx| {
            tx.create_meeting_dir(&m)?;
            tx.save_meeting(&m)?;
            Index::rebuild(tx)?;
            Ok(())
        })
        .unwrap();

        let spec = plan_line_split(&m, &[0], 2, SplitSpeakerTarget::NewSpeaker).unwrap();
        let err = super::super::with_index(&lib, |tx, idx| {
            split_transcript_line(tx, idx, &m.id, &spec, "nemo-titanet-large")
        })
        .unwrap_err();
        assert!(matches!(err, Error::InvalidInput(_)));

        // Non-contiguous segments (seg 1 on S1, seg 2 on S2, seg 3 on S1) must be refused.
        let bad_spec = SplitSegmentSpec {
            split_segment: Some(SegmentSplitPoint {
                fingerprint: segment_fingerprint(&m.segments[1]),
                word_index: 1,
                split_at_s: None,
            }),
            trailing_fingerprints: vec![segment_fingerprint(&m.segments[3])],
            target: SplitSpeakerTarget::NewSpeaker,
            fence: None,
        };
        let err = super::super::with_index(&lib, |tx, idx| {
            split_transcript_line(tx, idx, &m.id, &bad_spec, "nemo-titanet-large")
        })
        .unwrap_err();
        assert!(matches!(err, Error::InvalidInput(_)));
    }

    #[test]
    fn edit_and_split_refuse_stale_fingerprint_and_stale_fence() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = crate::Library::open(tmp.path()).unwrap();
        let m = test_meeting();
        lib.write(|tx| {
            tx.create_meeting_dir(&m)?;
            tx.save_meeting(&m)?;
            Index::rebuild(tx)?;
            Ok(())
        })
        .unwrap();

        let mut stale_fp = segment_fingerprint(&m.segments[0]);
        stale_fp.text_sha256 = "00".repeat(32);
        let err = super::super::with_index(&lib, |tx, idx| {
            edit_transcript_text(
                tx,
                idx,
                &m.id,
                &[SegmentTextEdit {
                    fingerprint: stale_fp.clone(),
                    text: "Updated".into(),
                }],
                None,
                None,
            )
        })
        .unwrap_err();
        assert!(matches!(err, Error::InvalidInput(_)));

        let stale_fence = SpeakerFence {
            speaker_namespace: "wrong-namespace".into(),
            grouping_revision: String::new(),
        };
        let err = super::super::with_index(&lib, |tx, idx| {
            edit_transcript_text(
                tx,
                idx,
                &m.id,
                &[SegmentTextEdit {
                    fingerprint: segment_fingerprint(&m.segments[0]),
                    text: "Updated".into(),
                }],
                Some(&stale_fence),
                None,
            )
        })
        .unwrap_err();
        assert!(matches!(
            err,
            Error::Service {
                code: "speakers_reanalysed",
                ..
            }
        ));

        let mut spec = plan_line_split(&m, &[0], 2, SplitSpeakerTarget::NewSpeaker).unwrap();
        spec.fence = Some(stale_fence);
        let err = super::super::with_index(&lib, |tx, idx| {
            split_transcript_line(tx, idx, &m.id, &spec, "nemo-titanet-large")
        })
        .unwrap_err();
        assert!(matches!(
            err,
            Error::Service {
                code: "speakers_reanalysed",
                ..
            }
        ));
    }

    #[test]
    fn undo_split_succeeds_after_background_centroid_worker_populates_centroids() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = crate::Library::open(tmp.path()).unwrap();
        let m = test_meeting();
        lib.write(|tx| {
            tx.create_meeting_dir(&m)?;
            tx.save_meeting(&m)?;
            Index::rebuild(tx)?;
            Ok(())
        })
        .unwrap();

        let spec = plan_line_split(&m, &[0], 2, SplitSpeakerTarget::NewSpeaker).unwrap();
        let (outcome, edit) = super::super::with_index(&lib, |tx, idx| {
            super::super::record_review_edit(tx, idx, "nemo-titanet-large", |tx, idx| {
                split_transcript_line(tx, idx, &m.id, &spec, "nemo-titanet-large")
            })
        })
        .unwrap();
        let mut edit = edit.unwrap();

        // Simulate background centroid worker populating centroids on S1 and S3.
        lib.write(|tx| {
            let mut loaded = tx.library().load_meeting(&m.id)?;
            loaded.speaker_mut(sid(1)).unwrap().centroid =
                Some(Centroid::new("nemo-titanet-large", &[1.0, 0.0], 1));
            loaded.speaker_mut(outcome.new_speaker).unwrap().centroid =
                Some(Centroid::new("nemo-titanet-large", &[0.0, 1.0], 1));
            tx.save_meeting(&loaded)
        })
        .unwrap();

        // Undo must still succeed cleanly and restore S1's original centroid and remove S3.
        edit.replay(&lib, false).unwrap();
        let undone = lib.load_meeting(&m.id).unwrap();
        assert_eq!(undone.speakers.len(), 2);
        assert_eq!(
            undone.speaker(sid(1)).unwrap().centroid,
            m.speaker(sid(1)).unwrap().centroid
        );
        assert_eq!(undone.segments.len(), 3);
    }

    #[test]
    fn undo_split_succeeds_after_background_reidentify_auto_names_new_speaker_and_withdraws_auto_sample()
     {
        let tmp = tempfile::tempdir().unwrap();
        let lib = crate::Library::open(tmp.path()).unwrap();
        let m = test_meeting();
        let bruno = schema::Person::new(pid("p-b2b2b2"), "Bruno Example");
        lib.write(|tx| {
            tx.save_person(&bruno)?;
            tx.create_meeting_dir(&m)?;
            tx.save_meeting(&m)?;
            Index::rebuild(tx)?;
            Ok(())
        })
        .unwrap();

        let spec = plan_line_split(&m, &[0], 2, SplitSpeakerTarget::NewSpeaker).unwrap();
        let (outcome, edit) = super::super::with_index(&lib, |tx, idx| {
            super::super::record_review_edit(tx, idx, "nemo-titanet-large", |tx, idx| {
                split_transcript_line(tx, idx, &m.id, &spec, "nemo-titanet-large")
            })
        })
        .unwrap();
        let mut edit = edit.unwrap();

        // Simulate background centroid refresh + reidentify auto-naming S3 as Bruno + weak sample.
        lib.write(|tx| {
            let mut loaded = tx.library().load_meeting(&m.id)?;
            let sp = loaded.speaker_mut(outcome.new_speaker).unwrap();
            sp.centroid = Some(Centroid::new("nemo-titanet-large", &[0.0, 1.0], 1));
            sp.assignment = Assignment::Auto;
            sp.person_id = Some(bruno.id.clone());
            sp.auto_source = Some(AutoNameSource::Voice);
            sp.score = Some(0.92);
            tx.save_meeting(&loaded)?;

            let mut vps = tx.library().load_voiceprints(&bruno.id)?;
            let mut src = VoiceprintSource {
                meeting_id: Some(m.id.clone()),
                ranges: vec![[3.0, 9.0]],
                ..VoiceprintSource::new(VoiceprintKind::Auto, 3.0, 9.0)
            };
            src.set_speaker(&loaded, outcome.new_speaker);
            vps.embeddings.push(Voiceprint {
                id: "vp-auto-s3".into(),
                model: "nemo-titanet-large".into(),
                dim: 2,
                vector_b64: schema::encode_vector(&[0.0, 1.0]),
                source: src,
                device: None,
                strength: Strength::Weak,
                created_at: schema::now(),
            });
            tx.save_voiceprints(&vps)
        })
        .unwrap();

        // Undo must succeed despite background Auto(Voice) naming AND drop Bruno's weak Auto sample.
        edit.replay(&lib, false).unwrap();
        let undone = lib.load_meeting(&m.id).unwrap();
        assert_eq!(undone.speakers.len(), 2);
        assert!(
            lib.load_voiceprints(&bruno.id)
                .unwrap()
                .embeddings
                .is_empty()
        );
    }

    #[test]
    fn undo_split_into_existing_confirmed_speaker_withdraws_newly_learned_sample() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = crate::Library::open(tmp.path()).unwrap();
        let mut m = test_meeting();
        let bruno = schema::Person::new(pid("p-b2b2b2"), "Bruno Example");
        m.speakers[1].person_id = Some(bruno.id.clone());
        m.speakers[1].assignment = Assignment::Confirmed;
        let mut existing_vps = schema::Voiceprints::empty(bruno.id.clone());
        let mut orig_src = VoiceprintSource {
            meeting_id: Some(m.id.clone()),
            ranges: vec![[15.0, 18.0]],
            ..VoiceprintSource::new(VoiceprintKind::Confirmation, 15.0, 18.0)
        };
        orig_src.set_speaker(&m, sid(2));
        existing_vps.embeddings.push(Voiceprint {
            id: "vp-bruno-orig".into(),
            model: "nemo-titanet-large".into(),
            dim: 2,
            vector_b64: schema::encode_vector(&[0.0, 1.0]),
            source: orig_src,
            device: None,
            strength: Strength::Confirmed,
            created_at: schema::now(),
        });
        lib.write(|tx| {
            tx.save_person(&bruno)?;
            tx.save_voiceprints(&existing_vps)?;
            tx.create_meeting_dir(&m)?;
            tx.save_meeting(&m)?;
            Index::rebuild(tx)?;
            Ok(())
        })
        .unwrap();

        let spec = plan_line_split(
            &m,
            &[0],
            2,
            SplitSpeakerTarget::Speaker { speaker_id: sid(2) },
        )
        .unwrap();
        let (_, edit) = super::super::with_index(&lib, |tx, idx| {
            super::super::record_review_edit(tx, idx, "nemo-titanet-large", |tx, idx| {
                split_transcript_line(tx, idx, &m.id, &spec, "nemo-titanet-large")
            })
        })
        .unwrap();
        let mut edit = edit.unwrap();

        // Simulate confirmation worker saving a new sample from the moved [3..9s] audio on S2.
        lib.write(|tx| {
            let loaded = tx.library().load_meeting(&m.id)?;
            let mut vps = tx.library().load_voiceprints(&bruno.id)?;
            let mut new_src = VoiceprintSource {
                meeting_id: Some(m.id.clone()),
                ranges: vec![[3.0, 9.0]],
                ..VoiceprintSource::new(VoiceprintKind::Confirmation, 3.0, 9.0)
            };
            new_src.set_speaker(&loaded, sid(2));
            vps.embeddings.push(Voiceprint {
                id: "vp-bruno-moved".into(),
                model: "nemo-titanet-large".into(),
                dim: 2,
                vector_b64: schema::encode_vector(&[1.0, 0.0]),
                source: new_src,
                device: None,
                strength: Strength::Confirmed,
                created_at: schema::now(),
            });
            tx.save_voiceprints(&vps)
        })
        .unwrap();

        // Undo must drop the newly learned sample while preserving Bruno's original sample.
        edit.replay(&lib, false).unwrap();
        let after_vps = lib.load_voiceprints(&bruno.id).unwrap();
        assert_eq!(after_vps.embeddings.len(), 1);
        assert_eq!(after_vps.embeddings[0].id, "vp-bruno-orig");

        // Independent confirmations can occupy the slot released by Undo.
        let mut filled = after_vps;
        for i in 1..crate::identity::MAX_CONFIRMED {
            let mut sample = confirmed_sample(&m, sid(2), &format!("other-{i}"), 1.0, 3.0);
            sample.source.meeting_id = Some(MeetingId::parse("m-999999").unwrap());
            filled.embeddings.push(sample);
        }
        lib.write(|tx| tx.save_voiceprints(&filled)).unwrap();
        let before = lib.load_meeting(&m.id).unwrap();
        assert_eq!(
            edit.replay(&lib, true).unwrap_err().code(),
            "identity_edit_changed"
        );
        assert_eq!(lib.load_voiceprints(&bruno.id).unwrap(), filled);
        assert_eq!(lib.load_meeting(&m.id).unwrap(), before);
    }

    #[test]
    fn deleting_sentence_from_merged_line_succeeds_and_restores_completely() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = crate::Library::open(tmp.path()).unwrap();
        let mut m = test_meeting();
        m.segments[0].text = "Thank you for watching.".into();
        m.segments[0].words.clear();
        m.segments[1].text = "Let's start.".into();
        m.segments[1].words.clear();
        lib.write(|tx| {
            tx.create_meeting_dir(&m)?;
            tx.save_meeting(&m)?;
            Index::rebuild(tx)?;
            Ok(())
        })
        .unwrap();

        let edits = plan_line_text_edits(&m, &[0, 1], "Let's start.").unwrap();
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].text, "");
        let outcome = super::super::with_index(&lib, |tx, idx| {
            edit_transcript_text(tx, idx, &m.id, &edits, None, None)
        })
        .unwrap();
        assert!(outcome.changed);

        let after = lib.load_meeting(&m.id).unwrap();
        let people = PeopleLookup::new(vec![]);
        let mut lines = merge_lines(&transcript(&after, &people, &TranscriptFilter::default()));
        crate::transcript::annotate_emptied_edits(&after, &mut lines);
        assert_eq!(lines[0].text, "Let's start.");
        assert!(lines[0].edited);

        // Restoring via plan_line_restore_fingerprints recovers the emptied segment too.
        let restore_fps = plan_line_restore_fingerprints(&after, &lines[0].segment_ids).unwrap();
        assert_eq!(restore_fps.len(), 1);
        super::super::with_index(&lib, |tx, idx| {
            restore_transcript_text(tx, idx, &m.id, &restore_fps, None, None)
        })
        .unwrap();
        let restored = lib.load_meeting(&m.id).unwrap();
        let lines = merge_lines(&transcript(
            &restored,
            &people,
            &TranscriptFilter::default(),
        ));
        assert_eq!(lines[0].text, "Thank you for watching. Let's start.");
        assert!(!lines[0].edited);
    }

    #[test]
    fn realign_appended_words_and_split_preview_interpolation_and_original_text_preservation() {
        // Appending words to a timed ASR segment shares the neighbour's duration so split stays positive.
        let old = make_words(&[("Hello", 0.0, 1.0), ("world", 1.0, 2.0)]);
        let aligned = realign_words(&old, 0.0, 2.0, "Hello world thanks friend");
        assert_eq!(aligned.len(), 4);
        assert!(aligned[2].start < aligned[2].end);
        assert!(aligned[3].start < aligned[3].end);
        assert!((aligned[3].end - 2.0).abs() < 1e-6);

        // Untimed segment preview and saved split match exactly (ignoring spaces).
        let mut m = test_meeting();
        m.segments[0].text = "a a a bbbbbbbbb".into();
        m.segments[0].start = 0.0;
        m.segments[0].end = 10.0;
        m.segments[0].words.clear();
        let slots = line_word_slots(&m, &[0]);
        let (left, right, split_t) = split_segment_at_word(&m.segments[0], 3, None, 99).unwrap();
        assert!((slots[3].start - split_t).abs() < 1e-6);
        assert!((left.end - split_t).abs() < 1e-6);
        assert!((right.start - split_t).abs() < 1e-6);

        // Explicit split time keeps words strictly inside their saved segment bounds.
        let timed = Segment {
            original_text: Some("first wrong".into()),
            words: make_words(&[("first", 0.0, 5.0), ("second", 5.0, 10.0)]),
            ..Segment::new(0, "t0", Some(sid(1)), 0.0, 10.0, "first second")
        };
        let (l, r, t) = split_segment_at_word(&timed, 1, Some(8.0), 5).unwrap();
        assert!((t - 8.0).abs() < 1e-6);
        assert!(l.words.iter().all(|w| w.start >= l.start && w.end <= l.end));
        assert!(r.words.iter().all(|w| w.start >= r.start && w.end <= r.end));
        // Edited half preserves original_text; unedited half clears it.
        assert_eq!(l.original_text, None);
        assert_eq!(r.original_text.as_deref(), Some("wrong"));
    }

    #[test]
    fn mixed_restore_and_edit_is_atomic_when_edit_fingerprint_is_stale() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = crate::Library::open(tmp.path()).unwrap();
        let m = test_meeting();
        lib.write(|tx| {
            tx.create_meeting_dir(&m)?;
            tx.save_meeting(&m)?;
            Index::rebuild(tx)?;
            Ok(())
        })
        .unwrap();

        let orig0 = m.segments[0].text.clone();
        let orig1 = m.segments[1].text.clone();
        let seg0_orig_fp = segment_fingerprint(&m.segments[0]);
        let seg1_orig_fp = segment_fingerprint(&m.segments[1]);
        // First edit seg 0 so it can be restored.
        super::super::with_index(&lib, |tx, idx| {
            edit_transcript_text(
                tx,
                idx,
                &m.id,
                &[SegmentTextEdit {
                    fingerprint: seg0_orig_fp,
                    text: "Hello edited world".into(),
                }],
                None,
                None,
            )
        })
        .unwrap();

        let edited = lib.load_meeting(&m.id).unwrap();
        let seg0_edited_fp = segment_fingerprint(&edited.segments[0]);
        let mut stale_seg1_fp = seg1_orig_fp.clone();
        stale_seg1_fp.text_sha256 = "0".repeat(64);

        // Combined restore(seg0) + stale edit(seg1) must fail WITHOUT committing seg0's restore.
        let err = super::super::with_index(&lib, |tx, idx| {
            apply_transcript_text_edits(
                tx,
                idx,
                &m.id,
                &[SegmentTextEdit {
                    fingerprint: stale_seg1_fp,
                    text: "Updated second".into(),
                }],
                std::slice::from_ref(&seg0_edited_fp),
                None,
                None,
            )
        })
        .unwrap_err();
        assert!(
            err.to_string().contains("reload"),
            "unexpected error: {err}"
        );

        let still_edited = lib.load_meeting(&m.id).unwrap();
        assert_eq!(still_edited.segments[0].text, "Hello edited world");
        assert_eq!(
            still_edited.segments[0].original_text.as_deref(),
            Some(orig0.as_str())
        );

        // Retrying with the valid seg1 fingerprint commits both in one atomic save.
        let outcome = super::super::with_index(&lib, |tx, idx| {
            apply_transcript_text_edits(
                tx,
                idx,
                &m.id,
                &[SegmentTextEdit {
                    fingerprint: seg1_orig_fp,
                    text: "Updated second".into(),
                }],
                &[seg0_edited_fp],
                None,
                None,
            )
        })
        .unwrap();
        assert!(outcome.changed);
        let final_m = lib.load_meeting(&m.id).unwrap();
        assert_eq!(final_m.segments[0].text, orig0);
        assert_eq!(final_m.segments[0].original_text, None);
        assert_eq!(final_m.segments[1].text, "Updated second");
        assert_eq!(
            final_m.segments[1].original_text.as_deref(),
            Some(orig1.as_str())
        );
    }

    #[test]
    fn undo_split_into_speaker_without_centroid_clears_worker_centroid_and_requeues_reembed() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = crate::Library::open(tmp.path()).unwrap();
        let mut m = test_meeting();
        // Existing same-track speaker S2 starts with centroid = None (e.g. previous split pending).
        m.speakers[1].centroid = None;
        m.speakers[1].clean_speech = vec![[15.0, 18.0]];
        m.recording = Some(schema::Recording {
            state: RecordingState::Available,
            handling: schema::Handling::Copy,
            path: "audio.wav".into(),
            original_path: None,
            sha256: "aa".repeat(32),
            bytes: 100,
            source_sha256: None,
            sources: Vec::new(),
            retention_override: None,
            delete_after: None,
        });
        let bruno = schema::Person::new(pid("p-b2b2b2"), "Bruno Example");
        lib.write(|tx| {
            tx.save_person(&bruno)?;
            tx.create_meeting_dir(&m)?;
            tx.save_meeting(&m)?;
            Index::rebuild(tx)?;
            Ok(())
        })
        .unwrap();

        let spec = SplitSegmentSpec {
            split_segment: Some(SegmentSplitPoint {
                fingerprint: segment_fingerprint(&m.segments[0]),
                word_index: 2,
                split_at_s: None,
            }),
            trailing_fingerprints: Vec::new(),
            target: SplitSpeakerTarget::Speaker { speaker_id: sid(2) },
            fence: Some(SpeakerFence::of(&m)),
        };

        let (_, Some(mut edit)) = super::super::with_index(&lib, |tx, idx| {
            super::super::record_review_edit(tx, idx, "nemo-titanet-large", |tx, idx| {
                split_transcript_line(tx, idx, &m.id, &spec, "nemo-titanet-large")
            })
        })
        .unwrap() else {
            panic!("expected review edit receipt");
        };

        // Verify the split queued centroid refresh targeting S2, then simulate the worker
        // populating S2's centroid (computed from S2's turns + moved audio) and auto-naming S2.
        let q = crate::queue::Queue::open(lib.root()).unwrap();
        assert!(
            q.list(crate::queue::CONFIRM_KIND).unwrap().iter().any(|j| {
                j.key.contains("/centroids/")
                    && serde_json::from_value::<SpeakerCentroidsInput>(j.input.clone())
                        .is_ok_and(|inp| inp.speakers.contains(&sid(2)))
            }),
            "split should queue centroid refresh targeting S2"
        );
        lib.write(|tx| {
            let mut loaded = tx.library().load_meeting(&m.id)?;
            let sp2 = loaded.speaker_mut(sid(2)).unwrap();
            sp2.centroid = Some(schema::Centroid {
                model: "nemo-titanet-large".into(),
                dim: 2,
                vector_b64: schema::encode_vector(&[0.0, 1.0]),
                n_turns: 2,
                ranges: vec![[3.0, 6.0], [15.0, 18.0]],
            });
            sp2.assignment = Assignment::Auto;
            sp2.person_id = Some(bruno.id.clone());
            sp2.auto_source = Some(schema::AutoNameSource::Voice);
            sp2.score = Some(0.91);
            tx.save_meeting(&loaded)
        })
        .unwrap();

        let jobs_before_undo: BTreeSet<_> = q
            .list(crate::queue::CONFIRM_KIND)
            .unwrap()
            .into_iter()
            .map(|j| j.key)
            .collect();

        // Undo must restore S2's clean_speech, clear the contaminated centroid,
        // and queue a new centroid refresh job for S2.
        edit.replay(&lib, false).unwrap();

        let after_undo = lib.load_meeting(&m.id).unwrap();
        let sp2 = after_undo.speaker(sid(2)).unwrap();
        assert_eq!(sp2.clean_speech, vec![[15.0, 18.0]]);
        assert_eq!(
            sp2.centroid, None,
            "Undo must clear worker-populated centroid"
        );
        assert_eq!(sp2.assignment, Assignment::None);

        let new_centroid_jobs: Vec<_> = q
            .list(crate::queue::CONFIRM_KIND)
            .unwrap()
            .into_iter()
            .filter(|j| j.key.contains("/centroids/") && !jobs_before_undo.contains(&j.key))
            .collect();
        assert!(
            new_centroid_jobs.iter().any(|j| {
                serde_json::from_value::<SpeakerCentroidsInput>(j.input.clone())
                    .is_ok_and(|inp| inp.speakers.contains(&sid(2)))
            }),
            "Undo must queue centroid re-embedding for S2"
        );

        // Even if Undo's background worker populates S2's centroid and auto-names S2,
        // Redo must still succeed, clear S2's centroid, and re-queue centroid refresh.
        lib.write(|tx| {
            let mut loaded = tx.library().load_meeting(&m.id)?;
            let sp2 = loaded.speaker_mut(sid(2)).unwrap();
            sp2.centroid = Some(schema::Centroid {
                model: "nemo-titanet-large".into(),
                dim: 2,
                vector_b64: schema::encode_vector(&[1.0, 0.0]),
                n_turns: 1,
                ranges: vec![[15.0, 18.0]],
            });
            sp2.assignment = Assignment::Auto;
            sp2.person_id = Some(bruno.id.clone());
            sp2.auto_source = Some(schema::AutoNameSource::Voice);
            sp2.score = Some(0.88);
            tx.save_meeting(&loaded)
        })
        .unwrap();

        let jobs_before_redo: BTreeSet<_> = q
            .list(crate::queue::CONFIRM_KIND)
            .unwrap()
            .into_iter()
            .map(|j| j.key)
            .collect();

        edit.replay(&lib, true).unwrap();
        let after_redo = lib.load_meeting(&m.id).unwrap();
        let sp2_redo = after_redo.speaker(sid(2)).unwrap();
        assert_eq!(sp2_redo.centroid, None);
        assert_eq!(sp2_redo.assignment, Assignment::None);
        assert!(sp2_redo.clean_speech.len() >= 2);
        let redo_centroid_jobs: Vec<_> = q
            .list(crate::queue::CONFIRM_KIND)
            .unwrap()
            .into_iter()
            .filter(|j| j.key.contains("/centroids/") && !jobs_before_redo.contains(&j.key))
            .collect();
        assert!(
            redo_centroid_jobs.iter().any(|j| {
                serde_json::from_value::<SpeakerCentroidsInput>(j.input.clone())
                    .is_ok_and(|inp| inp.speakers.contains(&sid(2)))
            }),
            "Redo must queue a new centroid re-embedding job targeting S2"
        );
    }

    #[test]
    fn deleting_sentence_from_attributed_merged_line_keeps_edited_badge_and_restores() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = crate::Library::open(tmp.path()).unwrap();
        let mut m = test_meeting();
        let ana = schema::Person::new(pid("p-a1a1a1"), "Ana Example");
        m.segments[0].text = "Thank you for watching.".into();
        m.segments[0].words.clear();
        m.segments[1].text = "Let's start.".into();
        m.segments[1].words.clear();
        let fp0 = segment_fingerprint(&m.segments[0]);
        let fp1 = segment_fingerprint(&m.segments[1]);
        lib.write(|tx| {
            tx.save_person(&ana)?;
            tx.create_meeting_dir(&m)?;
            tx.save_meeting(&m)?;
            Index::rebuild(tx)?;
            Ok(())
        })
        .unwrap();
        super::super::with_index(&lib, |tx, idx| {
            super::super::set_utterance_people(
                tx,
                idx,
                &m.id,
                &[fp0, fp1],
                Some(ana.id.as_str()),
                "nemo-titanet-large",
            )
        })
        .unwrap();

        let attributed = lib.load_meeting(&m.id).unwrap();
        let edits = plan_line_text_edits(&attributed, &[0, 1], "Let's start.").unwrap();
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].text, "");
        super::super::with_index(&lib, |tx, idx| {
            edit_transcript_text(tx, idx, &m.id, &edits, None, Some("nemo-titanet-large"))
        })
        .unwrap();

        let after = lib.load_meeting(&m.id).unwrap();
        // Voice evidence on the emptied segment was dropped, leaving only segment 1 attributed.
        assert_eq!(after.utterance_people.len(), 1);
        assert_eq!(after.utterance_people[0].start, after.segments[1].start);

        let people = PeopleLookup::new(vec![ana.clone()]);
        let mut lines = merge_lines(&transcript(&after, &people, &TranscriptFilter::default()));
        crate::transcript::annotate_emptied_edits(&after, &mut lines);
        assert_eq!(lines[0].text, "Let's start.");
        assert!(
            lines[0].edited,
            "attributed line with adjacent emptied segment must stay marked edited"
        );

        let restore_fps = plan_line_restore_fingerprints(&after, &lines[0].segment_ids).unwrap();
        assert_eq!(restore_fps.len(), 1);
        super::super::with_index(&lib, |tx, idx| {
            restore_transcript_text(
                tx,
                idx,
                &m.id,
                &restore_fps,
                None,
                Some("nemo-titanet-large"),
            )
        })
        .unwrap();
        let restored = lib.load_meeting(&m.id).unwrap();
        assert_eq!(restored.segments[0].text, "Thank you for watching.");
        assert_eq!(restored.segments[0].original_text, None);
    }

    #[test]
    fn undo_split_restores_evicted_pre_split_sample_and_allows_undo_after_undone_confirmation() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = crate::Library::open(tmp.path()).unwrap();
        let mut m = test_meeting();
        let bruno = schema::Person::new(pid("p-b2b2b2"), "Bruno Example");
        m.speakers[1].person_id = Some(bruno.id.clone());
        m.speakers[1].assignment = Assignment::Confirmed;
        let mut orig_vps = schema::Voiceprints::empty(bruno.id.clone());
        let mut centroid_src = VoiceprintSource {
            meeting_id: Some(m.id.clone()),
            ..VoiceprintSource::new(VoiceprintKind::Confirmation, 15.0, 18.0)
        };
        centroid_src.set_speaker(&m, sid(2));
        orig_vps.embeddings.push(Voiceprint {
            id: "vp-bruno-centroid".into(),
            model: "nemo-titanet-large".into(),
            dim: 2,
            vector_b64: schema::encode_vector(&[0.0, 1.0]),
            source: centroid_src,
            device: None,
            strength: Strength::Confirmed,
            created_at: schema::now(),
        });
        lib.write(|tx| {
            tx.save_person(&bruno)?;
            tx.save_voiceprints(&orig_vps)?;
            tx.create_meeting_dir(&m)?;
            tx.save_meeting(&m)?;
            Index::rebuild(tx)?;
            Ok(())
        })
        .unwrap();

        // Part 1: Split into confirmed Bruno; worker adds ranged sample AND evicts old centroid sample.
        let spec = SplitSegmentSpec {
            split_segment: Some(SegmentSplitPoint {
                fingerprint: segment_fingerprint(&m.segments[0]),
                word_index: 2,
                split_at_s: None,
            }),
            trailing_fingerprints: Vec::new(),
            target: SplitSpeakerTarget::Speaker { speaker_id: sid(2) },
            fence: Some(SpeakerFence::of(&m)),
        };
        let (_, Some(mut split_edit)) = super::super::with_index(&lib, |tx, idx| {
            super::super::record_review_edit(tx, idx, "nemo-titanet-large", |tx, idx| {
                split_transcript_line(tx, idx, &m.id, &spec, "nemo-titanet-large")
            })
        })
        .unwrap() else {
            panic!("expected split receipt");
        };
        lib.write(|tx| {
            let loaded = tx.library().load_meeting(&m.id)?;
            let mut vps = tx.library().load_voiceprints(&bruno.id)?;
            vps.embeddings.retain(|vp| vp.id != "vp-bruno-centroid");
            let mut ranged_src = VoiceprintSource {
                meeting_id: Some(m.id.clone()),
                ranges: vec![[3.0, 9.0]],
                ..VoiceprintSource::new(VoiceprintKind::Confirmation, 3.0, 9.0)
            };
            ranged_src.set_speaker(&loaded, sid(2));
            vps.embeddings.push(Voiceprint {
                id: "vp-bruno-ranged".into(),
                model: "nemo-titanet-large".into(),
                dim: 2,
                vector_b64: schema::encode_vector(&[1.0, 0.0]),
                source: ranged_src,
                device: None,
                strength: Strength::Confirmed,
                created_at: schema::now(),
            });
            tx.save_voiceprints(&vps)
        })
        .unwrap();

        split_edit.replay(&lib, false).unwrap();
        let after_undo_vps = lib.load_voiceprints(&bruno.id).unwrap();
        assert_eq!(after_undo_vps.embeddings.len(), 1);
        assert_eq!(after_undo_vps.embeddings[0].id, "vp-bruno-centroid");

        // Part 2: Split into a new speaker S3, confirm S3, undo confirmation (leaving
        // `live_speaker_override = true`), enqueue a playback-cache job, then undo split.
        let m_now = lib.load_meeting(&m.id).unwrap();
        let new_spec = SplitSegmentSpec {
            split_segment: Some(SegmentSplitPoint {
                fingerprint: segment_fingerprint(&m_now.segments[0]),
                word_index: 2,
                split_at_s: None,
            }),
            trailing_fingerprints: Vec::new(),
            target: SplitSpeakerTarget::NewSpeaker,
            fence: Some(SpeakerFence::of(&m_now)),
        };
        let (split_out, Some(mut new_split_edit)) = super::super::with_index(&lib, |tx, idx| {
            super::super::record_review_edit(tx, idx, "nemo-titanet-large", |tx, idx| {
                split_transcript_line(tx, idx, &m.id, &new_spec, "nemo-titanet-large")
            })
        })
        .unwrap() else {
            panic!("expected new-speaker split receipt");
        };
        let (_, Some(mut confirm_edit)) = super::super::with_index(&lib, |tx, idx| {
            super::super::record_review_edit(tx, idx, "nemo-titanet-large", |tx, idx| {
                super::super::name_speaker(
                    tx,
                    idx,
                    &m.id,
                    split_out.new_speaker,
                    bruno.id.as_str(),
                    Vec::new(),
                    "nemo-titanet-large",
                )
            })
        })
        .unwrap() else {
            panic!("expected confirmation receipt");
        };
        confirm_edit.replay(&lib, false).unwrap();
        let after_confirm_undo = lib.load_meeting(&m.id).unwrap();
        assert!(
            after_confirm_undo
                .speaker(split_out.new_speaker)
                .unwrap()
                .live_speaker_override
        );

        // An active playback-cache job must not block immediate split Undo.
        lib.write(|tx| {
            let q = crate::queue::Queue::open(tx.root())?;
            q.enqueue(
                tx,
                crate::queue::PLAYBACK_KIND,
                &format!("{}/audio", m.id),
                serde_json::json!({ "meeting_id": m.id }),
            )?;
            Ok(())
        })
        .unwrap();

        new_split_edit.replay(&lib, false).unwrap();
        assert!(
            lib.load_meeting(&m.id)
                .unwrap()
                .speaker(split_out.new_speaker)
                .is_none()
        );
    }

    // ---- merging adjacent lines ----

    fn available_recording() -> schema::Recording {
        schema::Recording {
            state: RecordingState::Available,
            handling: schema::Handling::Copy,
            path: "audio.wav".into(),
            original_path: None,
            sha256: "aa".repeat(32),
            bytes: 100,
            source_sha256: None,
            sources: Vec::new(),
            retention_override: None,
            delete_after: None,
        }
    }

    fn merge_library(
        m: &Meeting,
        people: &[&schema::Person],
    ) -> (tempfile::TempDir, crate::Library) {
        let tmp = tempfile::tempdir().unwrap();
        let lib = crate::Library::open(tmp.path()).unwrap();
        lib.write(|tx| {
            for person in people {
                tx.save_person(person)?;
            }
            tx.create_meeting_dir(m)?;
            tx.save_meeting(m)?;
            Index::rebuild(tx)?;
            Ok(())
        })
        .unwrap();
        (tmp, lib)
    }

    fn recorded_merge(
        lib: &crate::Library,
        meeting: &MeetingId,
        spec: &MergeLinesSpec,
    ) -> (MergeLinesOutcome, ReviewEdit) {
        let (outcome, edit) = super::super::with_index(lib, |tx, idx| {
            super::super::record_review_edit(tx, idx, "nemo-titanet-large", |tx, idx| {
                merge_transcript_lines(
                    tx,
                    idx,
                    meeting,
                    spec,
                    "nemo-titanet-large",
                    &Default::default(),
                )
            })
        })
        .unwrap();
        (outcome, edit.expect("a merge leaves an Undo receipt"))
    }

    use super::super::ReviewEdit;

    #[test]
    fn merge_same_speaker_withdraws_samples_that_conflict_with_line_attribution() {
        let ana = schema::Person::new(pid("p-a1a1a1"), "Synthetic Ana");
        let bob = schema::Person::new(pid("p-b2b2b2"), "Synthetic Bob");
        let mut meeting = test_meeting();
        meeting.speakers[0].assignment = Assignment::Confirmed;
        meeting.speakers[0].person_id = Some(ana.id.clone());
        meeting.utterance_people = [&meeting.segments[0], &meeting.segments[1]]
            .into_iter()
            .zip([&bob.id, &ana.id])
            .map(|(segment, person)| {
                let fp = segment_fingerprint(segment);
                UtterancePerson {
                    track: fp.track,
                    start: fp.start,
                    end: fp.end,
                    text_sha256: fp.text_sha256,
                    person_id: person.clone(),
                    at: schema::now(),
                    live_decision: None,
                }
            })
            .collect();
        let (_tmp, lib) = merge_library(&meeting, &[&ana, &bob]);
        let mut prints = schema::Voiceprints::empty(ana.id.clone());
        prints.embeddings.push(Voiceprint {
            id: "vp-second-line".into(),
            model: "nemo-titanet-large".into(),
            dim: 2,
            vector_b64: schema::encode_vector(&[1.0, 0.0]),
            source: VoiceprintSource {
                meeting_id: Some(meeting.id.clone()),
                ranges: vec![[12.0, 14.0]],
                speaker_id: Some(sid(1)),
                speaker_namespace: meeting.speaker_namespace.clone(),
                ..VoiceprintSource::new(VoiceprintKind::Confirmation, 12.0, 14.0)
            },
            device: None,
            strength: Strength::Confirmed,
            created_at: schema::now(),
        });
        // An older spanning sample already conflicts with Bob's first line.
        // Undo must restore the second line alone, without reviving that sample.
        let mut spanning = prints.embeddings[0].clone();
        spanning.id = "vp-both-lines".into();
        spanning.source.start = 1.0;
        spanning.source.ranges.insert(0, [1.0, 9.0]);
        let mut before = prints.clone();
        before.embeddings.push(spanning);
        lib.write(|tx| tx.save_voiceprints(&before)).unwrap();

        let spec = plan_line_merge(&meeting, &[0], MergeKeep::First).unwrap();
        let (outcome, mut edit) = recorded_merge(&lib, &meeting.id, &spec);
        assert_eq!(outcome.voiceprints_withdrawn, 2);
        assert!(lib.load_voiceprints(&ana.id).unwrap().embeddings.is_empty());
        edit.replay(&lib, false).unwrap();
        assert_eq!(lib.load_voiceprints(&ana.id).unwrap(), prints);
        let mut extra = prints.embeddings[0].clone();
        extra.id = "vp-relearned-after-undo".into();
        prints.embeddings.push(extra);
        lib.write(|tx| tx.save_voiceprints(&prints)).unwrap();
        edit.replay(&lib, true).unwrap();
        assert!(lib.load_voiceprints(&ana.id).unwrap().embeddings.is_empty());
    }

    /// Segments, line corrections and the speakers' evidence: what Undo restores.
    fn evidence(m: &Meeting) -> String {
        let speakers: Vec<_> = m
            .speakers
            .iter()
            .map(|s| {
                (
                    s.id,
                    s.talk_s.to_bits(),
                    s.clean_speech.clone(),
                    s.centroid.is_some(),
                )
            })
            .collect();
        format!("{:?}\n{:?}\n{speakers:?}", m.segments, m.utterance_people)
    }

    fn queued_centroid_speakers(lib: &crate::Library) -> BTreeSet<SpeakerId> {
        crate::queue::Queue::open(lib.root())
            .unwrap()
            .list(crate::queue::CONFIRM_KIND)
            .unwrap()
            .iter()
            .filter(|j| j.key.contains("/centroids/"))
            .filter_map(|j| serde_json::from_value::<SpeakerCentroidsInput>(j.input.clone()).ok())
            .flat_map(|input| input.speakers)
            .collect()
    }

    #[test]
    fn merge_reassigns_without_touching_segments_removes_emptied_speaker_and_undo_restores_it() {
        let mut m = test_meeting();
        m.recording = Some(available_recording());
        let other = schema::Person::new(pid("p-111222"), "Other Example");
        let (_tmp, lib) = merge_library(&m, &[&other]);
        // An unrelated broken profile must not prevent the merge or its replay.
        std::fs::write(
            lib.person_dir(&other.id)
                .join(crate::paths::VOICEPRINTS_JSON),
            b"{",
        )
        .unwrap();
        let spec = plan_line_merge(&m, &[0], MergeKeep::First).unwrap();
        assert_eq!(spec.first.len(), 2);
        assert_eq!(spec.second.len(), 1);

        let (outcome, mut edit) = recorded_merge(&lib, &m.id, &spec);
        assert_eq!(outcome.speaker, sid(1));
        assert_eq!(outcome.previous_speaker, sid(2));
        assert_eq!(outcome.moved_segment_ids, vec![2]);
        assert!(outcome.speaker_removed);
        assert!(
            !outcome.reembed_queued,
            "S1 keeps its centroid; nothing to rebuild"
        );

        let merged = lib.load_meeting(&m.id).unwrap();
        // Segments are reassigned, never rewritten or dropped.
        assert_eq!(merged.segments.len(), 3);
        for (before, after) in m.segments.iter().zip(&merged.segments) {
            let mut expected = before.clone();
            if before.id == 2 {
                expected.speaker = Some(sid(1));
            }
            assert_eq!(*after, expected);
        }
        assert_eq!(merged.speakers.len(), 1);
        let s1 = merged.speaker(sid(1)).unwrap();
        assert!((s1.talk_s - 13.0).abs() < 1e-9);
        assert_eq!(
            s1.clean_speech,
            vec![[1.0, 9.0], [12.0, 14.0], [15.0, 18.0]]
        );
        assert_eq!(chronological_line_runs(&merged, false).len(), 1);
        // The core op never queues search vectors; its caller does.
        let queue = crate::queue::Queue::open(lib.root()).unwrap();
        assert!(queue.list(crate::queue::VECTORS_KIND).unwrap().is_empty());

        edit.replay(&lib, false).unwrap();
        let undone = lib.load_meeting(&m.id).unwrap();
        assert_eq!(evidence(&undone), evidence(&m));
        assert_eq!(undone.speakers.len(), 2);
        assert_eq!(
            undone.speaker(sid(2)).unwrap().clean_speech,
            vec![[15.0, 18.0]]
        );
        assert!(
            queued_centroid_speakers(&lib).contains(&sid(2)),
            "Undo restores S2 without a centroid and must schedule re-embedding"
        );

        edit.replay(&lib, true).unwrap();
        let redone = lib.load_meeting(&m.id).unwrap();
        assert_eq!(evidence(&redone), evidence(&merged));
        assert!(redone.speaker(sid(2)).is_none());
    }

    #[test]
    fn merge_into_the_later_speaker_withdraws_contaminated_voiceprints_and_undo_returns_them() {
        let mut m = test_meeting();
        m.recording = Some(available_recording());
        let ana = schema::Person::new(pid("p-a1a1a1"), "Ana Example");
        m.speakers[0].person_id = Some(ana.id.clone());
        m.speakers[0].assignment = Assignment::Confirmed;
        let mut prints = schema::Voiceprints::empty(ana.id.clone());
        for (id, from, to) in [("vp-a", 1.0_f32, 9.0_f32), ("vp-b", 12.0, 14.0)] {
            prints.embeddings.push(Voiceprint {
                id: id.into(),
                model: "nemo-titanet-large".into(),
                dim: 2,
                vector_b64: schema::encode_vector(&[0.6, 0.8]),
                source: schema::VoiceprintSource {
                    meeting_id: Some(m.id.clone()),
                    sha256: Some("aa".repeat(32)),
                    ranges: vec![[from, to]],
                    speaker_id: Some(sid(1)),
                    ..schema::VoiceprintSource::new(
                        VoiceprintKind::Confirmation,
                        f64::from(from),
                        f64::from(to),
                    )
                },
                device: None,
                strength: Strength::Confirmed,
                created_at: schema::now(),
            });
        }
        let (_tmp, lib) = merge_library(&m, &[&ana]);
        lib.write(|tx| tx.save_voiceprints(&prints)).unwrap();

        // Failure after the profile rename, before the meeting rename.
        let spec = plan_line_merge(&m, &[0], MergeKeep::Second).unwrap();
        crate::fsutil::fail_next_dir_sync_for(Some(crate::paths::VOICEPRINTS_JSON));
        let failed = super::super::with_index(&lib, |tx, idx| {
            merge_transcript_lines(
                tx,
                idx,
                &m.id,
                &spec,
                "nemo-titanet-large",
                &Default::default(),
            )
        });
        assert!(failed.is_err());
        assert_eq!(lib.load_voiceprints(&ana.id).unwrap(), prints);
        assert_eq!(lib.load_meeting(&m.id).unwrap(), m);

        // A failure after the meeting rename leaves the merge undoable.
        crate::fsutil::fail_next_dir_sync_for(Some(crate::paths::MEETING_JSON));
        let (outcome, mut edit) = recorded_merge(&lib, &m.id, &spec);
        assert_eq!(outcome.followup_warnings, ["meeting_save_incomplete"]);
        assert_eq!(outcome.speaker, sid(2));
        assert_eq!(outcome.moved_segment_ids, vec![0, 1]);
        assert_eq!(outcome.voiceprints_withdrawn, 2);
        assert!(outcome.reembed_queued);
        assert!(
            !outcome.speaker_removed,
            "a confirmed speaker is a decision and is never removed"
        );

        let merged = lib.load_meeting(&m.id).unwrap();
        let s1 = merged.speaker(sid(1)).unwrap();
        assert_eq!(s1.assignment, Assignment::Confirmed);
        assert!(s1.centroid.is_none());
        assert!(s1.clean_speech.is_empty());
        assert!(s1.talk_s.abs() < 1e-9);
        assert!(lib.load_voiceprints(&ana.id).unwrap().embeddings.is_empty());
        assert_eq!(queued_centroid_speakers(&lib), BTreeSet::from([sid(2)]));

        crate::library::FAIL_AFTER_MEETING_JSON.set(true);
        let warning = edit
            .replay_checked(&lib, false, || Ok(()))
            .unwrap()
            .unwrap();
        assert_eq!(warning.0, "meeting_save_incomplete");
        assert_eq!(lib.load_voiceprints(&ana.id).unwrap().embeddings.len(), 2);
        assert_eq!(evidence(&lib.load_meeting(&m.id).unwrap()), evidence(&m));
        edit.replay(&lib, true).unwrap();
        assert!(lib.load_voiceprints(&ana.id).unwrap().embeddings.is_empty());

        assert_eq!(queued_centroid_speakers(&lib), BTreeSet::from([sid(2)]));

        // A separate correction must not be contradicted by a restored sample.
        let line = segment_fingerprint(&merged.segments[0]);
        let corrected = super::super::with_index(&lib, |tx, idx| {
            super::super::set_utterance_people(
                tx,
                idx,
                &m.id,
                &[line],
                Some("Synthetic Bo"),
                "nemo-titanet-large",
            )
        })
        .unwrap();
        assert_eq!(
            edit.replay(&lib, false).unwrap_err().code(),
            "identity_edit_changed"
        );
        assert_eq!(lib.load_meeting(&m.id).unwrap(), corrected);
        assert!(lib.load_voiceprints(&ana.id).unwrap().embeddings.is_empty());
    }

    #[test]
    fn merge_refuses_unsafe_requests_and_leaves_the_meeting_untouched() {
        let mut m = test_meeting();
        m.segments[1].speaker = Some(sid(2));
        m.segments[2].speaker = Some(sid(1));
        m.segments[0].words.clear();
        let (_tmp, lib) = merge_library(&m, &[]);
        let before = lib.load_meeting(&m.id).unwrap();
        let try_merge = |spec: &MergeLinesSpec| {
            super::super::with_index(&lib, |tx, idx| {
                merge_transcript_lines(
                    tx,
                    idx,
                    &m.id,
                    spec,
                    "nemo-titanet-large",
                    &Default::default(),
                )
            })
            .unwrap_err()
        };
        let good = plan_line_merge(&m, &[0], MergeKeep::First).unwrap();
        assert_eq!(good.first.len(), 1);

        // Non-adjacent lines: S1 [0] and S1 [2] have S2 between them.
        let mut far = good.clone();
        far.second = vec![segment_fingerprint(&m.segments[2])];
        assert!(try_merge(&far).to_string().contains("adjacent"));

        let mut empty = good.clone();
        empty.second.clear();
        assert!(try_merge(&empty).to_string().contains("Give both lines"));
        let mut stale_text = good.clone();
        stale_text.second[0].text_sha256 = "00".repeat(32);
        assert!(try_merge(&stale_text).to_string().contains("changed"));

        // Wrong expectation of the line corrections.
        let mut person = good.clone();
        person.second_person = Some(pid("p-b2b2b2"));
        assert!(try_merge(&person).to_string().contains("changed"));

        // Stale speaker fence or revision.
        let mut fence = good.clone();
        fence.fence = Some(SpeakerFence {
            speaker_namespace: m.speaker_namespace.clone(),
            grouping_revision: "other".into(),
        });
        assert_eq!(try_merge(&fence).code(), "speakers_regrouped");
        let mut revision = good.clone();
        revision.speaker_revisions.insert(sid(2), "stale".into());
        assert_eq!(try_merge(&revision).code(), "speaker_changed");

        assert_eq!(lib.load_meeting(&m.id).unwrap(), before);

        // The first segment alone is a valid fingerprint but only part of S1's line.
        let multi = test_meeting();
        lib.write(|tx| tx.save_meeting(&multi)).unwrap();
        let mut partial = plan_line_merge(&multi, &[0, 1], MergeKeep::First).unwrap();
        partial.first.pop();
        assert_eq!(partial.first.len(), 1);
        assert!(try_merge(&partial).to_string().contains("changed"));

        // Overlapping speech.
        let mut overlap = m.clone();
        overlap.segments[1].speech_overlap = vec![[12.0, 13.0]];
        lib.write(|tx| tx.save_meeting(&overlap)).unwrap();
        let spec = plan_line_merge(&overlap, &[0], MergeKeep::First).unwrap();
        assert!(try_merge(&spec).to_string().contains("Overlapping"));

        // Speakers on different audio tracks.
        let mut tracks = m.clone();
        tracks.speakers[1].track = "t1".into();
        tracks.segments[1].track = "t1".into();
        lib.write(|tx| tx.save_meeting(&tracks)).unwrap();
        let spec = plan_line_merge(&tracks, &[0], MergeKeep::First).unwrap();
        assert!(try_merge(&spec).to_string().contains("audio tracks"));

        // No line follows the last one.
        assert!(plan_line_merge(&m, &[2], MergeKeep::First).is_err());
    }

    #[test]
    fn merge_harmonizes_line_corrections_and_undo_restores_them() {
        let mut m = test_meeting();
        m.recording = Some(available_recording());
        let bob = schema::Person::new(pid("p-b2b2b2"), "Bruno Example");
        let (_tmp, lib) = merge_library(&m, &[&bob]);
        let fp2 = segment_fingerprint(&m.segments[2]);
        super::super::with_index(&lib, |tx, idx| {
            super::super::set_utterance_people(
                tx,
                idx,
                &m.id,
                &[fp2],
                Some(bob.id.as_str()),
                "nemo-titanet-large",
            )
        })
        .unwrap();
        let attributed = lib.load_meeting(&m.id).unwrap();
        assert_eq!(attributed.utterance_people.len(), 1);

        // Keeping the earlier line drops the later line's correction.
        let spec = plan_line_merge(&attributed, &[0], MergeKeep::First).unwrap();
        assert_eq!(spec.second_person.as_ref(), Some(&bob.id));
        let (_, mut edit) = recorded_merge(&lib, &m.id, &spec);
        let merged = lib.load_meeting(&m.id).unwrap();
        assert!(merged.utterance_people.is_empty());
        assert_eq!(chronological_line_runs(&merged, false).len(), 1);
        edit.replay(&lib, false).unwrap();
        assert_eq!(
            evidence(&lib.load_meeting(&m.id).unwrap()),
            evidence(&attributed)
        );

        // Keeping the later line gives the earlier segments its correction.
        let spec = plan_line_merge(&attributed, &[0], MergeKeep::Second).unwrap();
        let (outcome, mut edit) = recorded_merge(&lib, &m.id, &spec);
        assert_eq!(outcome.moved_segment_ids, vec![0, 1]);
        let merged = lib.load_meeting(&m.id).unwrap();
        assert_eq!(merged.utterance_people.len(), 3);
        assert!(
            merged
                .utterance_people
                .iter()
                .all(|up| up.person_id == bob.id)
        );
        let runs = chronological_line_runs(&merged, false);
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].len(), 3);
        edit.replay(&lib, false).unwrap();
        assert_eq!(
            evidence(&lib.load_meeting(&m.id).unwrap()),
            evidence(&attributed)
        );
        edit.replay(&lib, true).unwrap();
        assert_eq!(
            evidence(&lib.load_meeting(&m.id).unwrap()),
            evidence(&merged)
        );
    }

    #[test]
    fn merge_keeps_an_emptied_speaker_that_something_still_refers_to() {
        let mut m = test_meeting();
        m.not_same = vec![[sid(1), sid(2)]];
        let (_tmp, lib) = merge_library(&m, &[]);
        let spec = plan_line_merge(&m, &[0], MergeKeep::First).unwrap();
        let (outcome, _) = recorded_merge(&lib, &m.id, &spec);
        assert!(!outcome.speaker_removed);
        let merged = lib.load_meeting(&m.id).unwrap();
        let s2 = merged.speaker(sid(2)).expect("`not_same` still names S2");
        assert!(s2.talk_s.abs() < 1e-9);
        assert_eq!(merged.not_same, m.not_same);
    }

    fn confirmed_sample(
        meeting: &Meeting,
        speaker: SpeakerId,
        id: &str,
        start: f64,
        end: f64,
    ) -> Voiceprint {
        Voiceprint {
            id: id.into(),
            model: "nemo-titanet-large".into(),
            dim: 2,
            vector_b64: schema::encode_vector(&[1.0, 0.0]),
            source: VoiceprintSource {
                meeting_id: Some(meeting.id.clone()),
                ranges: vec![[start as f32, end as f32]],
                speaker_id: Some(speaker),
                speaker_namespace: meeting.speaker_namespace.clone(),
                ..VoiceprintSource::new(VoiceprintKind::Confirmation, start, end)
            },
            device: None,
            strength: Strength::Confirmed,
            created_at: schema::now(),
        }
    }

    #[test]
    fn undo_merge_at_capacity_restores_original_without_evicting_unrelated_samples() {
        let person = schema::Person::new(pid("p-a1a1a1"), "Synthetic Ana");
        let mut m = test_meeting();
        m.recording = Some(available_recording());
        m.speakers[0].assignment = Assignment::Confirmed;
        m.speakers[0].person_id = Some(person.id.clone());
        // S1 keeps an earlier turn when its second turn moves to S2.
        m.segments[1].speaker = Some(sid(2));
        m.segments[2].speaker = Some(sid(1));
        m.speakers[0].clean_speech = vec![[1.0, 9.0], [15.0, 18.0]];
        m.speakers[0].centroid.as_mut().unwrap().ranges = vec![[1.0, 9.0], [15.0, 18.0]];
        m.speakers[1].clean_speech = vec![[12.0, 14.0]];
        let (_tmp, lib) = merge_library(&m, &[&person]);
        let mut prints = schema::Voiceprints::empty(person.id.clone());
        for i in 1..crate::identity::MAX_CONFIRMED {
            let mut other = confirmed_sample(&m, sid(1), &format!("other-{i}"), 1.0, 9.0);
            other.source.meeting_id = Some(MeetingId::parse("m-999999").unwrap());
            prints.embeddings.push(other);
        }
        prints
            .embeddings
            .push(confirmed_sample(&m, sid(1), "original", 15.0, 18.0));
        lib.write(|tx| tx.save_voiceprints(&prints)).unwrap();
        let spec = plan_line_merge(&m, &[1], MergeKeep::First).unwrap();
        let (outcome, mut edit) = recorded_merge(&lib, &m.id, &spec);
        assert_eq!(outcome.voiceprints_withdrawn, 1);
        // A delayed confirmation uses the one free slot on S1's retained turn.
        lib.write(|tx| {
            let mut after = tx.library().load_voiceprints(&person.id)?;
            after
                .embeddings
                .push(confirmed_sample(&m, sid(1), "replacement", 1.0, 9.0));
            tx.save_voiceprints(&after)
        })
        .unwrap();
        edit.replay(&lib, false).unwrap();
        let restored = lib.load_voiceprints(&person.id).unwrap();
        assert_eq!(restored.embeddings.len(), crate::identity::MAX_CONFIRMED);
        assert_eq!(restored.embeddings, prints.embeddings);
        edit.replay(&lib, true).unwrap();
        edit.replay(&lib, false).unwrap();
        assert_eq!(
            lib.load_voiceprints(&person.id).unwrap().embeddings,
            prints.embeddings
        );
    }

    #[test]
    fn undo_text_edit_keeps_an_independent_speaker_confirmation() {
        let mut meeting = test_meeting();
        meeting.recording = Some(available_recording());
        let person = schema::Person::new(pid("p-a1a1a1"), "Robin Synthetic");
        let (_tmp, lib) = merge_library(&meeting, &[&person]);
        let model = "nemo-titanet-large";
        let fp = segment_fingerprint(&meeting.segments[0]);
        super::super::with_index(&lib, |tx, idx| {
            super::super::set_utterance_people(
                tx,
                idx,
                &meeting.id,
                std::slice::from_ref(&fp),
                Some(person.id.as_str()),
                model,
            )
        })
        .unwrap();
        let edits = [SegmentTextEdit {
            fingerprint: fp,
            text: "One corrected word.".into(),
        }];
        let (_, edit) = super::super::with_index(&lib, |tx, idx| {
            super::super::record_review_edit(tx, idx, model, |tx, idx| {
                edit_transcript_text(tx, idx, &meeting.id, &edits, None, Some(model))
            })
        })
        .unwrap();

        // A separate confirmation then learns from the speaker's audio.
        let mut prints = schema::Voiceprints::empty(person.id.clone());
        prints.embeddings.push(confirmed_sample(
            &meeting,
            sid(1),
            "vp-independent",
            1.0,
            9.0,
        ));
        lib.write(|tx| {
            let mut edited = tx.load_meeting(&meeting.id)?;
            edited.speakers[0].assignment = Assignment::Confirmed;
            edited.speakers[0].person_id = Some(person.id.clone());
            tx.save_meeting(&edited)?;
            tx.save_voiceprints(&prints)
        })
        .unwrap();

        let queue = Queue::open(lib.root()).unwrap();
        let before = queue.list(queue::CONFIRM_KIND).unwrap().len();
        edit.unwrap().replay(&lib, false).unwrap();
        assert_eq!(
            queue.list(queue::CONFIRM_KIND).unwrap().len(),
            before,
            "undoing spelling must not enqueue new learning that can evict other samples"
        );
        assert_eq!(
            lib.load_voiceprints(&person.id).unwrap().embeddings,
            prints.embeddings
        );
    }

    #[test]
    fn edit_split_merge_chain_undoes_and_redoes_step_by_step() {
        let mut m = test_meeting();
        m.recording = Some(available_recording());
        let (_tmp, lib) = merge_library(&m, &[]);
        let model = "nemo-titanet-large";
        let mut states = vec![evidence(&m)];
        let mut edits = Vec::new();

        // 1. Correct a word.
        let edit_spec = vec![SegmentTextEdit {
            fingerprint: segment_fingerprint(&m.segments[0]),
            text: "Sim, concordo. Beleza, vou enviar amanhã.".into(),
        }];
        let (_, edit) = super::super::with_index(&lib, |tx, idx| {
            super::super::record_review_edit(tx, idx, model, |tx, idx| {
                edit_transcript_text(tx, idx, &m.id, &edit_spec, None, Some(model))
            })
        })
        .unwrap();
        edits.push(edit.expect("edit receipt"));
        let edited = lib.load_meeting(&m.id).unwrap();
        states.push(evidence(&edited));

        // 2. Split after the second word into a new speaker.
        let split_spec = plan_line_split(&edited, &[0], 2, SplitSpeakerTarget::NewSpeaker).unwrap();
        let (split, edit) = super::super::with_index(&lib, |tx, idx| {
            super::super::record_review_edit(tx, idx, model, |tx, idx| {
                split_transcript_line(tx, idx, &m.id, &split_spec, model)
            })
        })
        .unwrap();
        edits.push(edit.expect("split receipt"));
        let split_meeting = lib.load_meeting(&m.id).unwrap();
        states.push(evidence(&split_meeting));
        assert!(split_meeting.speaker(split.new_speaker).is_some());

        // 3. Merge the halves back under the first speaker.
        let merge_spec = plan_line_merge(&split_meeting, &[0], MergeKeep::First).unwrap();
        assert_eq!(merge_spec.second.len(), 1);
        let (merged, edit) = super::super::with_index(&lib, |tx, idx| {
            super::super::record_review_edit(tx, idx, model, |tx, idx| {
                merge_transcript_lines(tx, idx, &m.id, &merge_spec, model, &Default::default())
            })
        })
        .unwrap();
        edits.push(edit.expect("merge receipt"));
        assert!(merged.speaker_removed);
        assert_eq!(merged.previous_speaker, split.new_speaker);
        let merged_meeting = lib.load_meeting(&m.id).unwrap();
        states.push(evidence(&merged_meeting));
        assert!(merged_meeting.speaker(split.new_speaker).is_none());
        // Two segments of the original line stay two segments: nothing was joined.
        assert_eq!(merged_meeting.segments.len(), 4);
        assert_eq!(merged_meeting.segments[0].text, "Sim, concordo.");
        assert_eq!(
            merged_meeting.segments[1].text,
            "Beleza, vou enviar amanhã."
        );
        assert_eq!(merged_meeting.segments[1].speaker, Some(sid(1)));

        // Undo all three, newest first; each step lands on the saved state.
        for step in (0..3).rev() {
            edits[step].replay(&lib, false).unwrap();
            assert_eq!(evidence(&lib.load_meeting(&m.id).unwrap()), states[step]);
            if step == 2 {
                assert!(queued_centroid_speakers(&lib).contains(&split.new_speaker));
            }
        }
        // Redo them in order.
        for step in 0..3 {
            edits[step].replay(&lib, true).unwrap();
            assert_eq!(
                evidence(&lib.load_meeting(&m.id).unwrap()),
                states[step + 1]
            );
        }
        assert!(
            lib.load_meeting(&m.id)
                .unwrap()
                .speaker(split.new_speaker)
                .is_none()
        );
    }

    fn test_enrichment(m: &Meeting, summary: &str) -> schema::Enrichment {
        schema::Enrichment {
            template_id: None,
            template_name: None,
            provider: "test".into(),
            model: None,
            requested_model: None,
            model_reported: false,
            created_at: schema::now(),
            stale: false,
            revision: crate::index::meeting_window_revision(m),
            attribution_revision: String::new(),
            line_people: BTreeMap::new(),
            summary: summary.into(),
            topics: Vec::new(),
            keywords: Vec::new(),
            tags: Vec::new(),
            decisions: Vec::new(),
            actions: Vec::new(),
            instructions: None,
        }
    }

    fn test_template_result(markdown: &str) -> schema::TemplateResult {
        schema::TemplateResult {
            template_id: "meeting-notes".into(),
            template_name: "Meeting notes".into(),
            instructions_sha256: String::new(),
            provider: "test".into(),
            model: None,
            requested_model: None,
            model_reported: false,
            created_at: schema::now(),
            revision: String::new(),
            attribution_revision: String::new(),
            line_people: BTreeMap::new(),
            stale: false,
            markdown: markdown.into(),
        }
    }

    #[test]
    fn merge_keeps_emptied_speaker_referenced_by_generated_placeholders_and_guards_redo() {
        // Every current or previous generated artifact citing `{{S2}}` prevents
        // removing emptied `S2`.
        for variant in 0..4 {
            let mut m = test_meeting();
            match variant {
                0 => m.enrichment = Some(test_enrichment(&m, "{{S2}} summed up.")),
                1 => m.previous_enrichment = Some(test_enrichment(&m, "Prior {{S2}} note.")),
                2 => m
                    .template_results
                    .push(test_template_result("Template by {{S2}}.")),
                _ => {
                    m.previous_template_results.insert(
                        "meeting-notes".into(),
                        test_template_result("Previous template by {{S2}}."),
                    );
                }
            }
            let (_tmp, lib) = merge_library(&m, &[]);
            let spec = plan_line_merge(&m, &[0], MergeKeep::First).unwrap();
            let (outcome, _) = recorded_merge(&lib, &m.id, &spec);
            assert!(!outcome.speaker_removed, "variant {variant}");
            let after = lib.load_meeting(&m.id).unwrap();
            assert!(after.speaker(sid(2)).is_some(), "variant {variant}");

            if variant == 0 {
                // Splitting allocates above both kept S2 and any generated `{{S#}}` ref.
                let split_spec =
                    plan_line_split(&after, &[0], 2, SplitSpeakerTarget::NewSpeaker).unwrap();
                let split_out = super::super::with_index(&lib, |tx, idx| {
                    split_transcript_line(tx, idx, &m.id, &split_spec, "nemo-titanet-large")
                })
                .unwrap();
                assert_eq!(split_out.new_speaker, sid(3));
            }
        }

        // `max_referenced_speaker_number` skips past higher generated `{{S9}}` refs too.
        let mut high_ref = test_meeting();
        high_ref.enrichment = Some(test_enrichment(&high_ref, "Guest {{S9}} spoke."));
        let (_tmp, high_lib) = merge_library(&high_ref, &[]);
        let split_spec =
            plan_line_split(&high_ref, &[0], 2, SplitSpeakerTarget::NewSpeaker).unwrap();
        let split_out = super::super::with_index(&high_lib, |tx, idx| {
            split_transcript_line(tx, idx, &high_ref.id, &split_spec, "nemo-titanet-large")
        })
        .unwrap();
        assert_eq!(split_out.new_speaker, sid(10));

        // Redo refuses to remove a restored speaker once generated content cites `{{S2}}`.
        let m = test_meeting();
        let (_tmp, lib) = merge_library(&m, &[]);
        let spec = plan_line_merge(&m, &[0], MergeKeep::First).unwrap();
        let (outcome, mut edit) = recorded_merge(&lib, &m.id, &spec);
        assert!(outcome.speaker_removed);
        edit.replay(&lib, false).unwrap();
        lib.write(|tx| {
            let mut restored = tx.library().load_meeting(&m.id)?;
            restored.enrichment = Some(test_enrichment(&restored, "{{S2}} added later."));
            tx.save_meeting(&restored)
        })
        .unwrap();
        let err = edit.replay(&lib, true).unwrap_err();
        assert_eq!(err.code(), "identity_edit_changed");
        assert!(lib.load_meeting(&m.id).unwrap().speaker(sid(2)).is_some());
    }

    #[test]
    fn merge_clears_grouped_shown_speaker_contaminated_centroid_and_withdraws_deleted_non_overlapping_prints()
     {
        // Part A: grouped shown speaker `S1` keeps seg 0 while grouped member `S3`
        // loses seg 2 to `S2`. `S1`'s centroid included seg 2, so `S1` must lose its
        // Auto(Voice) name and centroid and queue re-embedding.
        let ana = schema::Person::new(pid("p-a1a1a1"), "Ana Example");
        let mut m = test_meeting();
        m.recording = Some(available_recording());
        m.speakers[0].assignment = Assignment::Auto;
        m.speakers[0].person_id = Some(ana.id.clone());
        m.speakers[0].auto_source = Some(AutoNameSource::Voice);
        m.speakers[0].score = Some(0.92);
        m.speakers[0].clean_speech = vec![[1.0, 9.0], [12.0, 14.0]];
        m.speakers[0].centroid = Some(Centroid {
            model: "nemo-titanet-large".into(),
            dim: 2,
            vector_b64: schema::encode_vector(&[0.6, 0.8]),
            n_turns: 2,
            ranges: vec![[1.0, 9.0], [12.0, 14.0]],
        });
        let mut s3 = Speaker::new(sid(3), "t0");
        s3.talk_s = 2.0;
        s3.clean_speech = vec![[12.0, 14.0]];
        m.speakers.push(s3);
        m.speaker_groups.push(schema::SpeakerGroup::new(
            sid(1),
            [sid(3)],
            schema::GroupOrigin::Auto { score: 0.9 },
        ));
        m.segments = vec![
            Segment::new(0, "t0", Some(sid(1)), 1.0, 9.0, "First speaker stays."),
            Segment::new(1, "t0", Some(sid(2)), 10.0, 11.5, "Second speaker keeps."),
            Segment::new(2, "t0", Some(sid(3)), 12.0, 14.0, "Grouped member moves."),
        ];
        let (_tmp, lib) = merge_library(&m, &[&ana]);
        let spec = plan_line_merge(&m, &[1], MergeKeep::First).unwrap();
        let (outcome, _) = recorded_merge(&lib, &m.id, &spec);
        assert_eq!(outcome.speaker, sid(2));
        assert_eq!(outcome.previous_speaker, sid(1));
        let after = lib.load_meeting(&m.id).unwrap();
        let s1 = after.speaker(sid(1)).unwrap();
        assert!(s1.centroid.is_none());
        assert_eq!(s1.assignment, Assignment::None);
        assert!(s1.person_id.is_none());
        assert!(queued_centroid_speakers(&lib).contains(&sid(1)));

        // Part B: deleting an emptied `Auto` speaker also removes a non-overlapping
        // weak voiceprint belonging to that speaker.
        let bruno = schema::Person::new(pid("p-b2b2b2"), "Bruno Example");
        let mut m2 = test_meeting();
        m2.recording = Some(available_recording());
        m2.speakers[1].assignment = Assignment::Auto;
        m2.speakers[1].person_id = Some(bruno.id.clone());
        m2.speakers[1].auto_source = Some(AutoNameSource::Voice);
        m2.speakers[1].score = Some(0.89);
        let mut prints = schema::Voiceprints::empty(bruno.id.clone());
        let mut src = VoiceprintSource {
            meeting_id: Some(m2.id.clone()),
            sha256: Some("aa".repeat(32)),
            ranges: vec![[1.0, 3.0]],
            ..VoiceprintSource::new(VoiceprintKind::Auto, 1.0, 3.0)
        };
        src.set_speaker(&m2, sid(2));
        prints.embeddings.push(Voiceprint {
            id: "vp-weak-disjoint".into(),
            model: "nemo-titanet-large".into(),
            dim: 2,
            vector_b64: schema::encode_vector(&[0.0, 1.0]),
            source: src,
            device: None,
            strength: Strength::Weak,
            created_at: schema::now(),
        });
        let (_tmp2, lib2) = merge_library(&m2, &[&bruno]);
        lib2.write(|tx| tx.save_voiceprints(&prints)).unwrap();
        let spec2 = plan_line_merge(&m2, &[0], MergeKeep::First).unwrap();
        let (outcome2, _) = recorded_merge(&lib2, &m2.id, &spec2);
        assert!(outcome2.speaker_removed);
        assert_eq!(outcome2.voiceprints_withdrawn, 1);
        assert!(
            lib2.load_voiceprints(&bruno.id)
                .unwrap()
                .embeddings
                .is_empty()
        );
    }

    #[test]
    fn undo_correction_only_merge_refuses_a_line_edited_since_the_merge() {
        let ana = schema::Person::new(pid("p-a1a1a1"), "Synthetic Ana");
        let m = test_meeting();
        let fp = segment_fingerprint(&m.segments[1]);
        let (_tmp, lib) = merge_library(&m, &[&ana]);
        let corrected = super::super::with_index(&lib, |tx, idx| {
            super::super::set_utterance_people(
                tx,
                idx,
                &m.id,
                std::slice::from_ref(&fp),
                Some(ana.id.as_str()),
                "nemo-titanet-large",
            )
        })
        .unwrap();
        let spec = plan_line_merge(&corrected, &[0], MergeKeep::First).unwrap();
        let (_, mut edit) = recorded_merge(&lib, &m.id, &spec);
        assert!(lib.load_meeting(&m.id).unwrap().utterance_people.is_empty());
        super::super::with_index(&lib, |tx, idx| {
            edit_transcript_text(
                tx,
                idx,
                &m.id,
                &[SegmentTextEdit {
                    fingerprint: fp,
                    text: "Revised sentence.".into(),
                }],
                None,
                None,
            )
        })
        .unwrap();
        let revised = lib.load_meeting(&m.id).unwrap();
        assert_eq!(
            edit.replay(&lib, false).unwrap_err().code(),
            "identity_edit_changed"
        );
        assert_eq!(lib.load_meeting(&m.id).unwrap(), revised);
    }

    #[test]
    fn merge_same_speaker_different_correction_reports_moved_segments_and_equal_start_ties() {
        let ana = schema::Person::new(pid("p-a1a1a1"), "Ana Example");
        let mut m = test_meeting();
        m.segments.truncate(2);
        m.speakers.truncate(1);
        let fp0 = segment_fingerprint(&m.segments[0]);
        let (_tmp, lib) = merge_library(&m, &[&ana]);
        super::super::with_index(&lib, |tx, idx| {
            super::super::set_utterance_people(
                tx,
                idx,
                &m.id,
                &[fp0],
                Some(ana.id.as_str()),
                "nemo-titanet-large",
            )
        })
        .unwrap();
        let corrected = lib.load_meeting(&m.id).unwrap();
        let spec = plan_line_merge(&corrected, &[0], MergeKeep::First).unwrap();
        let (outcome, _) = recorded_merge(&lib, &m.id, &spec);
        assert_eq!(outcome.moved_segment_ids, vec![1]);
        assert!(!outcome.speaker_removed);
        let after = lib.load_meeting(&m.id).unwrap();
        assert_eq!(after.utterance_people.len(), 2);
        assert_eq!(chronological_line_runs(&after, false).len(), 1);

        // Equal `start` tie-breaker uses chronological_line_runs order regardless of argument order.
        let mut tied = test_meeting();
        tied.segments.truncate(2);
        tied.segments[0].start = 5.0;
        tied.segments[0].end = 6.0;
        tied.segments[1].speaker = Some(sid(2));
        tied.segments[1].start = 5.0;
        tied.segments[1].end = 7.0;
        let t_fp0 = segment_fingerprint(&tied.segments[0]);
        let t_fp1 = segment_fingerprint(&tied.segments[1]);
        let mut revs = BTreeMap::new();
        revs.insert(
            sid(1),
            super::super::speaker_revision(&tied, tied.speaker(sid(1)).unwrap()),
        );
        revs.insert(
            sid(2),
            super::super::speaker_revision(&tied, tied.speaker(sid(2)).unwrap()),
        );
        let spec_first = MergeLinesSpec::joining_in(
            &tied,
            vec![t_fp0.clone()],
            vec![t_fp1.clone()],
            None,
            None,
            revs.clone(),
            Some(SpeakerFence::of(&tied)),
        );
        assert_eq!(spec_first.keep, MergeKeep::First);
        assert_eq!(spec_first.first, vec![t_fp0.clone()]);
        assert_eq!(spec_first.second, vec![t_fp1.clone()]);

        let spec_second = MergeLinesSpec::joining_in(
            &tied,
            vec![t_fp1.clone()],
            vec![t_fp0.clone()],
            None,
            None,
            revs,
            Some(SpeakerFence::of(&tied)),
        );
        assert_eq!(spec_second.keep, MergeKeep::Second);
        assert_eq!(spec_second.first, vec![t_fp0]);
        assert_eq!(spec_second.second, vec![t_fp1]);

        // Partial `speaker_revisions` (covering only 1 of 2 speakers) must fail closed.
        let mut partial_revs = spec_first;
        partial_revs.speaker_revisions.remove(&sid(1));
        assert_eq!(partial_revs.speaker_revisions.len(), 1);
        let (_tmp2, lib2) = merge_library(&tied, &[]);
        let err = super::super::with_index(&lib2, |tx, idx| {
            merge_transcript_lines(
                tx,
                idx,
                &tied.id,
                &partial_revs,
                "nemo-titanet-large",
                &Default::default(),
            )
        })
        .unwrap_err();
        assert!(err.to_string().contains("changed"), "{err}");
    }

    #[test]
    fn merge_counts_withdrawn_line_samples_and_undo_refreshes_live_review_notes() {
        let bob = schema::Person::new(pid("p-b2b2b2"), "Bruno Example");
        let mut m = test_meeting();
        m.recording = Some(available_recording());
        let fp2 = segment_fingerprint(&m.segments[2]);
        let mut prints = schema::Voiceprints::empty(bob.id.clone());
        prints.embeddings.push(Voiceprint {
            id: "vp-line-bob".into(),
            model: "nemo-titanet-large".into(),
            dim: 2,
            vector_b64: schema::encode_vector(&[0.0, 1.0]),
            source: VoiceprintSource {
                meeting_id: Some(m.id.clone()),
                sha256: Some("aa".repeat(32)),
                ranges: vec![[fp2.start as f32, fp2.end as f32]],
                line: Some(fp2.clone()),
                ..VoiceprintSource::new(VoiceprintKind::Confirmation, fp2.start, fp2.end)
            },
            device: None,
            strength: Strength::Confirmed,
            created_at: schema::now(),
        });
        m.live_attributions.push(live_identity::LiveAttribution {
            turn_id: "t0-240000".into(),
            decision: 7,
            action: live_identity::LiveAction::Name,
            person_id: Some(bob.id.clone()),
            range: live_identity::LiveRange {
                track: "t0".into(),
                from_sample: (fp2.start * 16_000.0) as u64,
                to_sample: (fp2.end * 16_000.0) as u64,
                from: None,
                to: None,
            },
            from_s: Some(fp2.start),
            to_s: Some(fp2.end),
            supported: vec![[fp2.start, fp2.end]],
            outcome: live_identity::LiveOutcome::Partial,
            at: schema::now(),
            user_override: false,
            forget_fence: None,
        });
        m.utterance_people.push(UtterancePerson {
            track: fp2.track.clone(),
            start: fp2.start,
            end: fp2.end,
            text_sha256: fp2.text_sha256.clone(),
            person_id: bob.id.clone(),
            at: schema::now(),
            live_decision: None,
        });
        let names = std::collections::BTreeMap::from([(bob.id.clone(), bob.name.clone())]);
        live_identity::refresh_review_notes(&mut m, &names);
        assert!(
            m.review_notes
                .iter()
                .any(|n| n.source == schema::ReviewSource::LivePreview)
        );
        let (_tmp, lib) = merge_library(&m, &[&bob]);
        lib.write(|tx| tx.save_voiceprints(&prints)).unwrap();

        let corrected = lib.load_meeting(&m.id).unwrap();
        let spec = plan_line_merge(&corrected, &[0], MergeKeep::First).unwrap();
        let (outcome, mut edit) = recorded_merge(&lib, &m.id, &spec);
        assert_eq!(outcome.voiceprints_withdrawn, 1);
        assert!(lib.load_voiceprints(&bob.id).unwrap().embeddings.is_empty());
        let merged = lib.load_meeting(&m.id).unwrap();
        assert!(merged.live_attributions[0].user_override);
        assert!(
            merged
                .review_notes
                .iter()
                .all(|n| n.source != schema::ReviewSource::LivePreview)
        );

        edit.replay(&lib, false).unwrap();
        let undone = lib.load_meeting(&m.id).unwrap();
        assert!(!undone.live_attributions[0].user_override);
        assert!(
            undone
                .review_notes
                .iter()
                .any(|n| n.source == schema::ReviewSource::LivePreview),
            "Undo must restore LivePreview review notes"
        );
        assert_eq!(lib.load_voiceprints(&bob.id).unwrap().embeddings.len(), 1);
    }

    #[test]
    fn undo_removes_post_merge_confirmation_samples_on_legacy_empty_clean_speech() {
        let ana = schema::Person::new(pid("p-a1a1a1"), "Ana Example");
        let mut m = test_meeting();
        m.recording = Some(available_recording());
        m.speakers[0].assignment = Assignment::Confirmed;
        m.speakers[0].person_id = Some(ana.id.clone());
        m.speakers[0].centroid = None;
        m.speakers[0].clean_speech = Vec::new();
        m.speakers[1].clean_speech = Vec::new();
        let mut prints = schema::Voiceprints::empty(ana.id.clone());
        prints.embeddings.push(Voiceprint {
            id: "vp-other-meeting".into(),
            model: "nemo-titanet-large".into(),
            dim: 2,
            vector_b64: schema::encode_vector(&[1.0, 0.0]),
            source: VoiceprintSource {
                meeting_id: Some(MeetingId::parse("m-999999").unwrap()),
                sha256: Some("bb".repeat(32)),
                ranges: vec![[1.0, 4.0]],
                speaker_id: Some(sid(1)),
                ..VoiceprintSource::new(VoiceprintKind::Confirmation, 1.0, 4.0)
            },
            device: None,
            strength: Strength::Confirmed,
            created_at: schema::now(),
        });
        let (_tmp, lib) = merge_library(&m, &[&ana]);
        lib.write(|tx| tx.save_voiceprints(&prints)).unwrap();

        let spec = plan_line_merge(&m, &[0], MergeKeep::First).unwrap();
        let (_, mut edit) = recorded_merge(&lib, &m.id, &spec);

        // Simulate post-merge worker saving Confirmation + LiveConfirmation samples on S1.
        lib.write(|tx| {
            let after_merge = tx.library().load_meeting(&m.id)?;
            let mut vps = tx.library().load_voiceprints(&ana.id)?;
            for (vp_id, kind) in [
                ("vp-post-conf", VoiceprintKind::Confirmation),
                ("vp-post-live", VoiceprintKind::LiveConfirmation),
            ] {
                let mut src = VoiceprintSource {
                    meeting_id: Some(m.id.clone()),
                    sha256: Some("aa".repeat(32)),
                    ranges: vec![[15.0, 18.0]],
                    ..VoiceprintSource::new(kind, 15.0, 18.0)
                };
                src.set_speaker(&after_merge, sid(1));
                vps.embeddings.push(Voiceprint {
                    id: vp_id.into(),
                    model: "nemo-titanet-large".into(),
                    dim: 2,
                    vector_b64: schema::encode_vector(&[0.6, 0.8]),
                    source: src,
                    device: None,
                    strength: Strength::Confirmed,
                    created_at: schema::now(),
                });
            }
            tx.save_voiceprints(&vps)
        })
        .unwrap();

        edit.replay(&lib, false).unwrap();
        let remaining = lib.load_voiceprints(&ana.id).unwrap().embeddings;
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].id, "vp-other-meeting");
    }

    #[test]
    fn merge_mixed_grouped_run_clears_shown_centroid_and_subtracts_clean_speech() {
        let ana = schema::Person::new(pid("p-a1a1a1"), "Ana Example");
        let mut m = test_meeting();
        m.recording = Some(available_recording());
        m.speakers[0].assignment = Assignment::Auto;
        m.speakers[0].person_id = Some(ana.id.clone());
        m.speakers[0].auto_source = Some(AutoNameSource::Voice);
        m.speakers[0].score = Some(0.92);
        // S1 owns mixed spans [5..7] (raw S1) + [8..11] (grouped S3) + [15..18] (kept S1);
        // S1's centroid ONLY overlaps S3's moved span [8..11], never S1's raw [5..7].
        m.speakers[0].clean_speech = vec![[5.0, 7.0], [8.0, 11.0], [15.0, 18.0]];
        m.speakers[0].centroid = Some(Centroid {
            model: "nemo-titanet-large".into(),
            dim: 2,
            vector_b64: schema::encode_vector(&[0.6, 0.8]),
            n_turns: 2,
            ranges: vec![[8.0, 11.0], [15.0, 18.0]],
        });
        let mut s3 = Speaker::new(sid(3), "t0");
        s3.talk_s = 3.0;
        s3.clean_speech = vec![[8.0, 11.0]];
        m.speakers.push(s3);
        m.speaker_groups.push(schema::SpeakerGroup::new(
            sid(1),
            [sid(3)],
            schema::GroupOrigin::Auto { score: 0.9 },
        ));
        let seg0 = Segment::new(0, "t0", Some(sid(2)), 1.0, 4.0, "Kept S2 opening.");
        let seg1 = Segment::new(1, "t0", Some(sid(1)), 5.0, 7.0, "Raw S1 part of moved run.");
        let seg2 = Segment::new(
            2,
            "t0",
            Some(sid(3)),
            8.0,
            11.0,
            "Grouped S3 part of moved run.",
        );
        let seg3 = Segment::new(3, "t0", Some(sid(1)), 15.0, 18.0, "Remaining S1 tail.");
        m.utterance_people.push(UtterancePerson {
            track: "t0".into(),
            start: seg3.start,
            end: seg3.end,
            text_sha256: segment_fingerprint(&seg3).text_sha256,
            person_id: ana.id.clone(),
            at: schema::now(),
            live_decision: None,
        });
        m.segments = vec![seg0, seg1, seg2, seg3];
        let (_tmp, lib) = merge_library(&m, &[&ana]);
        let spec = plan_line_merge(&m, &[0], MergeKeep::First).unwrap();
        assert_eq!(spec.second.len(), 2, "moved run holds both S1 and S3");
        recorded_merge(&lib, &m.id, &spec);

        let after = lib.load_meeting(&m.id).unwrap();
        let s1 = after.speaker(sid(1)).unwrap();
        assert!(s1.centroid.is_none());
        assert_eq!(s1.assignment, Assignment::None);
        assert!(s1.person_id.is_none());
        assert_eq!(s1.clean_speech, vec![[15.0, 18.0]]);
        assert!(queued_centroid_speakers(&lib).contains(&sid(1)));
    }

    #[test]
    fn split_mixed_and_member_only_grouped_runs_clear_shown_centroid_and_clean_speech() {
        let build_fixture = |member_clean_speech: Vec<[f64; 2]>| {
            let ana = schema::Person::new(pid("p-a1a1a1"), "Ana Example");
            let mut m = test_meeting();
            m.recording = Some(available_recording());
            m.speakers[0].assignment = Assignment::Auto;
            m.speakers[0].person_id = Some(ana.id.clone());
            m.speakers[0].auto_source = Some(AutoNameSource::Voice);
            m.speakers[0].score = Some(0.92);
            m.speakers[0].talk_s = 5.0;
            // S1 holds merged clean speech [5..7] (raw S1), [8..11] (grouped S3), [15..18] (kept S1).
            // Its centroid was built from [8..11] and [15..18], NOT [5..7].
            m.speakers[0].clean_speech = vec![[5.0, 7.0], [8.0, 11.0], [15.0, 18.0]];
            m.speakers[0].centroid = Some(Centroid {
                model: "nemo-titanet-large".into(),
                dim: 2,
                vector_b64: schema::encode_vector(&[0.6, 0.8]),
                n_turns: 2,
                ranges: vec![[8.0, 11.0], [15.0, 18.0]],
            });
            m.speakers[1].clean_speech = vec![[1.0, 4.0]];
            m.speakers[1].talk_s = 3.0;
            let mut s3 = Speaker::new(sid(3), "t0");
            s3.talk_s = 3.0;
            s3.clean_speech = member_clean_speech;
            m.speakers.push(s3);
            m.speaker_groups.push(schema::SpeakerGroup::new(
                sid(1),
                [sid(3)],
                schema::GroupOrigin::Auto { score: 0.9 },
            ));
            let seg0 = Segment::new(0, "t0", Some(sid(2)), 1.0, 4.0, "S2 opening.");
            let mut seg1 = Segment::new(1, "t0", Some(sid(1)), 5.0, 7.0, "Keep move");
            // Intra-segment gap [6.0..6.2] must be subtracted from S1 and excluded from S2.
            seg1.words = vec![
                schema::Word {
                    start: 5.0,
                    end: 6.0,
                    text: "Keep".into(),
                },
                schema::Word {
                    start: 6.2,
                    end: 7.0,
                    text: "move".into(),
                },
            ];
            let seg2 = Segment::new(2, "t0", Some(sid(3)), 8.0, 11.0, "Grouped S3 turn.");
            let seg3 = Segment::new(3, "t0", Some(sid(1)), 15.0, 18.0, "Remaining S1 turn.");
            m.segments = vec![seg0, seg1, seg2, seg3];
            (ana, m)
        };

        // 1) Mixed kept+member split (split S1 at word 1 + trailing S3 -> S2).
        let (ana, m) = build_fixture(vec![[8.0, 11.0]]);
        let (_tmp, lib) = merge_library(&m, &[&ana]);
        let spec = SplitSegmentSpec {
            split_segment: Some(SegmentSplitPoint {
                fingerprint: segment_fingerprint(&m.segments[1]),
                word_index: 1,
                split_at_s: None,
            }),
            trailing_fingerprints: vec![segment_fingerprint(&m.segments[2])],
            target: SplitSpeakerTarget::Speaker { speaker_id: sid(2) },
            fence: None,
        };
        super::super::with_index(&lib, |tx, idx| {
            split_transcript_line(tx, idx, &m.id, &spec, "nemo-titanet-large")
        })
        .unwrap();
        let after = lib.load_meeting(&m.id).unwrap();
        let s1 = after.speaker(sid(1)).unwrap();
        assert!(s1.centroid.is_none());
        assert_eq!(s1.assignment, Assignment::None);
        assert!(s1.person_id.is_none());
        assert_eq!(s1.clean_speech, vec![[5.0, 6.0], [15.0, 18.0]]);
        assert!((s1.talk_s - 4.0).abs() < 1e-6, "S1 raw talk_s charged once");
        let s3 = after.speaker(sid(3)).unwrap();
        assert!(s3.clean_speech.is_empty());
        assert!(s3.talk_s.abs() < 1e-6);
        let s2 = after.speaker(sid(2)).unwrap();
        assert_eq!(s2.clean_speech, vec![[1.0, 4.0], [6.2, 7.0], [8.0, 11.0]]);
        assert!(queued_centroid_speakers(&lib).contains(&sid(1)));

        // 2) Member-only split (move only S3 [8..11] when S1 holds merged clean_speech).
        let (ana2, m2) = build_fixture(Vec::new());
        let (_tmp2, lib2) = merge_library(&m2, &[&ana2]);
        let spec2 = SplitSegmentSpec {
            split_segment: None,
            trailing_fingerprints: vec![segment_fingerprint(&m2.segments[2])],
            target: SplitSpeakerTarget::Speaker { speaker_id: sid(2) },
            fence: None,
        };
        super::super::with_index(&lib2, |tx, idx| {
            split_transcript_line(tx, idx, &m2.id, &spec2, "nemo-titanet-large")
        })
        .unwrap();
        let after2 = lib2.load_meeting(&m2.id).unwrap();
        let s1_2 = after2.speaker(sid(1)).unwrap();
        assert!(s1_2.centroid.is_none());
        assert_eq!(s1_2.assignment, Assignment::None);
        assert!(s1_2.person_id.is_none());
        assert_eq!(s1_2.clean_speech, vec![[5.0, 7.0], [15.0, 18.0]]);
        assert!((s1_2.talk_s - 5.0).abs() < 1e-6, "S1 raw talk_s untouched");
        let s2_2 = after2.speaker(sid(2)).unwrap();
        assert_eq!(s2_2.clean_speech, vec![[1.0, 4.0], [8.0, 11.0]]);
        assert!(queued_centroid_speakers(&lib2).contains(&sid(1)));
    }

    #[test]
    fn split_and_single_meeting_replay_recovery_and_late_warnings_cross_platform() {
        let ana = schema::Person::new(pid("p-a1a1a1"), "Ana Example");
        let mut m = test_meeting();
        m.recording = Some(available_recording());
        m.speakers[0].assignment = Assignment::Confirmed;
        m.speakers[0].person_id = Some(ana.id.clone());
        m.speakers[0].clean_speech = vec![[1.0, 5.0]];
        m.speakers[0].centroid = Some(Centroid {
            model: "nemo-titanet-large".into(),
            dim: 2,
            vector_b64: schema::encode_vector(&[0.6, 0.8]),
            n_turns: 1,
            ranges: vec![[1.0, 5.0]],
        });
        let mut seg0 = Segment::new(0, "t0", Some(sid(1)), 1.0, 5.0, "Hello world");
        seg0.words = vec![
            schema::Word {
                start: 1.0,
                end: 2.5,
                text: "Hello".into(),
            },
            schema::Word {
                start: 2.6,
                end: 5.0,
                text: "world".into(),
            },
        ];
        m.segments = vec![seg0];
        let (_tmp, lib) = merge_library(&m, &[&ana]);
        let mut vp = super::super::new_voiceprint(
            &ana.id,
            "nemo-titanet-large",
            &m,
            &[0.6, 0.8],
            1.0,
            5.0,
            VoiceprintKind::Confirmation,
            Strength::Confirmed,
        );
        vp.source.set_speaker(&m, sid(1));
        let other_vp = Voiceprint {
            id: "vp-ana-keep-other".into(),
            model: "nemo-titanet-large".into(),
            dim: 2,
            vector_b64: schema::encode_vector(&[0.0, 1.0]),
            source: schema::VoiceprintSource::new(VoiceprintKind::Enrollment, 0.0, 2.0),
            device: None,
            strength: Strength::Confirmed,
            created_at: schema::now(),
        };
        lib.write(|tx| {
            tx.upsert_voiceprints(&ana.id, vec![vp.clone(), other_vp.clone()])?;
            let kept = std::collections::BTreeMap::from([
                identity_checks::saved_voice_entry(&vp, "rev-1"),
                identity_checks::saved_voice_entry(&other_vp, "rev-2"),
            ]);
            identity_checks::write_kept(tx, &ana.id, &kept)
        })
        .unwrap();

        let kept_path = lib
            .person_dir(&ana.id)
            .join(super::super::IDENTITY_CHECKS_FILE);
        let prints_before = lib.load_voiceprints(&ana.id).unwrap();
        let kept_before = std::fs::read(&kept_path).unwrap();
        let meeting_before = lib.load_meeting(&m.id).unwrap();

        let spec = SplitSegmentSpec {
            split_segment: Some(SegmentSplitPoint {
                fingerprint: segment_fingerprint(&m.segments[0]),
                word_index: 1,
                split_at_s: None,
            }),
            trailing_fingerprints: Vec::new(),
            target: SplitSpeakerTarget::NewSpeaker,
            fence: None,
        };

        // 1) Deterministic pre-rename failure during `split_transcript_line`
        // AFTER BOTH `save_voiceprints` and `clear_sample_kept_checks` mutated
        // profile files: merge recovery rolls back both `voiceprints.json` and
        // the Keep decision.
        crate::fsutil::fail_next_dir_sync_for(Some(super::super::IDENTITY_CHECKS_FILE));
        let err = super::super::with_index(&lib, |tx, idx| {
            split_transcript_line(tx, idx, &m.id, &spec, "nemo-titanet-large")
        })
        .unwrap_err();
        assert_eq!(err.code(), "io");
        assert_eq!(lib.load_voiceprints(&ana.id).unwrap(), prints_before);
        assert_eq!(std::fs::read(&kept_path).unwrap(), kept_before);
        assert_eq!(lib.load_meeting(&m.id).unwrap(), meeting_before);

        // 2) Real `split_transcript_line` interrupted AFTER BOTH `voiceprints.json`
        // AND `identity-checks.json` were mutated, with a failing rollback
        // (leaving the real op's `.pending-line-merge.json` on disk as after a
        // crash): reopening recovers both voiceprints and the Keep decision.
        crate::fsutil::fail_next_dir_sync_for(Some(super::super::IDENTITY_CHECKS_FILE));
        crate::Library::fail_next_merge_recovery();
        let err2 = super::super::with_index(&lib, |tx, idx| {
            split_transcript_line(tx, idx, &m.id, &spec, "nemo-titanet-large")
        })
        .unwrap_err();
        assert_eq!(err2.code(), "io");
        assert!(crate::Library::transcript_merge_pending(lib.root()).unwrap());
        assert_eq!(
            lib.load_voiceprints(&ana.id).unwrap().embeddings,
            vec![other_vp.clone()]
        );
        let kept_mid = std::fs::read_to_string(&kept_path).unwrap();
        assert!(
            !kept_mid.contains(&vp.id),
            "Keep decision for split sample was removed before pre-rename interruption"
        );
        lib.write(|_| Ok(())).unwrap();
        assert!(!crate::Library::transcript_merge_pending(lib.root()).unwrap());
        assert_eq!(lib.load_voiceprints(&ana.id).unwrap(), prints_before);
        assert_eq!(std::fs::read(&kept_path).unwrap(), kept_before);

        // 3) Late failure AFTER meeting.json rename retains published split & Undo.
        crate::library::FAIL_AFTER_MEETING_JSON.set(true);
        let (outcome, edit) = super::super::with_index(&lib, |tx, idx| {
            super::super::record_review_edit(tx, idx, "nemo-titanet-large", |tx, idx| {
                split_transcript_line(tx, idx, &m.id, &spec, "nemo-titanet-large")
            })
        })
        .unwrap();
        assert_eq!(outcome.followup_warnings, ["meeting_save_incomplete"]);
        assert_eq!(
            lib.load_voiceprints(&ana.id).unwrap().embeddings,
            vec![other_vp.clone()]
        );
        assert!(
            !std::fs::read_to_string(&kept_path)
                .unwrap()
                .contains(&vp.id)
        );
        let mut edit = edit.expect("undo receipt retained on late failure");

        // 4) Single-meeting non-line-merge replay (Undo of split): pre-rename
        // failure rolls back restored voiceprints + Keep decision, and late
        // failure retains the published Undo and returns a warning.
        crate::fsutil::fail_next_dir_sync_for(Some(super::super::IDENTITY_CHECKS_FILE));
        let replay_err = edit.replay_checked(&lib, false, || Ok(())).unwrap_err();
        assert_eq!(replay_err.code(), "io");
        assert_eq!(
            lib.load_voiceprints(&ana.id).unwrap().embeddings,
            vec![other_vp]
        );
        assert!(
            !std::fs::read_to_string(&kept_path)
                .unwrap()
                .contains(&vp.id)
        );

        crate::library::FAIL_AFTER_MEETING_JSON.set(true);
        let warning = edit
            .replay_checked(&lib, false, || Ok(()))
            .unwrap()
            .expect("late failure warning");
        assert_eq!(warning.0, "meeting_save_incomplete");
        assert_eq!(lib.load_voiceprints(&ana.id).unwrap(), prints_before);
        assert_eq!(std::fs::read(&kept_path).unwrap(), kept_before);
    }

    #[test]
    fn post_publish_late_failures_preserve_undo_for_line_edit_ungroup_and_live_undo() {
        let ana = schema::Person::new(pid("p-a1a1a1"), "Ana Example");
        let mut m = test_meeting();
        m.speakers[0].assignment = Assignment::Confirmed;
        m.speakers[0].person_id = Some(ana.id.clone());
        m.speakers[0].talk_s = 20.0;
        m.speaker_groups.push(schema::SpeakerGroup::new(
            sid(1),
            [sid(2)],
            schema::GroupOrigin::User,
        ));
        let promo = crate::live_identity::LivePromotion {
            person_id: ana.id.clone(),
            decision_ids: vec![1, 2],
            line_count: 2,
            required_lines: 2,
            at: schema::now(),
        };
        m.speakers[0].live_promotion = Some(promo.clone());
        let seg0 = Segment::new(0, "t0", Some(sid(1)), 1.0, 5.0, "Hello world");
        m.segments = vec![seg0];
        let (_tmp, lib) = merge_library(&m, &[&ana]);
        let fp = segment_fingerprint(&m.segments[0]);

        // 1) `set_utterance_people` (creating a brand-new person) under
        // FAIL_AFTER_MEETING_JSON keeps its Undo receipt and Undo reverts it.
        crate::library::FAIL_AFTER_MEETING_JSON.set(true);
        let (_, line_edit) = super::super::with_index(&lib, |tx, idx| {
            super::super::record_review_edit(tx, idx, "nemo-titanet-large", |tx, idx| {
                super::super::set_utterance_people(
                    tx,
                    idx,
                    &m.id,
                    std::slice::from_ref(&fp),
                    Some("Synthetic Newcomer"),
                    "nemo-titanet-large",
                )
            })
        })
        .unwrap();
        let mut line_edit = line_edit.expect("line attribution retains Undo on late failure");
        assert_eq!(lib.load_meeting(&m.id).unwrap().utterance_people.len(), 1);
        line_edit.replay(&lib, false).unwrap();
        assert!(lib.load_meeting(&m.id).unwrap().utterance_people.is_empty());

        // 2) `ungroup_speakers` under FAIL_AFTER_MEETING_JSON returns
        // followup_warnings, retains Undo, and Undo restores the group.
        let fence = SpeakerFence::of(&lib.load_meeting(&m.id).unwrap());
        let group_id = lib.load_meeting(&m.id).unwrap().speaker_groups[0]
            .id
            .clone();
        crate::library::FAIL_AFTER_MEETING_JSON.set(true);
        let (ungroup_out, ungroup_edit) = super::super::with_index(&lib, |tx, idx| {
            super::super::record_review_edit(tx, idx, "nemo-titanet-large", |tx, idx| {
                super::super::ungroup_speakers(tx, idx, &m.id, &group_id, &fence)
            })
        })
        .unwrap();
        assert_eq!(ungroup_out.followup_warnings, ["meeting_save_incomplete"]);
        let mut ungroup_edit = ungroup_edit.expect("ungroup retains Undo on late failure");
        assert!(lib.load_meeting(&m.id).unwrap().speaker_groups.is_empty());
        ungroup_edit.replay(&lib, false).unwrap();
        assert_eq!(lib.load_meeting(&m.id).unwrap().speaker_groups.len(), 1);

        // 3) `undo_live_promotion` under FAIL_AFTER_MEETING_JSON retains Undo
        // and Undo restores the live promotion.
        let naming = crate::live_identity::LiveSpeakerNaming {
            speaker_id: sid(1),
            promotion: promo,
        };
        crate::library::FAIL_AFTER_MEETING_JSON.set(true);
        let (_, promo_edit) = super::super::with_index(&lib, |tx, idx| {
            super::super::record_review_edit(tx, idx, "nemo-titanet-large", |tx, idx| {
                super::super::undo_live_promotion(tx, idx, &m.id, &naming)
            })
        })
        .unwrap();
        let mut promo_edit = promo_edit.expect("undo_live_promotion retains Undo on late failure");
        assert!(
            lib.load_meeting(&m.id)
                .unwrap()
                .speaker(sid(1))
                .unwrap()
                .live_promotion
                .is_none()
        );
        promo_edit.replay(&lib, false).unwrap();
        assert!(
            lib.load_meeting(&m.id)
                .unwrap()
                .speaker(sid(1))
                .unwrap()
                .live_promotion
                .is_some()
        );
    }

    #[cfg(unix)]
    #[test]
    fn single_meeting_replay_preserves_retry_state_after_post_publish_profile_delete_failure() {
        use std::os::unix::fs::PermissionsExt;

        // 1) Post-publish `rerender_meetings` failure on Undo: edit m1 + rename
        // `ana` (who is also referenced by m2) inside one review edit so
        // `single_meeting_recovery_target()` is Some(m1) and `refresh` is [m2].
        let ana = schema::Person::new(pid("p-a1a1a1"), "Ana Example");
        let mut m1 = test_meeting();
        let seg0 = Segment::new(0, "t0", Some(sid(1)), 1.0, 5.0, "Hello world");
        m1.segments = vec![seg0];
        let mut m2 = test_meeting();
        m2.id = MeetingId::parse("m-222222").unwrap();
        m2.speakers[0].assignment = Assignment::Confirmed;
        m2.speakers[0].person_id = Some(ana.id.clone());
        let (_tmp, lib) = merge_library(&m1, &[&ana]);
        lib.write(|tx| {
            tx.create_meeting_dir(&m2)?;
            tx.save_meeting(&m2)?;
            Index::rebuild(tx)?;
            Ok(())
        })
        .unwrap();
        let fp = segment_fingerprint(&m1.segments[0]);

        let (_, rename_edit) = super::super::with_index(&lib, |tx, idx| {
            super::super::record_review_edit(tx, idx, "nemo-titanet-large", |tx, idx| {
                let mut renamed = tx.library().load_person(&ana.id)?;
                renamed.name = "Ana Renamed".into();
                tx.save_person(&renamed)?;
                idx.upsert_person(tx, &renamed)?;
                super::super::set_utterance_people(
                    tx,
                    idx,
                    &m1.id,
                    std::slice::from_ref(&fp),
                    Some(ana.id.as_str()),
                    "nemo-titanet-large",
                )
            })
        })
        .unwrap();
        let mut rename_edit = rename_edit.expect("undo receipt created");
        let m2_dir = lib.meeting_dir(&m2.id).unwrap();

        // Fail `rerender_meetings(&[m2])` AFTER `m1` and `ana` are published.
        std::fs::set_permissions(&m2_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let err = rename_edit.replay(&lib, false);
        std::fs::set_permissions(&m2_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(err.is_err(), "post-publish rerender failure must error");
        assert!(
            lib.load_meeting(&m1.id)
                .unwrap()
                .utterance_people
                .is_empty(),
            "m1 was already published before rerender_meetings failed"
        );
        assert_eq!(lib.load_person(&ana.id).unwrap().name, "Ana Example");

        // Retrying Undo succeeds (proving `retrying = true` survived) and Redo works.
        rename_edit.replay(&lib, false).unwrap();
        assert!(
            std::fs::read_to_string(m2_dir.join(crate::paths::MEETING_MD))
                .unwrap()
                .contains("Ana Example")
        );
        rename_edit.replay(&lib, true).unwrap();
        assert_eq!(lib.load_person(&ana.id).unwrap().name, "Ana Renamed");
        assert_eq!(lib.load_meeting(&m1.id).unwrap().utterance_people.len(), 1);

        // 2) Post-publish `delete_person_dir_listed` failure on single-meeting
        // replay: clear `m1` and delete existing person `bia` in one review edit.
        let bia = schema::Person::new(pid("p-b2b2b2"), "Bia Example");
        lib.write(|tx| tx.save_person(&bia)).unwrap();
        super::super::with_index(&lib, |tx, idx| {
            super::super::set_utterance_people(
                tx,
                idx,
                &m1.id,
                std::slice::from_ref(&fp),
                Some(bia.id.as_str()),
                "nemo-titanet-large",
            )
        })
        .unwrap();
        let (_, delete_edit) = super::super::with_index(&lib, |tx, idx| {
            super::super::record_review_edit(tx, idx, "nemo-titanet-large", |tx, idx| {
                super::super::set_utterance_people(
                    tx,
                    idx,
                    &m1.id,
                    std::slice::from_ref(&fp),
                    None,
                    "nemo-titanet-large",
                )?;
                tx.delete_person_dir_listed(&bia.id, &[])?;
                idx.remove_person(tx, &bia.id)?;
                Ok(())
            })
        })
        .unwrap();
        let mut delete_edit = delete_edit.expect("delete receipt created");
        // Undo restores `bia` and the line attribution cleanly.
        delete_edit.replay(&lib, false).unwrap();
        let bia_dir = lib.person_dir(&bia.id);
        assert!(bia_dir.exists());

        // Deny unlink inside `bia_dir` so `delete_person_dir_listed` fails AFTER
        // `m1/meeting.json` is already published on Redo.
        std::fs::set_permissions(&bia_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let err = delete_edit.replay(&lib, true);
        std::fs::set_permissions(&bia_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(
            err.is_err(),
            "post-publish profile deletion failure must error"
        );
        assert!(
            lib.load_meeting(&m1.id)
                .unwrap()
                .utterance_people
                .is_empty(),
            "m1 was already published before delete_person_dir_listed failed"
        );
        assert!(bia_dir.exists(), "bia profile still awaits retry");

        // Retrying Redo succeeds (proving `retrying = true` survived) and Undo restores both.
        delete_edit.replay(&lib, true).unwrap();
        assert!(!bia_dir.exists(), "retry finished deleting bia profile");
        assert!(lib.load_person(&bia.id).is_err());

        delete_edit.replay(&lib, false).unwrap();
        assert_eq!(lib.load_meeting(&m1.id).unwrap().utterance_people.len(), 1);
        assert!(lib.load_person(&bia.id).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn pre_rename_meeting_dir_errors_roll_back_line_edit_and_undo_promotion() {
        use std::os::unix::fs::PermissionsExt;

        let ana = schema::Person::new(pid("p-a1a1a1"), "Ana Example");
        let mut m = test_meeting();
        let seg0 = Segment::new(0, "t0", Some(sid(1)), 1.0, 5.0, "Hello world");
        m.segments = vec![seg0];
        let (_tmp, lib) = merge_library(&m, &[&ana]);
        let meeting_dir = lib.meeting_dir(&m.id).unwrap();
        let fp = segment_fingerprint(&m.segments[0]);

        // Clearing a named line rolls back withdrawn line samples on pre-rename failure.
        let mut m_line = lib.load_meeting(&m.id).unwrap();
        m_line.utterance_people.push(UtterancePerson {
            track: fp.track.clone(),
            start: fp.start,
            end: fp.end,
            text_sha256: fp.text_sha256.clone(),
            person_id: ana.id.clone(),
            at: schema::now(),
            live_decision: None,
        });
        let mut line_vp = super::super::new_voiceprint(
            &ana.id,
            "nemo-titanet-large",
            &m_line,
            &[0.6, 0.8],
            1.0,
            5.0,
            VoiceprintKind::Confirmation,
            Strength::Confirmed,
        );
        line_vp.source.line = Some(fp.clone());
        line_vp.id = "vp-line-keep".into();
        lib.write(|tx| {
            tx.save_meeting(&m_line)?;
            tx.upsert_voiceprints(&ana.id, vec![line_vp])
        })
        .unwrap();
        let prints_with_line = lib.load_voiceprints(&ana.id).unwrap();
        std::fs::set_permissions(&meeting_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let clear_err = super::super::with_index(&lib, |tx, idx| {
            super::super::set_utterance_people(tx, idx, &m.id, &[fp], None, "nemo-titanet-large")
        });
        std::fs::set_permissions(&meeting_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(clear_err.unwrap_err().code(), "io");
        assert_eq!(lib.load_voiceprints(&ana.id).unwrap(), prints_with_line);

        // `undo_live_promotion` rolls back withdrawn LiveConfirmation samples on pre-rename failure.
        let promo = crate::live_identity::LivePromotion {
            person_id: ana.id.clone(),
            decision_ids: vec![1, 2],
            line_count: 2,
            required_lines: 2,
            at: schema::now(),
        };
        let mut m_live = lib.load_meeting(&m.id).unwrap();
        m_live.speaker_mut(sid(1)).unwrap().live_promotion = Some(promo.clone());
        let mut live_vp = super::super::new_voiceprint(
            &ana.id,
            "nemo-titanet-large",
            &m_live,
            &[0.6, 0.8],
            1.0,
            5.0,
            VoiceprintKind::LiveConfirmation,
            Strength::Confirmed,
        );
        live_vp.source.set_speaker(&m_live, sid(1));
        live_vp.id = "vp-live-promo".into();
        lib.write(|tx| {
            tx.save_meeting(&m_live)?;
            tx.upsert_voiceprints(&ana.id, vec![live_vp])
        })
        .unwrap();
        let prints_with_live = lib.load_voiceprints(&ana.id).unwrap();
        let naming = crate::live_identity::LiveSpeakerNaming {
            speaker_id: sid(1),
            promotion: promo,
        };
        std::fs::set_permissions(&meeting_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let undo_promo_err = super::super::with_index(&lib, |tx, idx| {
            super::super::undo_live_promotion(tx, idx, &m.id, &naming)
        });
        std::fs::set_permissions(&meeting_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(undo_promo_err.unwrap_err().code(), "io");
        assert_eq!(lib.load_voiceprints(&ana.id).unwrap(), prints_with_live);
    }

    #[test]
    fn merge_breaking_live_promotion_counts_withdrawn_samples_and_requests_learning() {
        let ana = schema::Person::new(pid("p-a1a1a1"), "Ana Example");
        let mut m = test_meeting();
        m.recording = None; // Keep reembed_queued=false so notification relies on withdrawals/learning.
        m.speakers[0].assignment = Assignment::Confirmed;
        m.speakers[0].person_id = Some(ana.id.clone());
        m.speakers[0].live_promotion = Some(crate::live_identity::LivePromotion {
            person_id: ana.id.clone(),
            decision_ids: vec![1, 2],
            line_count: 2,
            required_lines: 2,
            at: schema::now(),
        });
        let seg0 = Segment::new(0, "t0", Some(sid(1)), 1.0, 4.0, "First live turn.");
        let seg1 = Segment::new(1, "t0", Some(sid(1)), 5.0, 8.0, "Second live turn.");
        let seg2 = Segment::new(2, "t0", Some(sid(2)), 9.0, 12.0, "Next speaker.");
        for (decision, seg) in [(1u64, &seg0), (2u64, &seg1)] {
            m.live_attributions
                .push(crate::live_identity::LiveAttribution {
                    turn_id: format!("live-{decision}"),
                    decision,
                    action: crate::live_identity::LiveAction::Name,
                    person_id: Some(ana.id.clone()),
                    range: crate::live_identity::LiveRange {
                        track: "t0".into(),
                        from_sample: (seg.start * 16_000.0) as u64,
                        to_sample: (seg.end * 16_000.0) as u64,
                        from: None,
                        to: None,
                    },
                    from_s: Some(seg.start),
                    to_s: Some(seg.end),
                    supported: vec![[seg.start, seg.end]],
                    outcome: crate::live_identity::LiveOutcome::Applied,
                    at: schema::now(),
                    user_override: false,
                    forget_fence: None,
                });
            m.utterance_people.push(UtterancePerson {
                track: "t0".into(),
                start: seg.start,
                end: seg.end,
                text_sha256: segment_fingerprint(seg).text_sha256,
                person_id: ana.id.clone(),
                at: schema::now(),
                live_decision: Some(decision),
            });
        }
        // An interjection keeps the two live-named turns in separate displayed lines.
        let mut interjection = seg2.clone();
        interjection.id = 3;
        interjection.start = 4.1;
        interjection.end = 4.9;
        m.segments = vec![seg0, interjection, seg1, seg2];
        let mut prints = schema::Voiceprints::empty(ana.id.clone());
        for (id, start, end) in [
            ("vp-live-1", 1.0_f64, 4.0_f64),
            ("vp-live-2", 5.0_f64, 8.0_f64),
        ] {
            let mut src = VoiceprintSource {
                meeting_id: Some(m.id.clone()),
                sha256: Some("aa".repeat(32)),
                ranges: vec![[start as f32, end as f32]],
                ..VoiceprintSource::new(VoiceprintKind::LiveConfirmation, start, end)
            };
            src.set_speaker(&m, sid(1));
            prints.embeddings.push(Voiceprint {
                id: id.into(),
                model: "nemo-titanet-large".into(),
                dim: 2,
                vector_b64: schema::encode_vector(&[1.0, 0.0]),
                source: src,
                device: None,
                strength: Strength::Confirmed,
                created_at: schema::now(),
            });
        }
        let (_tmp, lib) = merge_library(&m, &[&ana]);
        lib.write(|tx| tx.save_voiceprints(&prints)).unwrap();

        let spec = plan_line_merge(&m, &[1], MergeKeep::Second).unwrap();
        let (outcome, mut edit) = recorded_merge(&lib, &m.id, &spec);
        assert!(!outcome.reembed_queued);
        assert_eq!(outcome.voiceprints_withdrawn, 2);
        assert!(outcome.learning_requested);
        assert!(lib.load_voiceprints(&ana.id).unwrap().embeddings.is_empty());

        // Background identification can suggest the person from the one
        // surviving named turn without changing any recording-time decision.
        let suggested = lib
            .write(|tx| {
                let mut current = tx.load_meeting(&m.id)?;
                super::super::reconcile_live_speakers(
                    tx.library(),
                    &mut current,
                    &Default::default(),
                )?;
                assert_eq!(
                    current.speaker(sid(1)).unwrap().live_suggestion_lines,
                    Some(1)
                );
                let mut rejected = current.clone();
                rejected
                    .speaker_mut(sid(1))
                    .unwrap()
                    .rejected_person_ids
                    .push(ana.id.clone());
                tx.save_meeting(&rejected)?;
                Ok(current)
            })
            .unwrap();
        assert_eq!(
            edit.clone().replay(&lib, false).unwrap_err().code(),
            "identity_edit_changed"
        );
        lib.write(|tx| tx.save_meeting(&suggested)).unwrap();

        // A delayed confirmation can learn from the first turn after Undo.
        // Redo breaks the promotion even though only the second turn moves.
        edit.replay(&lib, false).unwrap();
        let mut restored = lib.load_voiceprints(&ana.id).unwrap();
        let mut learned = prints.embeddings[0].clone();
        learned.id = "vp-live-after-undo".into();
        restored.embeddings.push(learned);
        lib.write(|tx| tx.save_voiceprints(&restored)).unwrap();
        edit.replay(&lib, true).unwrap();
        assert!(lib.load_voiceprints(&ana.id).unwrap().embeddings.is_empty());
    }

    #[test]
    fn redo_withdraws_only_new_samples_from_the_turn_that_moves_again() {
        let person = schema::Person::new(pid("p-a1a1a1"), "Robin Synthetic");
        let mut meeting = test_meeting();
        meeting.speakers[1].assignment = Assignment::Confirmed;
        meeting.speakers[1].person_id = Some(person.id.clone());
        meeting.speakers[1].clean_speech.clear();
        let mut separate = meeting.segments[2].clone();
        separate.id = 3;
        separate.start = 19.0;
        separate.end = 20.0;
        // A separate line correction keeps the last turn out of the selected run.
        meeting.utterance_people.push(UtterancePerson {
            track: separate.track.clone(),
            start: separate.start,
            end: separate.end,
            text_sha256: segment_fingerprint(&separate).text_sha256,
            person_id: person.id.clone(),
            at: schema::now(),
            live_decision: None,
        });
        meeting.segments.push(separate);
        let (_tmp, lib) = merge_library(&meeting, &[&person]);
        let spec = plan_line_merge(&meeting, &[1], MergeKeep::First).unwrap();
        let (_, mut edit) = recorded_merge(&lib, &meeting.id, &spec);
        edit.replay(&lib, false).unwrap();
        let mut prints = schema::Voiceprints::empty(person.id.clone());
        for (id, start, end) in [("moved", 15.0, 18.0), ("other", 19.0, 20.0)] {
            prints
                .embeddings
                .push(confirmed_sample(&meeting, sid(2), id, start, end));
        }
        lib.write(|tx| tx.save_voiceprints(&prints)).unwrap();
        edit.replay(&lib, true).unwrap();
        assert_eq!(
            lib.load_voiceprints(&person.id).unwrap().embeddings,
            [prints.embeddings[1].clone()]
        );
    }

    #[test]
    #[cfg(unix)]
    fn independent_merge_and_replay_keep_durable_confirmation() {
        use std::{fs, os::unix::fs::PermissionsExt as _};
        let mut meeting = test_meeting();
        meeting.recording = Some(available_recording());
        meeting.speakers[0].centroid = None;
        for (i, start) in [(3, 21.0), (4, 25.0)] {
            let speaker = sid(i);
            meeting.speakers.push(Speaker::new(speaker, "t0"));
            let mut segment = meeting.segments[2].clone();
            segment.id = i;
            segment.speaker = Some(speaker);
            segment.start = start;
            segment.end = start + 3.0;
            meeting.segments.push(segment);
        }
        let (_tmp, lib) = merge_library(&meeting, &[]);
        let queue = Queue::open(lib.root()).unwrap();
        queue.check_meeting_idle(&meeting).unwrap();
        let before = fs::metadata(queue.dir()).unwrap().permissions();
        fs::set_permissions(queue.dir(), fs::Permissions::from_mode(0o500)).unwrap();
        let first = plan_line_merge(&meeting, &[0], MergeKeep::First).unwrap();
        recorded_merge(&lib, &meeting.id, &first);
        let mut after_first = lib.load_meeting(&meeting.id).unwrap();
        let first_key = after_first.pending_confirmations[0].key.clone();
        // Regrouping other speakers leaves the first request's audio untouched.
        after_first.not_same.push([sid(3), sid(4)]);
        lib.write(|tx| tx.save_meeting(&after_first)).unwrap();
        let second = plan_line_merge(&after_first, &[3], MergeKeep::First).unwrap();
        let (_, mut edit) = recorded_merge(&lib, &meeting.id, &second);
        fs::set_permissions(queue.dir(), before).unwrap();
        let after_second = lib.load_meeting(&meeting.id).unwrap();
        assert!(
            after_second
                .pending_confirmations
                .iter()
                .any(|request| request.key == first_key)
        );
        edit.replay(&lib, false).unwrap();
        lib.write(|tx| {
            let mut meeting = tx.load_meeting(&meeting.id)?;
            queue::dispatch_confirmations(tx, &mut meeting)
        })
        .unwrap();
        let jobs = queue.list(queue::CONFIRM_KIND).unwrap();
        assert!(jobs.iter().any(|job| job.key == first_key));
        assert!(
            !jobs
                .iter()
                .any(|job| job.input["speakers"] == serde_json::json!([sid(3)]))
        );
    }

    #[test]
    #[cfg(unix)]
    fn saved_split_retries_confirmation_and_keeps_undo_after_queue_failure() {
        use std::{fs, os::unix::fs::PermissionsExt as _};
        let mut meeting = test_meeting();
        meeting.recording = Some(available_recording());
        meeting.speakers[0].centroid = None;
        let (_tmp, lib) = merge_library(&meeting, &[]);
        let queue = Queue::open(lib.root()).unwrap();
        queue.check_meeting_idle(&meeting).unwrap();
        let spec = plan_line_split(
            &meeting,
            &[0],
            2,
            SplitSpeakerTarget::Speaker { speaker_id: sid(2) },
        )
        .unwrap();
        let before = fs::metadata(queue.dir()).unwrap().permissions();
        fs::set_permissions(queue.dir(), fs::Permissions::from_mode(0o500)).unwrap();
        let result = super::super::with_index(&lib, |tx, idx| {
            super::super::record_review_edit(tx, idx, "test", |tx, idx| {
                split_transcript_line(tx, idx, &meeting.id, &spec, "test")
            })
        });
        fs::set_permissions(queue.dir(), before).unwrap();
        let (outcome, edit) = result.unwrap();
        assert_eq!(outcome.followup_warnings, ["voice_refresh_pending"]);
        assert!(!outcome.reembed_queued);
        lib.write(|tx| {
            let mut split = tx.load_meeting(&meeting.id)?;
            assert_eq!(split.pending_confirmations.len(), 1);
            queue::dispatch_confirmations(tx, &mut split)?;
            assert!(split.pending_confirmations.is_empty());
            Ok(())
        })
        .unwrap();
        edit.unwrap().replay(&lib, false).unwrap();
        assert_eq!(
            lib.load_meeting(&meeting.id).unwrap().segments,
            meeting.segments
        );
    }

    /// Forgetting one of two voices in a refresh the queue never got leaves
    /// the other's, and nothing of the forgotten person in the meeting.
    #[test]
    #[cfg(unix)]
    fn forgetting_a_person_takes_their_voice_out_of_a_saved_refresh() {
        use std::{fs, os::unix::fs::PermissionsExt as _};
        let people = ["Ana Example", "Bo Example"]
            .map(|name| schema::Person::new(crate::PersonId::random(), name));
        let mut meeting = test_meeting();
        meeting.recording = Some(available_recording());
        for (speaker, person) in meeting.speakers.iter_mut().zip(&people) {
            speaker.centroid = None;
            speaker.assignment = schema::Assignment::Confirmed;
            speaker.person_id = Some(person.id.clone());
        }
        let (_tmp, lib) = merge_library(&meeting, &people.each_ref());
        let queue = Queue::open(lib.root()).unwrap();
        queue.check_meeting_idle(&meeting).unwrap();
        let target = SplitSpeakerTarget::Speaker { speaker_id: sid(2) };
        let spec = plan_line_split(&meeting, &[0], 2, target).unwrap();
        let before = fs::metadata(queue.dir()).unwrap().permissions();
        fs::set_permissions(queue.dir(), fs::Permissions::from_mode(0o500)).unwrap();
        let split = super::super::with_index(&lib, |tx, idx| {
            split_transcript_line(tx, idx, &meeting.id, &spec, "test")
        });
        fs::set_permissions(queue.dir(), before).unwrap();
        split.unwrap();
        let record = lib
            .meeting_dir(&meeting.id)
            .unwrap()
            .join(crate::paths::MEETING_JSON);
        let refreshed = || {
            let saved = lib.load_meeting(&meeting.id).unwrap();
            let mut requests = saved.pending_confirmations.into_iter();
            requests
                .next()
                .map(|request| request.input["speakers"].clone())
        };
        assert_eq!(refreshed(), Some(serde_json::json!(["S1", "S2"])));
        for (person, left) in [
            (&people[1], Some(serde_json::json!(["S1"]))),
            (&people[0], None),
        ] {
            super::super::with_index(&lib, |tx, idx| {
                super::super::forget_person(tx, idx, person.id.as_str())
            })
            .unwrap();
            assert_eq!(refreshed(), left);
            let saved = fs::read_to_string(&record).unwrap();
            assert!(!saved.contains(person.id.as_str()));
        }
    }

    #[test]
    #[cfg(unix)]
    fn saved_merge_retries_confirmation_after_queue_creation_failure() {
        use std::{fs, os::unix::fs::PermissionsExt as _};
        let mut meeting = test_meeting();
        meeting.recording = Some(available_recording());
        meeting.speakers[0].centroid = None;
        let (_tmp, lib) = merge_library(&meeting, &[]);
        let queue = Queue::open(lib.root()).unwrap();
        queue.check_meeting_idle(&meeting).unwrap();
        let before = fs::metadata(queue.dir()).unwrap().permissions();
        fs::set_permissions(queue.dir(), fs::Permissions::from_mode(0o500)).unwrap();
        let spec = plan_line_merge(&meeting, &[1], MergeKeep::First).unwrap();
        let (outcome, mut edit) = recorded_merge(&lib, &meeting.id, &spec);
        fs::set_permissions(queue.dir(), before).unwrap();
        assert_eq!(outcome.followup_warnings, ["voice_refresh_pending"]);
        assert!(!outcome.reembed_queued);
        lib.write(|tx| {
            let mut merged = tx.load_meeting(&meeting.id)?;
            assert_eq!(merged.segments[2].speaker, Some(sid(1)));
            assert_eq!(merged.pending_confirmations.len(), 1);
            struct Idle;
            impl crate::process::ProcessProbe for Idle {
                fn is_alive(&self, _: u32) -> bool {
                    false
                }
                fn current_pid(&self) -> u32 {
                    1
                }
            }
            assert!(super::super::recording_in_use(
                &lib,
                &Idle,
                &merged,
                schema::now()
            )?);
            queue::dispatch_confirmations(tx, &mut merged)?;
            assert!(merged.pending_confirmations.is_empty());
            assert!(super::super::recording_in_use(
                &lib,
                &Idle,
                &merged,
                schema::now()
            )?);
            Ok(())
        })
        .unwrap();
        assert_eq!(queue.list(queue::CONFIRM_KIND).unwrap().len(), 1);
        edit.replay(&lib, false).unwrap();
        assert_eq!(
            lib.load_meeting(&meeting.id).unwrap().segments[2].speaker,
            Some(sid(2))
        );
    }

    #[test]
    fn undo_does_not_restore_independently_removed_merge_samples() {
        let ana = schema::Person::new(pid("p-a1a1a1"), "Ana Example");
        let mut m = test_meeting();
        m.recording = Some(available_recording());
        m.speakers[0].assignment = Assignment::Confirmed;
        m.speakers[0].person_id = Some(ana.id.clone());
        m.speakers[0].centroid = None;
        m.speakers[0].clean_speech = Vec::new();
        m.speakers[1].clean_speech = Vec::new();
        let mut prints = schema::Voiceprints::empty(ana.id.clone());
        let mut pre_src = VoiceprintSource {
            meeting_id: Some(m.id.clone()),
            sha256: Some("aa".repeat(32)),
            ranges: vec![[1.0, 4.0]],
            ..VoiceprintSource::new(VoiceprintKind::Confirmation, 1.0, 4.0)
        };
        pre_src.set_speaker(&m, sid(1));
        prints.embeddings.push(Voiceprint {
            id: "vp-pre-conf".into(),
            model: "nemo-titanet-large".into(),
            dim: 2,
            vector_b64: schema::encode_vector(&[1.0, 0.0]),
            source: pre_src,
            device: None,
            strength: Strength::Confirmed,
            created_at: schema::now(),
        });
        prints.embeddings.push(Voiceprint {
            id: "vp-other-meeting".into(),
            model: "nemo-titanet-large".into(),
            dim: 2,
            vector_b64: schema::encode_vector(&[0.0, 1.0]),
            source: VoiceprintSource {
                meeting_id: Some(MeetingId::parse("m-222222").unwrap()),
                sha256: Some("bb".repeat(32)),
                ranges: vec![[1.0, 4.0]],
                speaker_id: Some(sid(1)),
                ..VoiceprintSource::new(VoiceprintKind::Confirmation, 1.0, 4.0)
            },
            device: None,
            strength: Strength::Confirmed,
            created_at: schema::now(),
        });
        let (_tmp, lib) = merge_library(&m, &[&ana]);
        lib.write(|tx| tx.save_voiceprints(&prints)).unwrap();

        let spec = plan_line_merge(&m, &[0], MergeKeep::First).unwrap();
        let (_, mut edit) = recorded_merge(&lib, &m.id, &spec);

        // Independently remove the original sample, then learn from the moved turn.
        lib.write(|tx| {
            let after_merge = tx.library().load_meeting(&m.id)?;
            let mut vps = tx.library().load_voiceprints(&ana.id)?;
            vps.embeddings.retain(|vp| vp.id != "vp-pre-conf");
            let mut post_src = VoiceprintSource {
                meeting_id: Some(m.id.clone()),
                sha256: Some("aa".repeat(32)),
                ranges: vec![[15.0, 18.0]],
                ..VoiceprintSource::new(VoiceprintKind::Confirmation, 15.0, 18.0)
            };
            post_src.set_speaker(&after_merge, sid(1));
            vps.embeddings.push(Voiceprint {
                id: "vp-post-conf".into(),
                model: "nemo-titanet-large".into(),
                dim: 2,
                vector_b64: schema::encode_vector(&[0.6, 0.8]),
                source: post_src,
                device: None,
                strength: Strength::Confirmed,
                created_at: schema::now(),
            });
            tx.save_voiceprints(&vps)
        })
        .unwrap();

        edit.replay(&lib, false).unwrap();
        let remaining_ids: BTreeSet<String> = lib
            .load_voiceprints(&ana.id)
            .unwrap()
            .embeddings
            .into_iter()
            .map(|vp| vp.id)
            .collect();
        assert_eq!(
            remaining_ids,
            BTreeSet::from(["vp-other-meeting".to_owned()])
        );
    }
}
