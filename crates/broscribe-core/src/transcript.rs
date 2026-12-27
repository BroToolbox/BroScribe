//! The one transcript projection every front end reads (CL06): the CLI
//! `transcript` (text and JSON), MCP `get_transcript`, the app's transcript
//! view, `meeting.md` and exports.
//!
//! One rule decides, for all of them:
//! - **Order:** non-empty segments by start time, then segment ID.
//! - **Who:** [`ops::effective_attribution`]: a line correction names its
//!   person over the segment's speaker; a merged member shows as its
//!   group's kept speaker ([`ops::effective_speaker`]), with the diarized
//!   one kept as `original_speaker`.
//! - **Label:** a corrected line shows its person's name, or `Unknown`
//!   (the overlap label for overlapping speech) if unavailable. Other lines use the
//!   speaker's label ([`render::speaker_label`]: the person, else
//!   `Unknown (mic)` or `Voice N`, `Unknown` without a speaker).
//! - **Provenance:** whether a line correction or the speaker attributes
//!   the line, the shown speaker's assignment (confirmed, auto, …) and the
//!   live decision a line correction came from.
//! - **Lines:** consecutive segments with one shown speaker and one line
//!   correction merge into one line ([`merge_lines`]); a correction starts
//!   and ends its own line. Other audio keeps each timed segment separate
//!   and omits the speaker label.
//! - **Filters:** [`resolve_who`] reads a speaker ID, a person or a shown
//!   label the same way for every front end; times keep overlapping lines.
//!
//! Values are raw: names and text exactly as stored. Rendering applies a
//! [`NameStyle`] to names ([`format_line`]); transcript text is never
//! rewritten.

use crate::ops::{self, SegmentFingerprint};
use crate::render::{self, NameStyle, PeopleLookup, format_hms};
use crate::schema::{Assignment, Meeting, Segment};
use crate::{Error, Library, PersonId, Result, SpeakerId};

pub const OVERLAP_LABEL: &str = "Overlapping speech";

/// What attributes a transcript segment to its person.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttributionSource {
    /// The shown speaker (its person, if named).
    Speaker,
    /// A line correction ("Only this line").
    Line,
}

impl AttributionSource {
    /// `"speaker"` or `"line"`, as the CLI and MCP report it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Speaker => "speaker",
            Self::Line => "line",
        }
    }
}

/// One transcript segment as every front end shows it.
#[derive(Clone, Debug, PartialEq)]
pub struct TranscriptSegment<'m> {
    pub import_kind: crate::schema::ImportKind,
    pub segment_id: u32,
    pub track: &'m str,
    pub start: f64,
    pub end: f64,
    /// The speaker shown (a merged member's kept speaker).
    pub speaker: Option<SpeakerId>,
    /// The diarized speaker, only when it differs from `speaker`.
    pub original_speaker: Option<SpeakerId>,
    /// The shown speaker's label, whoever the line is attributed to.
    pub speaker_label: String,
    /// The shown speaker's assignment.
    pub assignment: Option<Assignment>,
    /// The effective person: the line correction's, else the shown
    /// speaker's named (`confirmed` or `auto`) person. None for overlapping
    /// speech that nobody corrected.
    pub person_id: Option<PersonId>,
    /// `person_id`'s display name, when it has one.
    pub person_name: Option<String>,
    pub attribution: AttributionSource,
    /// The live decision a line correction came from (`None`: the user set
    /// it on the meeting, or no correction applies).
    pub live_decision: Option<u64>,
    pub overlapping_speech: bool,
    /// The name shown for the line.
    pub label: String,
    /// The text, trimmed.
    pub text: &'m str,
    /// Whether the user edited this segment's text.
    pub edited: bool,
    /// The original ASR text before manual editing, when edited.
    pub original_text: Option<&'m str>,
}

impl TranscriptSegment<'_> {
    /// The diarized speaker.
    pub fn diarized_speaker(&self) -> Option<SpeakerId> {
        self.original_speaker.or(self.speaker)
    }

    pub fn json_speaker_label(&self, meeting: &Meeting, people: &PeopleLookup) -> String {
        if self.overlapping_speech {
            OVERLAP_LABEL.to_owned()
        } else {
            render::speaker_label_as(meeting, self.speaker, people, NameStyle::Json)
        }
    }

    fn matches_label(&self, label: &str) -> bool {
        let unnamed = self
            .speaker
            .filter(|_| self.person_name.is_none() && !self.overlapping_speech);
        fold(&self.label) == label
            || (unnamed.is_some()
                && fold(&render::display_speaker_label(
                    &self.label,
                    unnamed,
                    NameStyle::Plain,
                )) == label)
    }

    /// The person of the line correction, when one applies.
    pub fn line_person(&self) -> Option<&PersonId> {
        match self.attribution {
            AttributionSource::Line => self.person_id.as_ref(),
            AttributionSource::Speaker => None,
        }
    }
}

/// Which lines a transcript read keeps.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TranscriptFilter {
    pub who: Option<Who>,
    /// Keeps lines ending after this (seconds from the start).
    pub from_s: Option<f64>,
    /// Keeps lines starting before this.
    pub to_s: Option<f64>,
}

/// Whose lines a transcript read keeps ([`resolve_who`]).
#[derive(Clone, Debug, PartialEq)]
pub enum Who {
    /// The lines shown as this speaker (a group's lines for its kept
    /// speaker); with `own_lines_only` (a merged member's ID), only the
    /// lines diarized as it.
    Speaker { id: SpeakerId, own_lines_only: bool },
    /// The lines a person said: their speakers' lines and lines corrected
    /// to them, without lines corrected to someone else.
    Person(PersonId),
    /// The lines whose shown label is this (case-insensitive, trimmed).
    Label(String),
    /// Only the unnamed lines of the voice selected through a legacy label.
    LegacyUnnamedVoice(SpeakerId),
}

/// Whether the transcript shows a segment with this text.
pub(crate) fn has_text(text: &str) -> bool {
    !text.trim().is_empty()
}

/// Overlapping speech that nobody corrected: nobody can tell whose words these
/// are, so they are no speaker's and no person's.
pub(crate) fn is_unattributed(overlapping_speech: bool, line_person: Option<&PersonId>) -> bool {
    overlapping_speech && line_person.is_none()
}

impl Who {
    pub fn selects(&self, s: &TranscriptSegment<'_>) -> bool {
        match self {
            Self::Speaker { .. } | Self::Person(_)
                if is_unattributed(s.overlapping_speech, s.line_person()) =>
            {
                false
            }
            Self::Speaker {
                id,
                own_lines_only: true,
            } => s.diarized_speaker() == Some(*id),
            Self::Speaker { id, .. } => s.speaker == Some(*id),
            Self::Person(p) => s.person_id.as_ref() == Some(p),
            Self::Label(label) => s.matches_label(&fold(label)),
            Self::LegacyUnnamedVoice(id) => {
                s.speaker == Some(*id) && s.person_name.is_none() && !s.overlapping_speech
            }
        }
    }
}

impl TranscriptFilter {
    pub fn selects(&self, s: &TranscriptSegment<'_>) -> bool {
        self.who.as_ref().is_none_or(|w| w.selects(s))
            && self.from_s.is_none_or(|f| s.end > f)
            && self.to_s.is_none_or(|t| s.start < t)
    }
}

/// What `reference` (a CLI `--speaker` or MCP `speaker` argument) selects
/// in `meeting`: a speaker ID of the meeting (`not_found` when it has no
/// such speaker), else the person [`ops::find_person`] names (an
/// ambiguous name is `invalid_input`), else a label some line of the
/// meeting shows (`Voice 2`, `Unknown (mic)`), else `not_found`.
pub fn resolve_who(
    lib: &Library,
    meeting: &Meeting,
    people: &PeopleLookup,
    reference: &str,
) -> Result<Who> {
    resolve_who_with(lib, meeting, people, None, reference)
}

/// Like [`resolve_who`], reusing a precomputed [`PreparedTranscript`] when the
/// label fallback scans lines.
pub fn resolve_who_with(
    lib: &Library,
    meeting: &Meeting,
    people: &PeopleLookup,
    prepared: Option<&PreparedTranscript>,
    reference: &str,
) -> Result<Who> {
    let reference = reference.trim();
    let not_found = || Error::NotFound(format!("speaker {reference:?} in meeting {}", meeting.id));
    if let Ok(id) = reference.parse::<SpeakerId>() {
        meeting.speaker(id).ok_or_else(not_found)?;
        return Ok(Who::Speaker {
            id,
            own_lines_only: ops::is_grouped_member(meeting, id),
        });
    }
    if let Some(p) = ops::find_person(lib, reference)? {
        return Ok(Who::Person(p.id));
    }
    let label = fold(reference);
    let owned;
    let prepared = match prepared {
        Some(p) => p,
        None => {
            owned = PreparedTranscript::new(meeting);
            &owned
        }
    };
    let (_, lines) = prepared.page(meeting, people, &TranscriptFilter::default(), None, None);
    if lines.iter().any(|s| s.matches_label(&label)) {
        return Ok(Who::Label(label));
    }
    // Earlier versions printed "Speaker N" for these same unnamed lines.
    if let Some(id) = label
        .strip_prefix("speaker ")
        .and_then(|number| number.parse::<u32>().ok())
        .filter(|number| label == format!("speaker {number}"))
        .and_then(|number| SpeakerId::new(number).ok())
    {
        let legacy = Who::LegacyUnnamedVoice(id);
        let current = render::voice_label(id.number());
        if lines
            .iter()
            .any(|line| legacy.selects(line) && line.label == current)
        {
            return Ok(legacy);
        }
    }
    Err(not_found())
}

/// Whether a saved line matches a nonempty query folded with `fold_search_text`.
pub fn line_matches(line: &TranscriptLine, folded_query: &str) -> bool {
    !folded_query.is_empty()
        && (crate::names::fold_search_text(&line.text).contains(folded_query)
            || crate::names::fold_search_text(&line.speaker_display_name(NameStyle::Plain))
                .contains(folded_query))
}

/// Precomputed segment order and effective attribution for one meeting so
/// paginated reads project only the requested slice.
#[derive(Clone, Debug)]
pub struct PreparedTranscript {
    order: Vec<usize>,
    attribution: Vec<ops::SegmentAttribution>,
}

impl PreparedTranscript {
    pub fn new(meeting: &Meeting) -> Self {
        Self {
            order: order(meeting),
            attribution: ops::effective_attribution(meeting),
        }
    }

    fn project<'m>(
        &self,
        meeting: &'m Meeting,
        people: &PeopleLookup,
        i: usize,
    ) -> TranscriptSegment<'m> {
        let seg = &meeting.segments[i];
        let a = &self.attribution[i];
        let speaker = seg.speaker.map(|id| ops::effective_speaker(meeting, id));
        let overlapping_speech = !seg.speech_overlap.is_empty();
        let person_id = a
            .person_id
            .as_ref()
            .filter(|_| !is_unattributed(overlapping_speech, a.line_person()));
        let person_name = person_id
            .and_then(|p| people.display_name(p))
            .map(str::to_owned);
        let speaker_label = if overlapping_speech {
            OVERLAP_LABEL.to_owned()
        } else {
            render::speaker_label(meeting, seg.speaker, people)
        };
        let label = match (&person_name, a.line) {
            (Some(name), true) => name.clone(),
            (None, true) if !overlapping_speech => render::speaker_label(meeting, None, people),
            _ => speaker_label.clone(),
        };
        TranscriptSegment {
            import_kind: meeting.import_kind,
            segment_id: seg.id,
            track: &seg.track,
            start: seg.start,
            end: seg.end,
            speaker,
            original_speaker: seg.speaker.filter(|_| speaker != seg.speaker),
            speaker_label,
            assignment: speaker
                .and_then(|s| meeting.speaker(s))
                .map(|s| s.assignment),
            person_id: person_id.cloned(),
            person_name,
            attribution: if a.line {
                AttributionSource::Line
            } else {
                AttributionSource::Speaker
            },
            live_decision: a.live_decision,
            overlapping_speech,
            label,
            text: seg.text.trim(),
            edited: seg.original_text.is_some(),
            original_text: seg.original_text.as_deref(),
        }
    }

    /// Returns `(total_matching, page_segments)` matching `filter`, slicing
    /// directly without projecting skipped rows for unfiltered reads and using
    /// [`TranscriptFilter::selects`] as the single filter rule otherwise.
    pub fn page<'m>(
        &self,
        meeting: &'m Meeting,
        people: &PeopleLookup,
        filter: &TranscriptFilter,
        offset: Option<usize>,
        limit: Option<usize>,
    ) -> (usize, Vec<TranscriptSegment<'m>>) {
        let start = offset.unwrap_or(0);
        let end = limit.map_or(usize::MAX, |n| start.saturating_add(n));
        if filter.who.is_none() && filter.from_s.is_none() && filter.to_s.is_none() {
            let total = self.order.len();
            let lo = start.min(total);
            let hi = end.min(total);
            let rows = self.order[lo..hi]
                .iter()
                .map(|&i| self.project(meeting, people, i))
                .collect();
            return (total, rows);
        }

        let mut total = 0usize;
        let mut rows = Vec::new();
        for &i in &self.order {
            let row = self.project(meeting, people, i);
            if !filter.selects(&row) {
                continue;
            }
            if total >= start && total < end {
                rows.push(row);
            }
            total += 1;
        }
        (total, rows)
    }
}

/// The meeting's transcript segments `filter` keeps, in transcript order.
pub fn transcript<'m>(
    meeting: &'m Meeting,
    people: &PeopleLookup,
    filter: &TranscriptFilter,
) -> Vec<TranscriptSegment<'m>> {
    PreparedTranscript::new(meeting)
        .page(meeting, people, filter, None, None)
        .1
}

/// One shown line: consecutive segments with one shown speaker and one line
/// correction, merged.
#[derive(Clone, Debug, PartialEq)]
pub struct TranscriptLine {
    pub start: f64,
    /// The latest end of its segments.
    pub end: f64,
    pub speaker: Option<SpeakerId>,
    /// The line correction's person, else the shown speaker's named person.
    pub person_id: Option<PersonId>,
    /// The line correction's person (shown as "corrected"), if any.
    pub line_person: Option<PersonId>,
    pub overlapping_speech: bool,
    pub label: String,
    /// The segments' texts joined by single spaces.
    pub text: String,
    /// The merged segments, in order: the scope of "Only this line".
    pub segment_ids: Vec<u32>,
    /// Whether any segment in this line had its text manually edited.
    pub edited: bool,
}

impl TranscriptLine {
    /// Overlapping speech that nobody corrected, which no speaker's or
    /// person's filter has.
    pub fn is_unattributed(&self) -> bool {
        is_unattributed(self.overlapping_speech, self.line_person.as_ref())
    }

    pub fn json_speaker_label(&self, meeting: &Meeting, people: &PeopleLookup) -> String {
        if let Some(name) = self
            .line_person
            .as_ref()
            .and_then(|id| people.display_name(id))
        {
            name.to_owned()
        } else if self.overlapping_speech {
            OVERLAP_LABEL.to_owned()
        } else {
            let speaker = self.speaker.filter(|_| self.line_person.is_none());
            render::speaker_label_as(meeting, speaker, people, NameStyle::Json)
        }
    }

    /// The speaker's label as displayed in a transcript.
    pub fn speaker_display_name(&self, style: NameStyle) -> String {
        let unnamed = self
            .speaker
            .filter(|_| self.person_id.is_none() && !self.overlapping_speech);
        render::display_speaker_label(&self.label, unnamed, style)
    }

    /// `[hh:mm:ss] Label: text` with the label written as `style`.
    pub fn display(&self, style: NameStyle) -> String {
        let label = self.speaker_display_name(style);
        let label = display_label(
            &label,
            self.overlapping_speech && self.line_person.is_some(),
            NameStyle::Raw,
        );
        format_line(self.start, &label, &self.text, NameStyle::Raw)
    }
}

/// A corrected name can appear alongside the overlap label.
pub(crate) fn display_label(label: &str, name_in_overlap: bool, style: NameStyle) -> String {
    let label = style.apply(label);
    if name_in_overlap && label != OVERLAP_LABEL {
        format!("{label} ({OVERLAP_LABEL})")
    } else {
        label
    }
}

/// `segments` (in transcript order) as shown lines.
pub fn merge_lines(segments: &[TranscriptSegment<'_>]) -> Vec<TranscriptLine> {
    let mut lines: Vec<TranscriptLine> = Vec::new();
    for s in segments {
        if s.import_kind.is_meeting()
            && let Some(last) = lines.last_mut()
            && last.speaker == s.speaker
            && last.line_person.as_ref() == s.line_person()
            && last.overlapping_speech == s.overlapping_speech
        {
            if !last.text.is_empty() && !s.text.is_empty() {
                last.text.push(' ');
            }
            last.text.push_str(s.text);
            last.end = last.end.max(s.end);
            last.segment_ids.push(s.segment_id);
            last.edited |= s.edited;
            continue;
        }
        lines.push(TranscriptLine {
            start: s.start,
            end: s.end,
            speaker: s.speaker,
            person_id: s.person_id.clone(),
            line_person: s.line_person().cloned(),
            overlapping_speech: s.overlapping_speech,
            label: s.label.clone(),
            text: s.text.to_owned(),
            segment_ids: vec![s.segment_id],
            edited: s.edited,
        });
    }
    lines
}

/// Maps each non-empty segment ID that borders one or more emptied edited
/// segments (`text` empty, `original_text` present) in the same
/// `(effective_speaker, overlapping_speech)` chronological turn to those
/// emptied segment IDs (in chronological order).
///
/// This keeps deleted sentences from both attributed and unattributed merged
/// lines attached to their visible turn for `edited` badges and Restore
/// without retaining active `utterance_people` voice evidence on empty text.
pub(crate) fn emptied_edit_attachments(
    meeting: &Meeting,
) -> std::collections::BTreeMap<u32, Vec<u32>> {
    let mut attachments = std::collections::BTreeMap::<u32, Vec<u32>>::new();
    if !meeting
        .segments
        .iter()
        .any(|s| s.text.trim().is_empty() && s.original_text.is_some())
    {
        return attachments;
    }
    let attribution = ops::effective_attribution(meeting);
    let mut all_order: Vec<usize> = (0..meeting.segments.len()).collect();
    all_order.sort_by(|&a, &b| compare_segments(&meeting.segments[a], &meeting.segments[b]));
    let turn_key = |i: usize| {
        let seg = &meeting.segments[i];
        (
            seg.speaker.map(|id| ops::effective_speaker(meeting, id)),
            !seg.speech_overlap.is_empty(),
        )
    };
    let mut run_start = 0;
    while run_start < all_order.len() {
        let key = turn_key(all_order[run_start]);
        let mut run_end = run_start + 1;
        while run_end < all_order.len() && turn_key(all_order[run_end]) == key {
            run_end += 1;
        }
        let run = &all_order[run_start..run_end];
        let mut pos = 0;
        while pos < run.len() {
            let seg = &meeting.segments[run[pos]];
            if !seg.text.trim().is_empty() || seg.original_text.is_none() {
                pos += 1;
                continue;
            }
            let gap_start = pos;
            let mut emptied_ids = Vec::new();
            while pos < run.len() && meeting.segments[run[pos]].text.trim().is_empty() {
                if meeting.segments[run[pos]].original_text.is_some() {
                    emptied_ids.push(meeting.segments[run[pos]].id);
                }
                pos += 1;
            }
            let gap_end = pos;
            if emptied_ids.is_empty() {
                continue;
            }
            let left = (0..gap_start)
                .rev()
                .map(|k| run[k])
                .find(|&idx| !meeting.segments[idx].text.trim().is_empty());
            let right = (gap_end..run.len())
                .map(|k| run[k])
                .find(|&idx| !meeting.segments[idx].text.trim().is_empty());
            let mut targets = Vec::new();
            match (left, right) {
                (Some(l), Some(r))
                    if attribution[l].line_person() == attribution[r].line_person() =>
                {
                    targets.push(meeting.segments[l].id);
                }
                (Some(l), Some(r)) => {
                    targets.push(meeting.segments[l].id);
                    targets.push(meeting.segments[r].id);
                }
                (Some(l), None) => targets.push(meeting.segments[l].id),
                (None, Some(r)) => targets.push(meeting.segments[r].id),
                (None, None) => {}
            }
            for target_id in targets {
                let entry = attachments.entry(target_id).or_default();
                for &empty_id in &emptied_ids {
                    if !entry.contains(&empty_id) {
                        entry.push(empty_id);
                    }
                }
            }
        }
        run_start = run_end;
    }
    attachments
}

/// Marks merged lines as `edited` when an adjacent segment of the same turn
/// was emptied by an edit (`text` empty, `original_text` present).
pub fn annotate_emptied_edits(meeting: &Meeting, lines: &mut [TranscriptLine]) {
    let attachments = emptied_edit_attachments(meeting);
    if attachments.is_empty() {
        return;
    }
    for line in lines {
        if !line.edited
            && line
                .segment_ids
                .iter()
                .any(|id| attachments.contains_key(id))
        {
            line.edited = true;
        }
    }
}

/// `[hh:mm:ss] Label: text`, the label written as `style` (`Plain` for
/// terminal text, `Markdown` for `meeting.md` and Markdown exports); the
/// text is never rewritten.
pub fn format_line(start: f64, label: &str, text: &str, style: NameStyle) -> String {
    if label.is_empty() {
        format!("[{}] {text}", format_hms(start))
    } else {
        format!("[{}] {}: {}", format_hms(start), style.apply(label), text)
    }
}

/// Resolves `segment_ids` to first-match positions in `meeting.segments`,
/// indexing by ID when resolving more than two IDs to avoid O(K * U) scans.
pub(crate) fn segment_positions(meeting: &Meeting, segment_ids: &[u32]) -> Vec<Option<usize>> {
    if segment_ids.len() <= 2 {
        return segment_ids
            .iter()
            .map(|id| meeting.segments.iter().position(|s| s.id == *id))
            .collect();
    }
    let mut index_by_id = std::collections::HashMap::with_capacity(meeting.segments.len());
    for (idx, seg) in meeting.segments.iter().enumerate() {
        index_by_id.entry(seg.id).or_insert(idx);
    }
    segment_ids
        .iter()
        .map(|id| index_by_id.get(id).copied())
        .collect()
}

/// Fingerprints of `segment_ids` in `meeting` (all of them, or `None` when
/// one is gone): what a line correction is written against.
pub fn line_fingerprints(
    meeting: &Meeting,
    segment_ids: &[u32],
) -> Option<Vec<SegmentFingerprint>> {
    segment_positions(meeting, segment_ids)
        .into_iter()
        .map(|idx| Some(ops::segment_fingerprint(&meeting.segments[idx?])))
        .collect()
}

/// Canonical chronological order of transcript segments: by start time, then ID.
pub(crate) fn compare_segments(a: &Segment, b: &Segment) -> std::cmp::Ordering {
    a.start.total_cmp(&b.start).then(a.id.cmp(&b.id))
}

/// Indices of the non-empty segments of `meeting` in transcript order.
fn order(meeting: &Meeting) -> Vec<usize> {
    let segs: &[Segment] = &meeting.segments;
    let mut order: Vec<usize> = (0..segs.len())
        .filter(|&i| has_text(&segs[i].text))
        .collect();
    order.sort_by(|&a, &b| compare_segments(&segs[a], &segs[b]));
    order
}

use crate::fold;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::{
        GroupOrigin, Person, Segment, Speaker, SpeakerGroup, UtterancePerson, now, sha256_hex,
        tests::sample_meeting,
    };

    #[test]
    fn missing_corrected_person_never_labels_the_line_as_its_speaker() {
        let mut meeting = sample_meeting();
        let people = PeopleLookup::new([Person::new(
            meeting.speakers[0].person_id.clone().unwrap(),
            "Morgan",
        )]);
        let missing = PersonId::parse("p-b2b2b2").unwrap();
        let fp = ops::segment_fingerprint(&meeting.segments[0]);
        meeting.utterance_people.push(UtterancePerson {
            track: fp.track,
            start: fp.start,
            end: fp.end,
            text_sha256: fp.text_sha256,
            person_id: missing.clone(),
            at: now(),
            live_decision: None,
        });
        for expected in ["Unknown", OVERLAP_LABEL] {
            let rows = transcript(&meeting, &people, &TranscriptFilter::default());
            let row = &rows[0];
            assert_eq!(row.line_person(), Some(&missing));
            assert_eq!(row.label, expected);
            assert_eq!(row.diarized_speaker(), meeting.segments[0].speaker);
            if !row.overlapping_speech {
                assert_eq!(row.speaker_label, "Morgan");
            }
            let lines = merge_lines(&rows);
            assert_eq!(lines[0].json_speaker_label(&meeting, &people), expected);
            assert!(!line_matches(&lines[0], "morgan"));
            meeting.segments[0].speech_overlap = vec![[1.0, 2.5]];
        }
    }

    #[test]
    fn prepared_transcript_page_matches_full_transcript_across_filters() {
        let mut meeting = sample_meeting();
        let p1 = PersonId::parse("p-a1a1a1").unwrap();
        let s1 = SpeakerId::new(1).unwrap();
        let s2 = SpeakerId::new(2).unwrap();
        let s3 = SpeakerId::new(3).unwrap();
        meeting.speakers.push(Speaker::new(s3, "t0"));
        meeting
            .speaker_groups
            .push(SpeakerGroup::new(s1, [s3], GroupOrigin::User));
        let corrected_overlap_text = "Corrected overlap";
        meeting.segments = vec![
            Segment {
                id: 3,
                track: "t0".into(),
                start: 10.0,
                end: 15.0,
                speaker: Some(s2),
                text: "Second voice".into(),
                original_text: None,
                words: Vec::new(),
                speech_overlap: Vec::new(),
            },
            Segment {
                id: 1,
                track: "t0".into(),
                start: 0.0,
                end: 5.0,
                speaker: Some(s1),
                text: "First voice".into(),
                original_text: None,
                words: Vec::new(),
                speech_overlap: Vec::new(),
            },
            Segment {
                id: 2,
                track: "t0".into(),
                start: 5.0,
                end: 10.0,
                speaker: Some(s2),
                text: "Overlapping talk".into(),
                original_text: None,
                words: Vec::new(),
                speech_overlap: vec![[5.0, 10.0]],
            },
            Segment {
                id: 5,
                track: "t0".into(),
                start: 15.0,
                end: 20.0,
                speaker: Some(s3),
                text: "Grouped member line".into(),
                original_text: None,
                words: Vec::new(),
                speech_overlap: Vec::new(),
            },
            Segment {
                id: 6,
                track: "t0".into(),
                start: 20.0,
                end: 22.0,
                speaker: Some(s2),
                text: corrected_overlap_text.into(),
                original_text: None,
                words: Vec::new(),
                speech_overlap: vec![[20.0, 22.0]],
            },
            Segment {
                id: 4,
                track: "t0".into(),
                start: 22.0,
                end: 25.0,
                speaker: Some(s1),
                text: "Closing remark".into(),
                original_text: None,
                words: Vec::new(),
                speech_overlap: Vec::new(),
            },
        ];
        meeting.utterance_people.push(UtterancePerson {
            track: "t0".into(),
            start: 20.0,
            end: 22.0,
            text_sha256: sha256_hex(corrected_overlap_text.as_bytes()),
            person_id: p1.clone(),
            at: now(),
            live_decision: None,
        });
        let people = PeopleLookup::new([Person::new(p1.clone(), "Morgan")]);
        let prepared = PreparedTranscript::new(&meeting);
        let unfiltered = transcript(&meeting, &people, &TranscriptFilter::default());
        let filters = [
            TranscriptFilter::default(),
            TranscriptFilter {
                who: Some(Who::Person(p1)),
                from_s: None,
                to_s: None,
            },
            TranscriptFilter {
                who: Some(Who::Speaker {
                    id: s1,
                    own_lines_only: false,
                }),
                from_s: None,
                to_s: None,
            },
            TranscriptFilter {
                who: Some(Who::Speaker {
                    id: s3,
                    own_lines_only: true,
                }),
                from_s: None,
                to_s: None,
            },
            TranscriptFilter {
                who: Some(Who::Speaker {
                    id: s2,
                    own_lines_only: false,
                }),
                from_s: None,
                to_s: None,
            },
            TranscriptFilter {
                who: Some(Who::LegacyUnnamedVoice(s2)),
                from_s: None,
                to_s: None,
            },
            TranscriptFilter {
                who: Some(Who::Label("Voice 2".into())),
                from_s: None,
                to_s: None,
            },
            TranscriptFilter {
                who: None,
                from_s: Some(4.0),
                to_s: Some(21.0),
            },
        ];
        for filter in &filters {
            let expected: Vec<_> = unfiltered
                .iter()
                .filter(|s| filter.selects(s))
                .cloned()
                .collect();
            for offset in 0..=expected.len() + 1 {
                for limit in [None, Some(1), Some(2), Some(10)] {
                    let (total, page) =
                        prepared.page(&meeting, &people, filter, Some(offset), limit);
                    assert_eq!(total, expected.len());
                    let lo = offset.min(expected.len());
                    let hi =
                        limit.map_or(expected.len(), |n| lo.saturating_add(n).min(expected.len()));
                    assert_eq!(page, expected[lo..hi]);
                }
            }
        }
    }
}
