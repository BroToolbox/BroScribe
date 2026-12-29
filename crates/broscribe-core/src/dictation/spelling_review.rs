//! Meeting spellings are proposals. Recompute the numbered list under the
//! library write lock before applying just the occurrences the user chose.
use super::{DictationStore, spelling::Matcher};
use crate::publication::transcript_revision;
use crate::schema::{Meeting, ProcessingStatus};
use crate::{Error, Result, confirmation, ops, transcript};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};

#[derive(Serialize)]
pub struct SpellingReview {
    pub revision: String,
    pub occurrences: Vec<Occurrence>,
}

#[derive(Serialize)]
pub struct Occurrence {
    pub number: usize,
    pub at_s: f64,
    pub segment_id: u32,
    pub offset_bytes: usize,
    pub prefix: String,
    pub heard: String,
    pub written: String,
    pub suffix: String,
    #[serde(skip)]
    segment: usize,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpellingSelection {
    pub revision: String,
    pub selected: BTreeSet<usize>,
}

impl DictationStore {
    pub fn review_spellings(&self, meeting: &Meeting) -> Result<SpellingReview> {
        if meeting.processing.status != ProcessingStatus::Done {
            return Err(Error::InvalidInput("Choose a processed meeting.".into()));
        }
        let pairs = self.spellings()?;
        let matcher = Matcher::new(&pairs);
        let mut occurrences = Vec::new();
        let mut ids = HashMap::new();
        let mut positions = HashMap::new();
        let mut starts = HashMap::new();
        for s in &meeting.segments {
            *ids.entry(s.id).or_insert(0usize) += 1;
            *starts.entry(s.start.to_bits()).or_insert(0usize) += 1;
            *positions
                .entry(ops::text_position(s, &s.text))
                .or_insert(0usize) += 1;
        }
        // Review in displayed order. The editor must be able to identify
        // the segment uniquely and leave all other whitespace unchanged.
        for segment in transcript::order(meeting) {
            let saved = &meeting.segments[segment];
            let text = &saved.text;
            if ids[&saved.id] != 1
                || positions[&ops::text_position(saved, text)] != 1
                || !ops::validate_transcript_text(text).is_ok_and(|normalized| normalized == *text)
            {
                continue;
            }
            for (start, end, written) in matcher.matches(text) {
                if text.len() - (end - start) + written.len() > ops::MAX_SEGMENT_TEXT_BYTES {
                    continue;
                }
                // A single replacement must not create an indistinguishable
                // segment. The writer also checks the combined selection.
                if starts[&saved.start.to_bits()] > 1 {
                    let mut edited = text.clone();
                    edited.replace_range(start..end, written);
                    if positions.contains_key(&ops::text_position(saved, &edited)) {
                        continue;
                    }
                }
                if occurrences.len() == 10_000 {
                    return Err(Error::Service {
                        code: "spelling_matches_limit",
                        message: "Too many matches. Narrow the local spelling list.".into(),
                    });
                }
                let left = text.ceil_char_boundary(start.saturating_sub(64));
                let right = text.floor_char_boundary((end + 64).min(text.len()));
                occurrences.push(Occurrence {
                    number: occurrences.len() + 1,
                    segment,
                    at_s: saved.start,
                    segment_id: saved.id,
                    offset_bytes: start,
                    prefix: text[left..start].into(),
                    heard: text[start..end].into(),
                    written: written.into(),
                    suffix: text[end..right].into(),
                });
            }
        }
        let revision =
            confirmation::digest(&(&meeting.id, transcript_revision(meeting)?, &occurrences))?;
        Ok(SpellingReview {
            revision,
            occurrences,
        })
    }

    pub fn spelling_edits(
        &self,
        meeting: &Meeting,
        selection: &SpellingSelection,
    ) -> Result<Vec<ops::SegmentTextEdit>> {
        let review = self.review_spellings(meeting)?;
        if selection.revision != review.revision {
            return Err(confirmation::changed());
        }
        let chosen = &selection.selected;
        if chosen.is_empty()
            || chosen.contains(&0)
            || chosen.last().is_some_and(|&n| n > review.occurrences.len())
        {
            return Err(Error::InvalidInput(
                "Choose one or more occurrences from the preview.".into(),
            ));
        }
        let hits: Vec<_> = chosen.iter().map(|&n| &review.occurrences[n - 1]).collect();
        let mut edits = Vec::new();
        for group in hits.chunk_by(|a, b| a.segment == b.segment) {
            let seg = &meeting.segments[group[0].segment];
            let mut text = String::new();
            let mut copied = 0;
            for hit in group {
                text.push_str(&seg.text[copied..hit.offset_bytes]);
                text.push_str(&hit.written);
                copied = hit.offset_bytes + hit.heard.len();
            }
            text.push_str(&seg.text[copied..]);
            ops::validate_transcript_text(&text)?;
            edits.push(ops::SegmentTextEdit {
                fingerprint: ops::segment_fingerprint(seg),
                text,
            });
        }
        Ok(edits)
    }
}
