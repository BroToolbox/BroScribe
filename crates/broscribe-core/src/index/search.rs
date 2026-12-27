//! Reads: keyword, semantic and hybrid search, meetings, review queue,
//! people, and the windows still missing a vector.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{DateTime, FixedOffset};
use rusqlite::functions::FunctionFlags;
use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension, params, params_from_iter};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use unicode_normalization::char::is_combining_mark;

use super::page::{
    CURSOR_MISMATCH, CURSOR_STALE, CursorRequest, Dir, IndexRevision, MAX_PAGE_SIZE, Page, PageKey,
    PageKind, PageSnapshot, QueryFingerprint, after_sql, invalid_key, real, unpaged_limit,
};
use super::schema::{INDEX_V18_VERSION, PERSON_CRM_VERSION, REVIEW_EVIDENCE_VERSION};
use super::vectors::{dot_blob, normalize};
use super::windows::window_text;
use super::{Index, db, enum_str, fold, projection_json};
use crate::names::fold_search_text;
use crate::ops::{CheckEvidence, GroupEvidence, ReviewAudio, ReviewEvidence};
use crate::render::{NameStyle, display_speaker_label, machine_unnamed_speaker_label, voice_label};
use crate::schema::{Assignment, ImportKind, ProcessingStatus, Source, sha256_hex};
use crate::transcript::OVERLAP_LABEL;
use crate::{Error, Library, MeetingId, PersonId, Result, SpeakerId};

#[cfg(any(test, all(debug_assertions, feature = "test-no-fsync")))]
thread_local! {
    static FUSED_RANKING_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[doc(hidden)]
#[cfg(any(test, all(debug_assertions, feature = "test-no-fsync")))]
pub fn fused_ranking_calls() -> usize {
    FUSED_RANKING_CALLS.get()
}

#[doc(hidden)]
#[cfg(any(test, all(debug_assertions, feature = "test-no-fsync")))]
pub fn reset_fused_ranking_calls() {
    FUSED_RANKING_CALLS.set(0);
}

/// Marks around matched terms in snippets.
pub(super) const MARK_START: &str = "**";
pub(super) const MARK_END: &str = "**";
pub(super) const ELLIPSIS: &str = "…";
/// Tokens per snippet.
pub(super) const SNIPPET_TOKENS: u32 = 16;
/// Reciprocal-rank-fusion constant (plan §3).
const RRF_K: f64 = 60.0;
/// Segments taken from the keyword leg of a hybrid search.
const KEYWORD_CANDIDATES: usize = 1000;
/// Windows taken from the semantic leg.
const SEMANTIC_CANDIDATES: usize = 200;

/// How [`Index::search`] ranks utterances.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchMode {
    /// FTS5 bm25 over single utterances.
    #[default]
    Keyword,
    /// Cosine similarity of the query embedding with window vectors.
    Semantic,
    /// Reciprocal-rank fusion (k = 60) of both, at window level.
    Hybrid,
}

/// The query text embedded by the text model whose vectors are searched.
#[derive(Clone, Debug, PartialEq)]
pub struct QueryVector {
    /// Vector-cache key of the model (registry ID or `provider:model`).
    pub model: String,
    pub vector: Vec<f32>,
}

/// The date order of unranked meeting lists.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MeetingOrder {
    #[default]
    Newest,
    Oldest,
}

impl MeetingOrder {
    fn date_order(self) -> &'static str {
        match self {
            Self::Newest => " ORDER BY m.started_unix DESC, m.id",
            Self::Oldest => " ORDER BY m.started_unix ASC, m.id",
        }
    }

    fn date_direction(self) -> Dir {
        match self {
            Self::Newest => Dir::Desc,
            Self::Oldest => Dir::Asc,
        }
    }
}

/// Filters shared by [`Index::search`] and [`Index::search_meetings`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SearchQuery {
    /// Free text; every term must match (diacritics and case ignored). FTS
    /// syntax is not interpreted. Text without any searchable term matches
    /// nothing in keyword mode.
    pub text: Option<String>,
    /// `text` may still be being typed: its last word, from three letters or
    /// digits, also matches the longer words it starts.
    pub prefix: bool,
    /// A person ID, name, alias or e-mail (case-insensitive).
    pub person: Option<String>,
    /// A tag (case-insensitive).
    pub tag: Option<String>,
    /// Meetings with an enrichment topic containing this (case-insensitive).
    pub topic: Option<String>,
    /// Meetings that started at or after this time.
    pub since: Option<DateTime<FixedOffset>>,
    /// Meetings that started before this time.
    pub until: Option<DateTime<FixedOffset>>,
    pub meeting: Option<MeetingId>,
    /// The meeting's app (case-insensitive).
    pub app: Option<String>,
    /// Imported or recorded meetings.
    pub source: Option<Source>,
    /// Match meetings with (true) or without (false) actionable unnamed voices.
    pub needs_names: Option<bool>,
    /// Match meetings with (true) or without (false) a saved summary.
    pub has_summary: Option<bool>,
    /// At most this many results; `None` for all.
    pub limit: Option<usize>,
    /// Ranking of [`Index::search`]; ignored by [`Index::search_meetings`].
    pub mode: SearchMode,
    /// Date order of meeting results without a text query.
    pub meeting_order: MeetingOrder,
    /// Embedding of `text`, required by [`SearchMode::Semantic`] and used by
    /// [`SearchMode::Hybrid`] when present.
    pub query_vector: Option<QueryVector>,
}

/// One matching utterance.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SearchHit {
    pub meeting_id: MeetingId,
    pub meeting_title: Option<String>,
    pub started_at: DateTime<FixedOffset>,
    pub segment_id: u32,
    pub speaker_id: Option<SpeakerId>,
    /// The attributed person (line correction, else named
    /// speaker), else the shown speaker's unnamed label (`Unknown (mic)`,
    /// `Speaker N`), or `Unknown` without a speaker. Empty for other audio.
    pub speaker_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    speaker_display_name: Option<String>,
    pub start: f64,
    pub end: f64,
    /// Text around the match with terms in `**…**`; the whole text when the
    /// query has no text or the segment was found semantically only.
    pub snippet: String,
    /// Semantic mode: cosine similarity; hybrid mode: fused RRF score.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub score: Option<f64>,
    /// Facts about the meeting containing this result.
    pub meeting_details: MeetingRowDetails,
    pub meeting_processing_status: ProcessingStatus,
}

impl SearchHit {
    fn apply_meeting_details(&mut self, row: &MeetingRowDetails, status: ProcessingStatus) {
        if !row.import_kind.is_meeting() {
            self.speaker_name.clear();
            self.speaker_display_name = None;
        }
        self.meeting_details = row.clone();
        self.meeting_processing_status = status;
    }

    /// The indexed attribution as shown to a person reading the search result.
    pub fn display_speaker_name(&self) -> String {
        self.speaker_display_name
            .as_ref()
            .unwrap_or(&self.speaker_name)
            .clone()
    }
}

/// Fields needed to choose a meeting when linking or filtering an action.
pub struct ActionMeeting {
    pub meeting_id: MeetingId,
    pub title: Option<String>,
    pub started_at: DateTime<FixedOffset>,
}

/// One matching meeting.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct MeetingHit {
    pub meeting_id: MeetingId,
    pub title: Option<String>,
    pub started_at: DateTime<FixedOffset>,
    pub duration_s: f64,
    pub source: Source,
    pub app: Option<String>,
    pub tags: Vec<String>,
    pub processing_status: ProcessingStatus,
    pub participant_count: u32,
    #[serde(flatten)]
    pub row: MeetingRowDetails,
    /// On-device routing to the active recording for a provisional row.
    #[serde(skip)]
    pub provisional_session_id: Option<String>,
    /// Matched title, tags or participants, when the query has text.
    pub snippet: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata_match: Option<MetadataMatch>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matched_person: Option<String>,
}

/// Bounded avatar preview. The total includes every resolved profile in
/// the meeting, whether linked as a participant, speaker or line attribution.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct MeetingRowDetails {
    /// Local display and filtering only. Ordinary recordings are meetings.
    #[serde(skip)]
    pub import_kind: ImportKind,
    pub participants: Vec<MeetingParticipant>,
    pub people_count: u32,
    /// Actionable unnamed voices, using Review's placement and grouping.
    /// Absent while a legacy row still needs to be rebuilt.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unnamed_voice_count: Option<u32>,
    /// Unnamed voices in Review's Too short to tell group.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub short_voice_count: Option<u32>,
    /// Includes a retained summary that is now out of date.
    pub has_summary: bool,
}

/// A meeting and the bytes of its audio in the library.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct MeetingAudioUse {
    pub id: MeetingId,
    pub title: Option<String>,
    pub started_at: DateTime<FixedOffset>,
    pub audio_bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct MeetingParticipant {
    pub person_id: PersonId,
    pub display_name: String,
    pub is_self: bool,
    pub hue: u8,
}

/// A People match and the fields needed to display it in global Search.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PersonSearchHit {
    pub id: PersonId,
    pub name: String,
    pub is_self: bool,
    pub hue: u8,
}

/// A page of global Search's People, Tags or generated-text matches.
pub struct CatalogPage<T> {
    pub items: Vec<T>,
    pub next_cursor: Option<CatalogCursor>,
}

/// In-process keyset cursor. It holds a private sort key and is deliberately
/// not serializable. Each page validates the query and the index revision.
#[derive(Clone)]
pub struct CatalogCursor {
    revision: IndexRevision,
    terms: String,
    key: CatalogKey,
}

#[derive(Clone)]
pub(super) enum CatalogKey {
    Person(String, PersonId),
    Tag(String),
    /// Rank, meeting and template (empty for the summary).
    Generated(f64, String, String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MetadataMatch {
    Title,
    Tags,
    People,
}

/// A window text that has no vector yet for the model asked about.
#[cfg(any(test, feature = "test-support"))]
#[derive(Clone, Debug, PartialEq)]
pub struct PendingWindow {
    /// The first meeting (by ID) with a window holding this text.
    pub meeting_id: MeetingId,
    pub text_sha256: String,
    pub text: String,
}

/// Compact reference to a window whose text still needs a vector, captured
/// without joining `utterances` so utterance text can be loaded per batch
/// via [`Index::load_window_text`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingWindowRef {
    pub meeting_id: MeetingId,
    pub window_id: String,
    pub text_sha256: String,
}

/// A speaker awaiting confirmation, including named caption-only identities needing review.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ReviewItem {
    pub meeting_id: MeetingId,
    pub meeting_title: Option<String>,
    pub started_at: DateTime<FixedOffset>,
    pub speaker_id: SpeakerId,
    pub talk_s: f64,
    pub assignment: Assignment,
    /// The auto-named person, if any.
    pub person_id: Option<PersonId>,
    pub person_name: Option<String>,
    pub score: Option<f32>,
    pub suggested_person_id: Option<PersonId>,
    pub suggested_name: Option<String>,
    pub suggested_score: Option<f32>,
}

pub(crate) struct IndexedReviewItem {
    pub item: ReviewItem,
    pub evidence: ReviewEvidence,
    pub group: Option<GroupEvidence>,
    pub dir: String,
    pub audio: Option<ReviewAudio>,
}

/// An indexed profile without the speaker statistics in [`PersonSummary`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PersonProfile {
    pub id: PersonId,
    pub name: String,
    pub is_self: bool,
    pub aliases: Vec<String>,
    pub emails: Vec<String>,
    pub company: Option<String>,
    pub role: Option<String>,
    pub hue: u8,
}

/// A person with the meetings and talk time they are named in
/// (`confirmed` or `auto` speakers).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct PersonSummary {
    pub id: PersonId,
    pub name: String,
    pub is_self: bool,
    pub aliases: Vec<String>,
    pub emails: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub company: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// The person's hue, 1 to [`crate::schema::PERSON_HUES`] (see
    /// [`crate::schema::Person::hue`]).
    pub hue: u8,
    pub meetings: u32,
    pub talk_s: f64,
}

/// How a meeting relates to a person ([`Index::person_meeting_candidates`]),
/// from its files when it was last indexed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PersonRelation {
    /// A shown speaker is named as them (confirmed or auto).
    Speaker,
    /// A line correction attributes a line to them.
    Line,
    /// A participant is linked to them.
    Participant,
    /// A live decision awaiting review targets them: a review item, not
    /// an attribution or a voice.
    LiveReview,
}

/// A meeting related to a person, to be checked against its files.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct PersonMeetingCandidate {
    pub meeting_id: MeetingId,
    pub started_at: DateTime<FixedOffset>,
    /// Sorted, never empty.
    pub relations: Vec<PersonRelation>,
}

/// [`Index::last_shared_meeting`]'s answer.
#[derive(Clone, Debug, PartialEq)]
pub struct SharedMeeting {
    pub meeting_id: MeetingId,
    pub title: Option<String>,
    pub started_at: DateTime<FixedOffset>,
    pub open_actions: Vec<super::ActionItem>,
}

/// Turns user text into a safe FTS5 query: each whitespace-separated term is
/// quoted (inner `"` doubled) and the terms are joined by `AND`, so operators,
/// `*`, `-`, `^`, column filters and parentheses are plain text. Terms without
/// a letter or digit are dropped; `None` when nothing is left.
pub fn fts_query(text: &str) -> Option<String> {
    fts_terms(text, false)
}

/// [`fts_query`] of a text that, when `prefix`, may still be being typed.
pub(super) fn typed_fts_query(text: &str, prefix: bool) -> Option<String> {
    fts_terms(text, prefix && open_word(text))
}

/// [`fts_query`]; `open`: the last term also matches the words it starts.
pub(super) fn fts_terms(text: &str, open: bool) -> Option<String> {
    let mut terms: Vec<String> = text
        .split_whitespace()
        .filter(|t| t.chars().any(char::is_alphanumeric))
        .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
        .collect();
    if open && let Some(last) = terms.last_mut() {
        // Alone, the prefix would weigh every word it starts alike; the
        // exact term adds its own score and so usually ranks first.
        *last = format!("({last} OR {last} *)");
    }
    (!terms.is_empty()).then(|| terms.join(" AND "))
}

/// Whether the last word of `text` may still be being typed: it has three or
/// more letters or digits, combining marks not counted. A quote, `*` or other
/// mark after it ends the word, and words in quotes always match whole.
pub(super) fn open_word(text: &str) -> bool {
    let letters = text
        .trim_end()
        .chars()
        .rev()
        .take_while(|c| c.is_alphanumeric() || is_combining_mark(*c))
        .filter(|c| !is_combining_mark(*c));
    letters.count() >= 3 && text.matches('"').count().is_multiple_of(2)
}

/// SQL display name of person alias `p` (NULL when unnamed), as
/// `PeopleLookup::display_name`.
pub(super) fn display_name_sql(p: &str) -> String {
    format!("CASE WHEN trim({p}.name) <> '' THEN {p}.name WHEN {p}.is_self = 1 THEN 'Me' END")
}

fn search_words(text: &str) -> impl Iterator<Item = &str> {
    search_word_spans(text).map(|(_, word)| word)
}

pub(super) fn search_word_spans(text: &str) -> impl Iterator<Item = (usize, &str)> {
    let mut offset = 0;
    text.split(|c: char| !c.is_alphanumeric())
        .map(move |word| {
            let start = offset;
            offset += word.len();
            if let Some(separator) = text[offset..].chars().next() {
                offset += separator.len_utf8();
            }
            (start, word)
        })
        .filter(|(_, word)| !word.is_empty())
}

fn person_hue(id: &PersonId, hue: i64) -> u8 {
    // A row indexed before hues, or a person with no stored hue.
    match u8::try_from(hue) {
        Ok(hue @ 1..=crate::schema::PERSON_HUES) => hue,
        _ => crate::schema::derived_hue(id),
    }
}

/// SQL for the IDs of the people matching bound parameter `n` (folded).
fn person_ids_sql(n: usize) -> String {
    format!(
        "SELECT id FROM people WHERE id = ?{n} OR name_fold = ?{n}
         OR id IN (SELECT person_id FROM person_aliases WHERE alias_fold = ?{n})
         OR id IN (SELECT person_id FROM person_emails WHERE email_fold = ?{n})"
    )
}

const ROW_PARTICIPANT_LIMIT: u32 = 4;
const REVIEW_CANDIDATE: &str = "s.assignment NOT IN ('confirmed', 'auto')
    OR pp.needs_review = 1 OR (s.assignment = 'auto' AND pp.id IS NULL)";
const HAS_SUMMARY: &str =
    "EXISTS (SELECT 1 FROM enrichments e WHERE e.meeting_id = m.id AND has_text(e.summary))";

/// The utterance columns every hit query selects first (`u`, `m`, `p`
/// aliases, plus `s` for the utterance's shown speaker; see [`hit_joins`]),
/// followed by the snippet or text column. An unnamed mic speaker can retain
/// its indexed `Unknown (mic)` label. Numbered fallbacks come from the speaker
/// ID so cached labels from earlier versions use the current display format.
fn hit_columns() -> String {
    // A named speaker's line without a person is uncorrected overlapping speech.
    let name = format!(
        "coalesce({}, CASE WHEN u.person_id IS NULL AND s.person_id IS NOT NULL
             AND s.assignment IN ('confirmed', 'auto') THEN '{OVERLAP_LABEL}' END)",
        display_name_sql("p")
    );
    format!(
        "SELECT m.id, m.title, m.started_at, u.segment_id, u.speaker_id,
                {name}, coalesce(s.label = 'Unknown (mic)', 0), u.start_s, u.end_s, u.window_id, "
    )
}

/// The joins [`hit_columns`] needs after `utterances u`.
/// When `force_utterance_first` is true, uses `CROSS JOIN` into `meetings` so
/// SQLite drives from a selective `utterances` index (such as `utterances_person`)
/// rather than scanning `meetings_started` across the whole library.
fn hit_joins_ordered(meetings: &str, force_utterance_first: bool) -> String {
    let join = if force_utterance_first {
        "CROSS JOIN"
    } else {
        "JOIN"
    };
    format!(" {join} {meetings} m ON m.id = u.meeting_id{HIT_NAMES}")
}

/// The joins [`hit_columns`] needs after `utterances u`.
fn hit_joins(meetings: &str) -> String {
    hit_joins_ordered(meetings, false)
}

/// The names [`hit_columns`] needs, also after `meetings m CROSS JOIN utterances u`.
const HIT_NAMES: &str = " LEFT JOIN people p ON p.id = u.person_id
    LEFT JOIN speakers s ON s.meeting_id = u.meeting_id AND s.speaker_id = u.speaker_id";

/// Joins window `w` to its utterances `u` through the time index. The ID
/// decides: windows of two tracks overlap. A window an older layout wrote
/// can end before it starts.
pub(super) const WINDOW_LINES: &str = "u.meeting_id = w.meeting_id
    AND u.start_s BETWEEN w.start_s AND max(w.start_s, w.end_s) AND u.window_id = w.id";

/// One row of [`hit_columns`] plus the snippet.
type RawHit = (
    String,
    Option<String>,
    String,
    i64,
    Option<String>,
    Option<String>,
    bool,
    f64,
    f64,
    String,
    String,
);

fn raw_hit(r: &rusqlite::Row<'_>) -> rusqlite::Result<RawHit> {
    Ok((
        r.get(0)?,
        r.get(1)?,
        r.get(2)?,
        r.get(3)?,
        r.get(4)?,
        r.get(5)?,
        r.get(6)?,
        r.get(7)?,
        r.get(8)?,
        r.get(9)?,
        r.get(10)?,
    ))
}

/// The hit and its window ID.
fn to_hit(raw: RawHit) -> Result<(SearchHit, String)> {
    let (id, title, started, seg, spk, name, microphone, start, end, window, snippet) = raw;
    let speaker_id = spk.as_deref().map(speaker_id).transpose()?;
    let unnamed = name.is_none();
    let unnamed_microphone = unnamed && microphone;
    let speaker_name =
        name.unwrap_or_else(|| machine_unnamed_speaker_label(speaker_id, unnamed_microphone));
    let display = match speaker_id {
        Some(id) if unnamed && !unnamed_microphone => voice_label(id.number()),
        _ => display_speaker_label(
            &speaker_name,
            speaker_id.filter(|_| unnamed_microphone),
            NameStyle::Plain,
        ),
    };
    let speaker_display_name = (display != speaker_name).then_some(display);
    Ok((
        SearchHit {
            meeting_id: meeting_id(&id)?,
            meeting_title: title,
            started_at: timestamp(&started)?,
            segment_id: as_u32(seg)?,
            speaker_id,
            speaker_name,
            speaker_display_name,
            start,
            end,
            snippet,
            score: None,
            meeting_details: MeetingRowDetails::default(),
            meeting_processing_status: ProcessingStatus::default(),
        },
        window,
    ))
}

/// The meeting columns every meeting query selects first: ID, title,
/// start, duration, source, app and participant count, then the FTS fields.
type MeetingRaw = (
    String,
    Option<String>,
    String,
    f64,
    String,
    Option<String>,
    u32,
    Option<String>,
    Option<String>,
    Option<String>,
);

const MEETING_COLUMNS: &str = "m.id, m.title, m.started_at, m.duration_s, m.source, m.app,
    (SELECT count(*) FROM participants p WHERE p.meeting_id = m.id)";
const MATCH_COLUMN: &str = "CASE
    WHEN highlight(meetings_fts, 1, '[', ']') != meetings_fts.title THEN 'title'
    WHEN highlight(meetings_fts, 3, '[', ']') != meetings_fts.participants THEN 'people'
    WHEN highlight(meetings_fts, 2, '[', ']') != meetings_fts.tags THEN 'tags' END";
const MATCHED_PEOPLE: &str = "highlight(meetings_fts, 3, char(31), char(31))";

fn meeting_raw(r: &rusqlite::Row<'_>) -> rusqlite::Result<MeetingRaw> {
    Ok((
        r.get(0)?,
        r.get(1)?,
        r.get(2)?,
        r.get(3)?,
        r.get(4)?,
        r.get(5)?,
        r.get(6)?,
        r.get(7)?,
        r.get(8)?,
        r.get(9)?,
    ))
}

#[derive(Clone, Copy, Default)]
struct VoiceCounts {
    actionable: u32,
    short: u32,
}

#[derive(Default)]
struct MeetingVoices {
    /// Absent when a legacy snapshot still needs Review evidence backfilled.
    reviews: Option<Arc<BTreeMap<MeetingId, crate::ops::MeetingVoiceReview>>>,
    /// JSON array so any number of IDs fits in one bound SQL parameter.
    actionable_ids: Option<String>,
}

impl MeetingVoices {
    fn read(index: &Index, q: &SearchQuery) -> Result<Self> {
        if !index.review_evidence_ready()? {
            return if q.needs_names.is_some() {
                Err(Error::Schema(
                    "Review evidence for the needs_names filter is unavailable. Run `broscribe index rebuild`.".into(),
                ))
            } else {
                Ok(Self::default())
            };
        }
        let pending_state = Index::pending_review_state(&index.lib_root)?;
        let lib = Library::open_existing(&index.lib_root)?;
        let reviews = crate::ops::indexed_meeting_voice_reviews(
            &lib,
            index,
            &index.review_config,
            &pending_state,
        )?;
        let actionable_ids = if q.needs_names.is_some() {
            let ids: Vec<_> = reviews
                .iter()
                .filter(|(_, review)| !review.needs_names.is_empty())
                .map(|(id, _)| id.as_str())
                .collect();
            Some(projection_json(&ids)?)
        } else {
            None
        };
        Ok(Self {
            reviews: Some(reviews),
            actionable_ids,
        })
    }

    fn count(&self, id: &str) -> Option<VoiceCounts> {
        self.reviews.as_ref().map(|reviews| {
            reviews.get(id).map_or_default(|review| VoiceCounts {
                actionable: review.needs_names.len() as u32,
                short: review.too_short.len() as u32,
            })
        })
    }
}

struct MeetingDetails {
    row: MeetingRowDetails,
    status: ProcessingStatus,
    provisional_session_id: Option<String>,
}

/// The people part of a meeting's `meetings_fts` row, in its order: each
/// participant as listed, then the linked people by name. Yields the person's
/// ID, if linked, the name to show and the indexed text.
pub(super) fn people_texts(
    conn: &Connection,
    meeting: &str,
) -> Result<Vec<(Option<String>, String, String)>> {
    let mut out = Vec::new();
    for sql in [
        "SELECT t.person_id, coalesce(nullif(p.name, ''), nullif(t.name, ''), t.email, ''),
                coalesce(t.name, '') || ' ' || coalesce(t.email, '')
         FROM participants t LEFT JOIN people p ON p.id = t.person_id
         WHERE t.meeting_id = ?1 ORDER BY t.rowid",
        "SELECT id, name, name FROM people WHERE id IN (
             SELECT person_id FROM person_meetings
             WHERE meeting_id = ?1 AND relation IN ('participant', 'speaker', 'line')
         ) ORDER BY name_fold, id",
    ] {
        let mut statement = conn.prepare_cached(sql).map_err(db)?;
        let mut rows = statement.query([meeting]).map_err(db)?;
        while let Some(row) = rows.next().map_err(db)? {
            out.push((
                row.get(0).map_err(db)?,
                row.get(1).map_err(db)?,
                row.get(2).map_err(db)?,
            ));
        }
    }
    Ok(out)
}

/// The first person whose indexed texts hold most of the words of `query`
/// whole, then most of the words marked in `people` ([`MATCHED_PEOPLE`]), each
/// counted once: an address may repeat a name. A linked person's roster
/// entries and profile count together. `None` when the texts are not the
/// indexed ones or every match spans two of them.
fn matched_person(
    query: &str,
    people: &str,
    texts: Vec<(Option<String>, String, String)>,
) -> Option<String> {
    let query = fold_search_text(query);
    let query: HashSet<_> = search_words(&query).map(str::to_owned).collect();
    let mut plain = String::with_capacity(people.len());
    let mut matches = Vec::new();
    for (i, part) in people.split('\u{1f}').enumerate() {
        let start = plain.len();
        plain.push_str(part);
        if i % 2 == 1 {
            matches.push((start, plain.len()));
        }
    }
    let mut found: Vec<(Option<String>, String, HashSet<String>)> = Vec::new();
    let mut start = 0;
    for (id, name, text) in texts {
        let end = start + text.len();
        if plain.get(start..end) != Some(text.as_str()) {
            return None;
        }
        let known = found
            .iter()
            .position(|(known, ..)| id.is_some() && *known == id);
        let entry = known.unwrap_or_else(|| {
            found.push((id, name, HashSet::new()));
            found.len() - 1
        });
        for &(from, to) in matches.iter().filter(|m| start <= m.0 && m.1 <= end) {
            let marked = fold_search_text(&plain[from..to]);
            found[entry]
                .2
                .extend(search_words(&marked).map(str::to_owned));
        }
        start = end + 1;
    }
    found
        .into_iter()
        .filter(|(_, name, words)| !name.is_empty() && !words.is_empty())
        .rev() // `max_by_key` keeps the last of equals
        .max_by_key(|(.., words)| (words.intersection(&query).count(), words.len()))
        .map(|(_, name, _)| name)
}

/// Query text under construction with its positional parameters.
#[derive(Default)]
pub(super) struct Sql {
    pub(super) text: String,
    pub(super) params: Vec<Value>,
}

impl Sql {
    fn new(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            params: Vec::new(),
        }
    }

    pub(super) fn push(&mut self, s: &str) {
        self.text.push_str(s);
    }

    /// Binds a value and returns its `?N` index.
    pub(super) fn bind(&mut self, v: impl Into<Value>) -> usize {
        self.params.push(v.into());
        self.params.len()
    }

    pub(super) fn date_and_meeting_filters(
        &mut self,
        since: Option<&DateTime<FixedOffset>>,
        until: Option<&DateTime<FixedOffset>>,
        meeting: Option<&MeetingId>,
    ) {
        if let Some(since) = since {
            let n = self.bind(super::schema::start_key(since));
            self.push(&format!(" AND m.started_unix >= ?{n}"));
        }
        if let Some(until) = until {
            let n = self.bind(super::schema::start_key(until));
            self.push(&format!(" AND m.started_unix < ?{n}"));
        }
        if let Some(id) = meeting {
            let n = self.bind(id.as_str().to_owned());
            self.push(&format!(" AND m.id = ?{n}"));
        }
    }

    /// Filters on meeting alias `m`, shared by metadata and transcript search.
    fn meeting_filters(&mut self, q: &SearchQuery, voices: &MeetingVoices) -> Result<()> {
        if let Some(tag) = &q.tag {
            let n = self.bind(fold(tag));
            self.push(&format!(
                " AND EXISTS (SELECT 1 FROM tags t WHERE t.meeting_id = m.id AND t.tag_fold = ?{n})"
            ));
        }
        if let Some(topic) = q.topic.as_deref().map(fold).filter(|t| !t.is_empty()) {
            let n = self.bind(topic);
            self.push(&format!(
                " AND EXISTS (SELECT 1 FROM topics t WHERE t.meeting_id = m.id
                      AND instr(t.topic_fold, ?{n}) > 0)"
            ));
        }
        self.date_and_meeting_filters(q.since.as_ref(), q.until.as_ref(), q.meeting.as_ref());
        if let Some(app) = &q.app {
            let n = self.bind(fold(app));
            self.push(&format!(" AND m.app_fold = ?{n}"));
        }
        if let Some(source) = &q.source {
            let n = self.bind(enum_str(source)?);
            self.push(&format!(" AND m.source = ?{n}"));
        }
        if let Some(needs_names) = q.needs_names {
            let yes = self.bind(i64::from(needs_names));
            let ids = self.bind(voices.actionable_ids.as_deref().unwrap_or("[]").to_owned());
            self.push(&format!(
                " AND (m.id IN (SELECT value FROM json_each(?{ids}))) = ?{yes}"
            ));
        }
        if let Some(summary) = q.has_summary {
            let n = self.bind(i64::from(summary));
            self.push(&format!(
                " AND (m.id IN (SELECT meeting_id FROM enrichments WHERE has_text(summary))) = ?{n}"
            ));
        }
        Ok(())
    }

    /// Bounds narrow the FTS scan only. Meetings can be out of order or
    /// interleaved, so [`Sql::meeting_filters`] still decides membership.
    fn transcript_match(&mut self, index: &Index, q: &SearchQuery, text: &str) -> Result<()> {
        let n = self.bind(text.to_owned());
        self.push(&format!(" AND utterances_fts MATCH ?{n}"));
        if let Some(id) = &q.meeting {
            let n = self.bind(id.as_str().to_owned());
            self.push(&format!(
                " AND utterances_fts.rowid BETWEEN
                      (SELECT min(id) FROM utterances WHERE meeting_id = ?{n})
                      AND (SELECT max(id) FROM utterances WHERE meeting_id = ?{n})"
            ));
        } else if let Some((first, last)) = index.transcript_bounds(q, text)? {
            if first > last {
                // An inverted rowid range alone can still run the FTS intersection.
                self.push(" AND 0");
                return Ok(());
            }
            let lo = self.bind(first);
            let hi = self.bind(last);
            self.push(&format!(
                " AND utterances_fts.rowid BETWEEN ?{lo} AND ?{hi}"
            ));
        }
        Ok(())
    }

    /// Filters on the named person of utterance or window alias `alias`.
    fn person_filter(&mut self, q: &SearchQuery, alias: &str) {
        if let Some(person) = &q.person {
            let n = self.bind(fold(person));
            self.push(&format!(
                " AND {alias}.person_id IN ({})",
                person_ids_sql(n)
            ));
        }
    }

    /// Filters meeting alias `m` on the person: named speakers,
    /// participants (linked person, name or e-mail) and people a line is
    /// attributed to.
    fn meeting_person_filter(&mut self, q: &SearchQuery) {
        if let Some(person) = &q.person {
            let n = self.bind(fold(person));
            let ids = person_ids_sql(n);
            self.push(&format!(
                " AND (m.id IN (SELECT meeting_id FROM person_meetings
                                WHERE relation IN ('participant', 'speaker', 'line')
                                  AND person_id IN ({ids}))
                       OR m.id IN (SELECT meeting_id FROM participants
                                   WHERE email_fold = ?{n} OR name_fold = ?{n}))"
            ));
        }
    }

    pub(super) fn limit(&mut self, limit: Option<usize>) {
        if let Some(limit) = limit {
            let n = self.bind(i64::try_from(limit).unwrap_or(i64::MAX));
            self.push(&format!(" LIMIT ?{n}"));
        }
    }
}

/// The query's FTS expression: `Ok(None)` without text, `Err(())` when the
/// text holds no searchable term (nothing can match).
fn text_match(q: &SearchQuery) -> std::result::Result<Option<String>, ()> {
    match q.text.as_deref() {
        None => Ok(None),
        Some(t) => typed_fts_query(t, q.prefix).map(Some).ok_or(()),
    }
}

pub(super) fn bad_row(what: &str, e: impl std::fmt::Display) -> Error {
    Error::Schema(format!("index row holds an invalid {what}: {e}"))
}

fn projection_from_json<T: DeserializeOwned>(json: &str) -> Result<T> {
    serde_json::from_str(json).map_err(|e| bad_row("Review evidence", e))
}

fn meeting_id(s: &str) -> Result<MeetingId> {
    MeetingId::parse(s).map_err(|e| bad_row("meeting ID", e))
}

fn person_id(s: Option<String>) -> Result<Option<PersonId>> {
    s.map(|s| PersonId::parse(&s).map_err(|e| bad_row("person ID", e)))
        .transpose()
}

fn speaker_id(s: &str) -> Result<SpeakerId> {
    SpeakerId::parse(s).map_err(|e| bad_row("speaker ID", e))
}

pub(super) fn timestamp(s: &str) -> Result<DateTime<FixedOffset>> {
    DateTime::parse_from_rfc3339(s).map_err(|e| bad_row("timestamp", e))
}

pub(super) fn parse_enum<T: DeserializeOwned>(s: String) -> Result<T> {
    serde_json::from_value(serde_json::Value::String(s)).map_err(|e| bad_row("value", e))
}

fn as_u32(n: i64) -> Result<u32> {
    u32::try_from(n).map_err(|e| bad_row("number", e))
}

/// A window's standing in the fused ranking.
#[derive(Clone, Copy, Debug, Default)]
struct Fused {
    score: f64,
    keyword_rank: Option<usize>,
    semantic_rank: Option<usize>,
    cosine: Option<f32>,
    /// Rowid of the best keyword utterance in this window, hydrated lazily
    /// only for rows actually returned on the requested page.
    keyword_uid: Option<i64>,
}

impl Fused {
    fn best_rank(&self) -> usize {
        self.keyword_rank
            .into_iter()
            .chain(self.semantic_rank)
            .min()
            .unwrap_or(usize::MAX)
    }
}

/// A window's place in the fused ranking: higher score first, then better
/// best rank, then windows with a keyword hit, then window ID (unique).
#[derive(Clone, Debug)]
struct FusedKey {
    score: f64,
    best_rank: usize,
    keyword: bool,
    window: String,
}

impl FusedKey {
    fn cmp_rank(&self, other: &Self) -> Ordering {
        other
            .score
            .total_cmp(&self.score)
            .then(self.best_rank.cmp(&other.best_rank))
            .then(other.keyword.cmp(&self.keyword))
            .then_with(|| self.window.cmp(&other.window))
    }

    fn page_key(&self) -> PageKey {
        PageKey::Window {
            score: self.score.to_bits(),
            best: u64::try_from(self.best_rank).unwrap_or(u64::MAX),
            keyword: self.keyword,
            window: self.window.clone(),
        }
    }
}

/// Cached semantic/hybrid window ranking bound to one index snapshot,
/// vector-cache revision, and query fingerprint, for paging through
/// [`Index::search_page_cached`] without re-scanning vectors on later pages.
#[derive(Clone, Debug)]
pub struct FusedRanking {
    index: IndexRevision,
    vectors: Option<IndexRevision>,
    query: String,
    ranked: Vec<(FusedKey, Fused)>,
}

impl FusedRanking {
    fn has_identity(snap: &PageSnapshot<'_>) -> bool {
        !snap.index.instance.is_empty()
            && snap.vectors.as_ref().is_none_or(|v| !v.instance.is_empty())
    }

    fn matches(&self, snap: &PageSnapshot<'_>) -> bool {
        Self::has_identity(snap)
            && self.index == *snap.index
            && self.vectors.as_ref() == snap.vectors
            && self.query == snap.query
    }
}

/// Reciprocal-rank fusion of the keyword leg (lightweight `(uid, window_id)`
/// pairs, best first) and the semantic leg (windows by cosine) at window
/// level, best first.
fn fuse(keyword: Vec<(i64, String)>, semantic: Vec<(String, f32)>) -> Vec<(FusedKey, Fused)> {
    let mut windows: HashMap<String, Fused> = HashMap::new();
    let mut rank = 0;
    for (uid, window) in keyword {
        let entry = windows.entry(window).or_default();
        if entry.keyword_rank.is_some() {
            continue; // a better segment of this window ranked already
        }
        rank += 1;
        entry.keyword_rank = Some(rank);
        entry.score += 1.0 / (RRF_K + rank as f64);
        entry.keyword_uid = Some(uid);
    }
    for (i, (window, cosine)) in semantic.into_iter().enumerate() {
        let entry = windows.entry(window).or_default();
        entry.semantic_rank = Some(i + 1);
        entry.score += 1.0 / (RRF_K + (i + 1) as f64);
        entry.cosine = Some(cosine);
    }
    let mut ranked: Vec<(FusedKey, Fused)> = windows
        .into_iter()
        .map(|(window, fused)| {
            let key = FusedKey {
                score: fused.score,
                best_rank: fused.best_rank(),
                keyword: fused.keyword_rank.is_some(),
                window,
            };
            (key, fused)
        })
        .collect();
    ranked.sort_by(|(a, _), (b, _)| a.cmp_rank(b));
    ranked
}

/// Feeds the filters of `q` to a page cursor's query fingerprint, as the
/// queries apply them: text as its FTS expression (`""` when it holds no
/// searchable term), names, tags, topics and apps folded, dates as instants.
fn fingerprint_filters(fp: &mut QueryFingerprint, q: &SearchQuery) -> Result<()> {
    let text = text_match(q).unwrap_or_else(|()| Some(String::new()));
    fp.text("text", text.as_deref());
    fp.text("person", q.person.as_deref().map(fold).as_deref());
    fp.text("tag", q.tag.as_deref().map(fold).as_deref());
    fp.text(
        "topic",
        q.topic
            .as_deref()
            .map(fold)
            .filter(|t| !t.is_empty())
            .as_deref(),
    );
    fp.date("since", q.since.as_ref());
    fp.date("until", q.until.as_ref());
    fp.text("meeting", q.meeting.as_ref().map(MeetingId::as_str));
    fp.text("app", q.app.as_deref().map(fold).as_deref());
    let source = q.source.as_ref().map(enum_str).transpose()?;
    fp.text("source", source.as_deref());
    fp.int("needs_names", q.needs_names.map(i64::from));
    fp.int("has_summary", q.has_summary.map(i64::from));
    Ok(())
}

impl Index {
    /// Old read-only databases and a re-upgrade can still have other
    /// audio indexed as a meeting. Resolve just those imports from disk.
    fn import_kind_fallback(&self) -> Result<Option<crate::Library>> {
        if self.version < super::schema::IMPORT_KIND_VERSION
            || super::schema::has_mark(&self.conn, super::schema::MEETINGS_BACKFILL)?
        {
            return crate::Library::open_existing(&self.lib_root).map(Some);
        }
        Ok(None)
    }

    /// The ten meetings with the most audio, largest first, of the folders in
    /// [`crate::fsutil::LibraryBreakdown::meeting_audio`]. A folder that isn't
    /// the home of an indexed meeting is passed over; no record is read. None
    /// without an index, or with one that is a link (`skip_link`, as for the
    /// breakdown): it could name the meetings of another library. Without
    /// folders the index is not opened.
    pub fn largest_meetings_at(
        root: &Path,
        folders: &[(PathBuf, u64)],
        skip_link: &dyn Fn(&fs::Metadata) -> bool,
    ) -> Result<Vec<MeetingAudioUse>> {
        if folders.is_empty() {
            return Ok(Vec::new());
        }
        for path in [root.join(crate::paths::INDEX_DIR), Self::path(root)] {
            match fs::symlink_metadata(&path) {
                Ok(meta) if skip_link(&meta) => return Ok(Vec::new()),
                Ok(_) => {}
                Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
                Err(e) => return Err(Error::io_at(&path, e)),
            }
        }
        Self::open_unmigrated(root)?.largest_meetings(folders)
    }

    pub(super) fn largest_meetings(
        &self,
        folders: &[(PathBuf, u64)],
    ) -> Result<Vec<MeetingAudioUse>> {
        let mut folders: Vec<_> = folders.iter().collect();
        folders.sort_by(|(a, a_bytes), (b, b_bytes)| b_bytes.cmp(a_bytes).then_with(|| a.cmp(b)));
        let mut stmt = self
            .conn
            .prepare("SELECT id, title, started_at FROM meetings WHERE dir = ?1")
            .map_err(db)?;
        let mut largest = Vec::new();
        for (dir, audio_bytes) in folders {
            let mut rows = stmt.query([super::slashed(dir)]).map_err(db)?;
            if let Some(row) = rows.next().map_err(db)? {
                largest.push(MeetingAudioUse {
                    id: meeting_id(&row.get::<_, String>(0).map_err(db)?)?,
                    title: row.get(1).map_err(db)?,
                    started_at: timestamp(&row.get::<_, String>(2).map_err(db)?)?,
                    audio_bytes: *audio_bytes,
                });
            }
            if largest.len() == 10 {
                break;
            }
        }
        Ok(largest)
    }

    /// Fetch picker labels in one pass, without building review evidence,
    /// looking up attendees or loading summaries for every meeting. `drafts`
    /// adds the drafts of recordings, which cannot have actions.
    pub fn action_meetings(&self, drafts: bool) -> Result<Vec<ActionMeeting>> {
        let mut stmt = self
            .conn
            .prepare(&format!(
                "SELECT id, title, started_at FROM {} WHERE ?1 OR processing_status != ?2
             ORDER BY started_unix DESC, id",
                self.dated_meetings()
            ))
            .map_err(db)?;
        let mut rows = stmt
            .query((drafts, enum_str(&ProcessingStatus::Provisional)?))
            .map_err(db)?;
        let mut choices = Vec::new();
        while let Some(row) = rows.next().map_err(db)? {
            choices.push(ActionMeeting {
                meeting_id: meeting_id(&row.get::<_, String>(0).map_err(db)?)?,
                title: row.get(1).map_err(db)?,
                started_at: timestamp(&row.get::<_, String>(2).map_err(db)?)?,
            });
        }
        Ok(choices)
    }

    /// Uses the Meetings filter's definition of a saved summary.
    pub fn count_meetings_without_summary(&self) -> Result<usize> {
        self.count_missing_summaries(None)
    }

    /// The same count within the Meetings filter's half-open local day.
    pub fn count_meetings_without_summary_between(
        &self,
        since: DateTime<FixedOffset>,
        until: DateTime<FixedOffset>,
    ) -> Result<usize> {
        self.count_missing_summaries(Some([since, until]))
    }

    fn count_missing_summaries(&self, dates: Option<[DateTime<FixedOffset>; 2]>) -> Result<usize> {
        let meetings = self.dated_meetings();
        let (range, bounds) = match dates {
            Some(times) => (
                "AND m.started_unix >= ?1 AND m.started_unix < ?2",
                times
                    .iter()
                    .map(super::schema::start_key)
                    .collect::<Vec<_>>(),
            ),
            None => ("", Vec::new()),
        };
        if let Some(lib) = self.import_kind_fallback()? {
            // Use the migration default for inaccessible imports. An
            // unrelated damaged file must not hide the rest of Actions.
            let lookup = lib.meeting_lookup_tolerant().ok();
            let mut query = self
                .conn
                .prepare(&format!(
                    "SELECT id,source FROM {meetings} m WHERE NOT {HAS_SUMMARY} {range}"
                ))
                .map_err(db)?;
            let mut rows = query.query(params_from_iter(&bounds)).map_err(db)?;
            let mut count = 0;
            while let Some(row) = rows.next().map_err(db)? {
                if row.get::<_, String>(1).map_err(db)? != "import" {
                    count += 1;
                    continue;
                }
                let id = MeetingId::parse(&row.get::<_, String>(0).map_err(db)?)?;
                let imported = lookup
                    .as_ref()
                    .and_then(|lookup| lookup.load_without_segments(&id).ok());
                if imported.is_none_or(|m| m.import_kind.is_meeting()) {
                    count += 1;
                }
            }
            return Ok(count);
        }
        self.conn
            .query_row(
                &format!("SELECT count(*) FROM {meetings} m WHERE m.import_kind='meeting' AND NOT {HAS_SUMMARY} {range}"),
                params_from_iter(&bounds),
                |r| r.get::<_, i64>(0),
            )
            .map(|n| n as usize)
            .map_err(db)
    }

    /// Searches utterances.
    ///
    /// - [`SearchMode::Keyword`]: utterances matching the text, best match
    ///   first (bm25, then newest meeting).
    /// - [`SearchMode::Semantic`]: windows closest to `query_vector` (cosine),
    ///   each returned as its longest segment; needs `query_vector`.
    /// - [`SearchMode::Hybrid`]: reciprocal-rank fusion (k = 60) of the keyword
    ///   ranking (segment hits mapped to their window, ranked by their best
    ///   segment) and the semantic ranking, at window level; each window is
    ///   returned as its best keyword segment, else its longest segment.
    ///   Without `query_vector` or the vector cache, only the keyword leg
    ///   counts.
    ///
    /// Filters apply to both legs. Without text, every mode lists utterances
    /// newest meeting first in transcript order.
    pub fn search(&self, q: &SearchQuery) -> Result<Vec<SearchHit>> {
        if q.mode != SearchMode::Keyword && q.text.is_some() && q.query_vector.is_some() {
            let _ = self.ensure_vectors();
        }
        self.read_snapshot_without_vectors(|| {
            let voices = MeetingVoices::read(self, q)?;
            let mut hits = self.search_in_snapshot(q, &voices)?;
            self.fill_search_details(hits.iter_mut(), &voices)?;
            Ok(hits)
        })
    }

    fn search_in_snapshot(
        &self,
        q: &SearchQuery,
        voices: &MeetingVoices,
    ) -> Result<Vec<SearchHit>> {
        if q.mode == SearchMode::Keyword || q.text.is_none() {
            let Ok(text) = text_match(q) else {
                return Ok(Vec::new());
            };
            return self.keyword_hits(q, text.as_deref(), q.limit, voices);
        }
        let fts_text = text_match(q).ok().flatten();
        let mut ranked = self.fused_ranking(q, fts_text.as_deref(), voices)?;
        if let Some(limit) = q.limit {
            ranked.truncate(limit);
        }
        let hits = self.fused_hits(q, fts_text.as_deref(), ranked)?;
        Ok(hits.into_iter().map(|(_, hit)| hit).collect())
    }

    /// One page of [`Index::search`]: the same rows in the same order (ties
    /// broken by utterance row, or by window ID in the fused ranking), read
    /// in one snapshot. Semantic and hybrid pages are also bound to the
    /// vector cache they ranked with. The query's `limit` must be unset.
    pub fn search_page(&self, q: &SearchQuery, page: &CursorRequest) -> Result<Page<SearchHit>> {
        self.search_page_cached(q, page, None).map(|(page, _)| page)
    }

    /// Like [`Index::search_page`], reusing `cached` when its index revision,
    /// vector-cache revision, and query fingerprint still match this snapshot.
    /// Returns a freshly computed [`FusedRanking`] whenever semantic or hybrid
    /// ranking ran and another page follows (`next_cursor.is_some()`), or
    /// `None` when `cached` was reused, the search was keyword-only, or the
    /// result ended on this page.
    pub fn search_page_cached(
        &self,
        q: &SearchQuery,
        page: &CursorRequest,
        cached: Option<&FusedRanking>,
    ) -> Result<(Page<SearchHit>, Option<FusedRanking>)> {
        unpaged_limit(q.limit)?;
        let fused = q.mode != SearchMode::Keyword && q.text.is_some();
        if fused && q.query_vector.is_some() {
            let _ = self.ensure_vectors();
        }
        self.read_snapshot_without_vectors(|| {
            let voices = MeetingVoices::read(self, q)?;
            let mut fresh_ranking = None;
            let page = self.read_page_with_snapshot(
                PageKind::Search,
                page,
                fused && q.query_vector.is_some(),
                |fp| {
                    fingerprint_filters(fp, q)?;
                    if let Some(ids) = &voices.actionable_ids {
                        fp.text("actionable_meetings", Some(ids));
                    }
                    if fused {
                        let mode = enum_str(&q.mode)?;
                        fp.text("mode", Some(mode.as_str()));
                        fp.text("model", q.query_vector.as_ref().map(|v| v.model.as_str()));
                        if let Some(v) = &q.query_vector {
                            fp.floats("vector", &v.vector);
                        }
                    }
                    Ok(())
                },
                |snap, after, take| {
                    let mut rows = if fused {
                        self.fused_page_rows(
                            q,
                            after,
                            take,
                            &voices,
                            snap,
                            cached,
                            &mut fresh_ranking,
                        )?
                    } else {
                        self.keyword_page_rows(q, after, take, &voices)?
                    };
                    self.fill_search_details(rows.iter_mut().map(|(hit, _)| hit), &voices)?;
                    Ok(rows)
                },
            )?;
            let ranking = page
                .next_cursor
                .is_some()
                .then_some(fresh_ranking)
                .flatten();
            Ok((page, ranking))
        })
    }

    fn fill_search_details<'a>(
        &self,
        hits: impl Iterator<Item = &'a mut SearchHit>,
        voices: &MeetingVoices,
    ) -> Result<()> {
        let mut hits: Vec<&mut SearchHit> = hits.collect();
        if hits.is_empty() {
            return Ok(());
        }
        let ids: Vec<&str> = hits.iter().map(|h| h.meeting_id.as_str()).collect();
        let ids_json = serde_json::to_string(&ids).map_err(|e| Error::Internal(e.to_string()))?;
        let details_by_meeting = self.batch_meeting_details(&ids_json, voices, false)?;
        for hit in &mut hits {
            let details = details_by_meeting
                .get(hit.meeting_id.as_str())
                .ok_or_else(|| {
                    Error::Internal(format!(
                        "index: meeting {} left its snapshot",
                        hit.meeting_id
                    ))
                })?;
            hit.apply_meeting_details(&details.row, details.status);
        }
        Ok(())
    }

    /// Up to `take` keyword (or, without text, listing) hits after `after`.
    /// With text, the matches' sort keys are ranked first and snippets are
    /// made only for the rows of the page.
    fn keyword_page_rows(
        &self,
        q: &SearchQuery,
        after: Option<&PageKey>,
        take: usize,
        voices: &MeetingVoices,
    ) -> Result<Vec<(SearchHit, PageKey)>> {
        let Ok(text) = text_match(q) else {
            return Ok(Vec::new());
        };
        let Some(text) = text else {
            // Drive transcript listings from `meetings_started`
            // (`started_unix DESC, id`) so SQLite stops after the requested
            // page instead of sorting every matching utterance. When a person
            // filter is supplied (without a single-meeting scope), run a tiny
            // index-only cardinality probe on `utterances_person`: speakers
            // with 257 utterances and more than this read takes win 100–500×
            // from meetings-first, while the others, who might never fill it,
            // stay on the utterances-first index plan.
            let drive_from_meetings = if q.person.is_none() {
                true
            } else if q.meeting.is_some() {
                false
            } else {
                self.person_utterances_at_least(q, take.clamp(256, MAX_PAGE_SIZE) + 1)?
            };
            let mut sql = Sql::new(hit_columns());
            if drive_from_meetings {
                // Else a source or app filter picks its own index, and every
                // line it leaves is sorted before the first is returned.
                let by_date = if q.meeting.is_none() && self.version >= INDEX_V18_VERSION {
                    "INDEXED BY meetings_started"
                } else {
                    ""
                };
                sql.push(&format!(
                    "u.text, m.started_unix, u.id FROM {} m {by_date} CROSS JOIN utterances u ON u.meeting_id = m.id{}",
                    self.dated_meetings(),
                    HIT_NAMES,
                ));
            } else {
                sql.push("u.text, m.started_unix, u.id FROM utterances u");
                sql.push(&hit_joins_ordered(
                    self.dated_meetings(),
                    q.meeting.is_none(),
                ));
            }
            sql.push(" WHERE 1 = 1");
            sql.person_filter(q, "u");
            if let Some(person) = &q.person
                && drive_from_meetings
            {
                // Skips the meetings they never spoke in, however old theirs
                // are. `= 1` keeps SQLite on the date-ordered scan.
                let n = sql.bind(fold(person));
                sql.push(&format!(
                    " AND (m.id IN (SELECT meeting_id FROM person_meetings
                           WHERE relation IN ('speaker', 'line') AND person_id IN ({}))) = 1",
                    person_ids_sql(n)
                ));
            }
            sql.meeting_filters(q, voices)?;
            match after {
                None => {}
                Some(PageKey::Utterance {
                    started,
                    meeting,
                    start,
                    segment,
                    row,
                }) => {
                    let condition = after_sql(
                        vec![
                            ("m.started_unix", Dir::Desc, Value::Text(started.clone())),
                            ("m.id", Dir::Asc, Value::Text(meeting.as_str().to_owned())),
                            ("u.start_s", Dir::Asc, real(*start)),
                            ("u.segment_id", Dir::Asc, Value::Integer(*segment)),
                            ("u.id", Dir::Asc, Value::Integer(*row)),
                        ],
                        |v| sql.bind(v),
                    );
                    sql.push(&format!(" AND {condition}"));
                }
                Some(_) => return Err(invalid_key()),
            }
            sql.push(" ORDER BY m.started_unix DESC, m.id, u.start_s, u.segment_id, u.id");
            sql.limit(Some(take));
            let rows: Vec<(RawHit, String, i64)> = {
                let mut stmt = self.conn.prepare(&sql.text).map_err(db)?;
                stmt.query_map(params_from_iter(sql.params.iter()), |r| {
                    Ok((raw_hit(r)?, r.get(11)?, r.get(12)?))
                })
                .map_err(db)?
                .collect::<rusqlite::Result<_>>()
                .map_err(db)?
            };
            return rows
                .into_iter()
                .map(|(raw, started, row)| {
                    let (hit, _) = to_hit(raw)?;
                    let key = PageKey::Utterance {
                        started,
                        meeting: hit.meeting_id.clone(),
                        start: hit.start.to_bits(),
                        segment: i64::from(hit.segment_id),
                        row,
                    };
                    Ok((hit, key))
                })
                .collect();
        };

        let sql = self.ranked_matches(q, &text, "", after, take, voices)?;
        type Key = (i64, f64, String, String, f64, i64);
        let keys: Vec<Key> = {
            let mut stmt = self.conn.prepare(&sql.text).map_err(db)?;
            stmt.query_map(params_from_iter(sql.params.iter()), |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            })
            .map_err(db)?
            .collect::<rusqlite::Result<_>>()
            .map_err(db)?
        };
        let uids: Vec<i64> = keys.iter().map(|key| key.0).collect();
        let mut hits = self.snippet_hits(&text, &uids)?;
        let mut out = Vec::with_capacity(keys.len());
        for (uid, score, started, mid, start, segment) in keys {
            let hit = hits.remove(&uid).ok_or_else(|| {
                Error::Internal("index: a ranked utterance left its snapshot".into())
            })?;
            let key = PageKey::RankedUtterance {
                score: score.to_bits(),
                started,
                meeting: meeting_id(&mid)?,
                start: start.to_bits(),
                segment,
                row: uid,
            };
            out.push((hit, key));
        }
        Ok(out)
    }

    /// Find a single rowid range in the ranking query's read snapshot.
    /// This keeps one BM25 ranking even when many meetings match.
    fn transcript_bounds(&self, q: &SearchQuery, text: &str) -> Result<Option<(i64, i64)>> {
        let scope = if q.since.is_some() || q.until.is_some() {
            if self.version < INDEX_V18_VERSION {
                return Ok(None);
            }
            let mut dates = Sql::new("SELECT m.id FROM meetings m WHERE 1 = 1");
            dates.date_and_meeting_filters(q.since.as_ref(), q.until.as_ref(), None);
            dates
        } else if let Some(tag) = &q.tag {
            let mut tags = Sql::new("SELECT meeting_id FROM tags WHERE tag_fold = ?1");
            tags.bind(fold(tag));
            tags
        } else {
            return Ok(None);
        };
        // Let SQLite decide whether to evaluate MATCH. A probe can force
        // parsing under LIMIT 0 or hide a malformed term in an empty scope.
        if q.limit == Some(0) || text.contains('\0') {
            return Ok(None);
        }
        // Only probe utterances for at most a quarter of the library, capped
        // at 128 meetings. Both sides stop early even for all-time searches.
        let broad = format!(
            "{} LIMIT 1 OFFSET (SELECT count(*) / 4 FROM (SELECT 1 FROM meetings LIMIT 512))",
            scope.text
        );
        if self
            .conn
            .prepare(&broad)
            .and_then(|mut s| s.exists(params_from_iter(&scope.params)))
            .map_err(db)?
        {
            return Ok(None);
        }
        // Avoid scanning up to 64K index entries for a rare match. Reuse
        // an empty intersection instead of computing it twice. Only skip
        // the probe when typing actually expands a prefix.
        if !(q.prefix && q.text.as_deref().is_some_and(open_word)) {
            let matches: i64 = self
                .conn
                .prepare_cached(
                    "SELECT count(*) FROM (
                         SELECT 1 FROM utterances_fts WHERE utterances_fts MATCH ?1 LIMIT 4097
                     )",
                )
                .and_then(|mut s| s.query_row([text], |r| r.get(0)))
                .map_err(db)?;
            if matches == 0 {
                return Ok(Some((1, 0)));
            }
            if matches <= 4096 {
                return Ok(None);
            }
        }
        // Scan only the covering utterances_meeting index. Discard partial
        // bounds for long transcripts. An empty scope gets an empty range.
        let sql = format!(
            "SELECT coalesce(min(id), 1), coalesce(max(id), 0) FROM (
                 SELECT id FROM utterances WHERE meeting_id IN ({}) LIMIT 65537
             ) HAVING count(*) <= 65536",
            scope.text
        );
        self.conn
            .query_row(&sql, params_from_iter(&scope.params), |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .optional()
            .map_err(db)
    }

    /// The best `take` matches of `text` after `after`, by score, then newest
    /// meeting first in transcript order: `uid`, `score`, `started`, `mid`,
    /// `st`, `seg` and the `extra` columns of line `u` and meeting `m`.
    ///
    /// Without a filter every match is scored first, and only those from the
    /// cursor's score to the last one taken (ties included) are joined to
    /// their line and meeting. With one the filters join every match anyway.
    fn ranked_matches(
        &self,
        q: &SearchQuery,
        text: &str,
        extra: &str,
        after: Option<&PageKey>,
        take: usize,
        voices: &MeetingVoices,
    ) -> Result<Sql> {
        let mut sql = Sql::default();
        sql.transcript_match(self, q, text)?;
        let unfiltered = sql.text.len();
        sql.person_filter(q, "u");
        sql.meeting_filters(q, voices)?;
        let filtered = sql.text.len() > unfiltered;
        let mut from = f64::NEG_INFINITY;
        let page = match after {
            None => None,
            Some(PageKey::RankedUtterance {
                score,
                started,
                meeting,
                start,
                segment,
                row,
            }) => {
                from = f64::from_bits(*score);
                Some(after_sql(
                    vec![
                        ("score", Dir::Asc, real(*score)),
                        ("started", Dir::Desc, Value::Text(started.clone())),
                        ("mid", Dir::Asc, Value::Text(meeting.as_str().to_owned())),
                        ("st", Dir::Asc, real(*start)),
                        ("seg", Dir::Asc, Value::Integer(*segment)),
                        ("uid", Dir::Asc, Value::Integer(*row)),
                    ],
                    |v| sql.bind(v),
                ))
            }
            Some(_) => return Err(invalid_key()),
        };
        let meetings = self.dated_meetings();
        let select = |score: &str| {
            format!(
                "SELECT u.id AS uid, {score} AS score, m.started_unix AS started, m.id AS mid,
                        u.start_s AS st, u.segment_id AS seg{extra}"
            )
        };
        let mut rows = if filtered {
            format!(
                "{} FROM utterances_fts
                 JOIN utterances u ON u.id = utterances_fts.rowid
                 JOIN {meetings} m ON m.id = u.meeting_id WHERE 1 = 1{}",
                select("bm25(utterances_fts)"),
                sql.text
            )
        } else {
            let from = sql.bind(from);
            let last = sql.bind(i64::try_from(take).unwrap_or(i64::MAX) - 1);
            format!(
                "WITH ranked AS MATERIALIZED (
                     SELECT rowid AS line, bm25(utterances_fts) AS score
                     FROM utterances_fts WHERE 1 = 1{})
                 {} FROM ranked CROSS JOIN utterances u ON u.id = line
                 JOIN {meetings} m ON m.id = u.meeting_id
                 WHERE ranked.score BETWEEN ?{from} AND ifnull(
                     (SELECT score FROM ranked WHERE score > ?{from}
                      ORDER BY score LIMIT 1 OFFSET ?{last}), 9e999)",
                sql.text,
                select("ranked.score")
            )
        };
        if let Some(page) = page {
            // Kept apart, so that the page compares plain `score` values.
            rows = format!("WITH hits AS MATERIALIZED ({rows}) SELECT * FROM hits WHERE {page}");
        }
        sql.text = rows + " ORDER BY score, started DESC, mid, st, seg, uid";
        sql.limit(Some(take));
        Ok(sql)
    }

    /// Returns `true` when at least `threshold` utterances match `q.person`,
    /// using a bounded index-only probe on `utterances_person` so broad person
    /// listings can drive from `meetings_started` without regressing sparse
    /// person lookups.
    fn person_utterances_at_least(&self, q: &SearchQuery, threshold: usize) -> Result<bool> {
        let mut probe = Sql::new("SELECT count(*) FROM (SELECT 1 FROM utterances u WHERE 1 = 1");
        probe.person_filter(q, "u");
        probe.limit(Some(threshold));
        probe.push(")");
        let count: i64 = self
            .conn
            .query_row(&probe.text, params_from_iter(probe.params.iter()), |r| {
                r.get(0)
            })
            .map_err(db)?;
        Ok(usize::try_from(count).unwrap_or(0) >= threshold)
    }

    /// Selects up to `limit` distinct meetings (excluding `exclude`) ordered by
    /// their highest-ranked matching transcript utterance, materializing ranking
    /// once in a single snapshot and building snippets/meeting metadata only for
    /// the winning rows.
    pub fn search_best_meeting_hits(
        &self,
        q: &SearchQuery,
        exclude: &HashSet<MeetingId>,
        limit: usize,
    ) -> Result<Vec<(MeetingHit, SearchHit)>> {
        if limit == 0 || q.text.is_none() {
            return Ok(Vec::new());
        }
        let fused = q.mode != SearchMode::Keyword && q.text.is_some();
        if fused && q.query_vector.is_some() {
            let _ = self.ensure_vectors();
        }
        let filters = SearchQuery {
            text: None,
            limit: None,
            ..q.clone()
        };
        self.read_snapshot_without_vectors(|| {
            let voices = MeetingVoices::read(self, q)?;
            let mut seen: HashSet<MeetingId> = exclude.clone();
            let mut hits: Vec<SearchHit> = Vec::with_capacity(limit.min(64));

            if fused {
                let fts_text = text_match(q).ok().flatten();
                let mut win_meeting_stmt = self
                    .conn
                    .prepare_cached("SELECT meeting_id FROM windows WHERE id = ?1")
                    .map_err(db)?;
                let mut best = Vec::new();
                for (key, item) in self.fused_ranking(q, fts_text.as_deref(), &voices)? {
                    if best.len() == limit {
                        break;
                    }
                    let Some(mid_str) = win_meeting_stmt
                        .query_row([&key.window], |r| r.get::<_, String>(0))
                        .optional()
                        .map_err(db)?
                    else {
                        continue;
                    };
                    if seen.insert(meeting_id(&mid_str)?) {
                        best.push((key, item));
                    }
                }
                let best = self.fused_hits(q, fts_text.as_deref(), best)?;
                hits.extend(best.into_iter().map(|(_, hit)| hit));
            } else {
                let Ok(Some(text)) = text_match(q) else {
                    return Ok(Vec::new());
                };
                let meetings = self.dated_meetings();
                let mut sql = Sql::new(format!(
                    "SELECT u.id, m.id
                     FROM utterances_fts
                     JOIN utterances u ON u.id = utterances_fts.rowid
                     JOIN {meetings} m ON m.id = u.meeting_id
                     WHERE 1 = 1",
                ));
                sql.transcript_match(self, q, &text)?;
                sql.person_filter(q, "u");
                sql.meeting_filters(q, &voices)?;
                sql.push(
                    " ORDER BY bm25(utterances_fts), m.started_unix DESC, m.id, u.start_s, u.segment_id, u.id",
                );
                let mut winning_uids: Vec<i64> = Vec::with_capacity(limit.min(64));
                {
                    let mut stmt = self.conn.prepare(&sql.text).map_err(db)?;
                    let mut rows = stmt
                        .query(params_from_iter(sql.params.iter()))
                        .map_err(db)?;
                    while let Some(row) = rows.next().map_err(db)? {
                        let mid_ref = row
                            .get_ref(1)
                            .map_err(db)?
                            .as_str()
                            .map_err(|e| bad_row("meeting ID", e))?;
                        let mid = meeting_id(mid_ref)?;
                        if seen.insert(mid) {
                            winning_uids.push(row.get(0).map_err(db)?);
                            if winning_uids.len() == limit {
                                break;
                            }
                        }
                    }
                }
                let mut found = self.snippet_hits(&text, &winning_uids)?;
                hits.extend(winning_uids.iter().filter_map(|uid| found.remove(uid)));
            }

            if hits.is_empty() {
                return Ok(Vec::new());
            }
            // Person filters can disagree between utterances and meetings. Old
            // or backfilling indexes can resolve import kinds outside SQLite.
            let defer_details = q.person.is_none()
                && self.version == super::INDEX_SCHEMA_VERSION
                && matches!(
                    super::schema::has_mark(&self.conn, super::schema::MEETINGS_BACKFILL),
                    Ok(false)
                );
            if !defer_details {
                self.fill_search_details(hits.iter_mut(), &voices)?;
            }
            let ids: Vec<MeetingId> = hits.iter().map(|h| h.meeting_id.clone()).collect();
            let ids_json = serde_json::to_string(&ids)
                .map_err(|e| Error::Internal(e.to_string()))?;
            let matched = self
                .search_meetings_in_snapshot(&filters, &voices, Some(ids_json))
                .map(|rows| {
                    rows.into_iter()
                        .map(|m| (m.meeting_id.clone(), m))
                        .collect::<HashMap<_, _>>()
                });
            let reuse_details = defer_details && matched.as_ref().is_ok_and(|rows| {
                hits.iter().all(|hit| rows.contains_key(&hit.meeting_id))
            });
            if defer_details && !reuse_details {
                // Preserve the original first error even for a missing winner.
                self.fill_search_details(hits.iter_mut(), &voices)?;
            }
            let mut matched = matched?;
            let mut out = Vec::with_capacity(hits.len());
            for mut hit in hits {
                if let Some(meeting) = matched.remove(&hit.meeting_id) {
                    if reuse_details {
                        hit.apply_meeting_details(&meeting.row, meeting.processing_status);
                    }
                    out.push((meeting, hit));
                }
            }
            Ok(out)
        })
    }

    /// Up to `take` hits of the fused (semantic or hybrid) ranking after
    /// `after`, reusing `cached` when it matches `snap` and writing any newly
    /// computed ranking to `fresh_out`.
    #[allow(clippy::too_many_arguments)]
    fn fused_page_rows(
        &self,
        q: &SearchQuery,
        after: Option<&PageKey>,
        take: usize,
        voices: &MeetingVoices,
        snap: &PageSnapshot<'_>,
        cached: Option<&FusedRanking>,
        fresh_out: &mut Option<FusedRanking>,
    ) -> Result<Vec<(SearchHit, PageKey)>> {
        let after = match after {
            None => None,
            Some(PageKey::Window {
                score,
                best,
                keyword,
                window,
            }) => Some(FusedKey {
                score: f64::from_bits(*score),
                best_rank: usize::try_from(*best).map_err(|_| invalid_key())?,
                keyword: *keyword,
                window: window.clone(),
            }),
            Some(_) => return Err(invalid_key()),
        };
        let slice_after = |ranked: &[(FusedKey, Fused)]| -> Vec<(FusedKey, Fused)> {
            let start = match &after {
                None => 0,
                Some(a) => ranked.partition_point(|(key, _)| key.cmp_rank(a) != Ordering::Greater),
            };
            ranked[start..].iter().take(take).cloned().collect()
        };
        let fts_text = text_match(q).ok().flatten();
        let rows = match cached {
            Some(hit) if hit.matches(snap) => slice_after(&hit.ranked),
            _ => {
                let ranked = self.fused_ranking(q, fts_text.as_deref(), voices)?;
                let rows = slice_after(&ranked);
                if FusedRanking::has_identity(snap) {
                    *fresh_out = Some(FusedRanking {
                        index: snap.index.clone(),
                        vectors: snap.vectors.cloned(),
                        query: snap.query.to_owned(),
                        ranked,
                    });
                }
                rows
            }
        };
        let hits = self.fused_hits(q, fts_text.as_deref(), rows)?;
        Ok(hits
            .into_iter()
            .map(|(key, hit)| (hit, key.page_key()))
            .collect())
    }

    /// Every window of the semantic or hybrid ranking, best first.
    fn fused_ranking(
        &self,
        q: &SearchQuery,
        fts_text: Option<&str>,
        voices: &MeetingVoices,
    ) -> Result<Vec<(FusedKey, Fused)>> {
        #[cfg(any(test, all(debug_assertions, feature = "test-no-fsync")))]
        FUSED_RANKING_CALLS.set(FUSED_RANKING_CALLS.get() + 1);
        let semantic = match (&q.query_vector, q.mode) {
            (Some(v), _) => self.semantic_windows(q, v, voices)?,
            (None, SearchMode::Semantic) => {
                return Err(Error::InvalidInput(
                    "semantic search needs the query's text embedding".into(),
                ));
            }
            (None, _) => Vec::new(),
        };
        let keyword = match (q.mode, fts_text) {
            (SearchMode::Hybrid, Some(text)) => {
                self.keyword_window_ids(q, text, KEYWORD_CANDIDATES, voices)?
            }
            _ => Vec::new(),
        };
        Ok(fuse(keyword, semantic))
    }

    /// Lightweight `(utterance_id, window_id)` ranking for the hybrid keyword
    /// leg, avoiding `snippet()` and 4-table JOINs for candidates discarded
    /// after reciprocal-rank fusion.
    fn keyword_window_ids(
        &self,
        q: &SearchQuery,
        text: &str,
        limit: usize,
        voices: &MeetingVoices,
    ) -> Result<Vec<(i64, String)>> {
        let sql = self.ranked_matches(q, text, ", u.window_id", None, limit, voices)?;
        let mut stmt = self.conn.prepare(&sql.text).map_err(db)?;
        stmt.query_map(params_from_iter(sql.params.iter()), |r| {
            Ok((r.get(0)?, r.get(6)?))
        })
        .map_err(db)?
        .collect::<rusqlite::Result<_>>()
        .map_err(db)
    }

    /// The utterance rows `uids` with their FTS snippets, by row. One scan of
    /// the match: a lookup per row would repeat a prefix match for each.
    fn snippet_hits(&self, text: &str, uids: &[i64]) -> Result<HashMap<i64, SearchHit>> {
        let (Some(first), Some(last)) = (uids.iter().min(), uids.iter().max()) else {
            return Ok(HashMap::new());
        };
        let mut stmt = self
            .conn
            .prepare_cached(&format!(
                "{}snippet(utterances_fts, 0, '{MARK_START}', '{MARK_END}', '{ELLIPSIS}', {SNIPPET_TOKENS}), u.id
                 FROM utterances_fts CROSS JOIN utterances u ON u.id = utterances_fts.rowid{}
                 WHERE utterances_fts MATCH ?1 AND utterances_fts.rowid BETWEEN ?2 AND ?3
                   AND +utterances_fts.rowid IN (SELECT value FROM json_each(?4))",
                hit_columns(),
                hit_joins("meetings"),
            ))
            .map_err(db)?;
        let ids = serde_json::to_string(uids).map_err(|e| Error::Internal(e.to_string()))?;
        stmt.query_map(params![text, first, last, ids], |r| {
            Ok((r.get(11)?, raw_hit(r)?))
        })
        .map_err(db)?
        .map(|row| {
            let (uid, raw) = row.map_err(db)?;
            Ok((uid, to_hit(raw)?.0))
        })
        .collect()
    }

    /// Keyword (or, without text, listing) hits.
    fn keyword_hits(
        &self,
        q: &SearchQuery,
        text: Option<&str>,
        limit: Option<usize>,
        voices: &MeetingVoices,
    ) -> Result<Vec<SearchHit>> {
        if let (None, Some(limit)) = (text, limit) {
            let rows = self.keyword_page_rows(q, None, limit, voices)?;
            return Ok(rows.into_iter().map(|(hit, _)| hit).collect());
        }
        // Defer snippet() and display-name joins until after bm25 ranking + LIMIT
        // when searching with text and a limit, matching `keyword_page_rows`.
        if let (Some(text), Some(limit)) = (text, limit) {
            let sql = self.ranked_matches(q, text, "", None, limit, voices)?;
            let ids: Vec<i64> = {
                let mut stmt = self.conn.prepare(&sql.text).map_err(db)?;
                stmt.query_map(params_from_iter(sql.params.iter()), |r| r.get(0))
                    .map_err(db)?
                    .collect::<rusqlite::Result<_>>()
                    .map_err(db)?
            };
            let mut hits = self.snippet_hits(text, &ids)?;
            return Ok(ids.iter().filter_map(|uid| hits.remove(uid)).collect());
        }

        let mut sql = Sql::new(hit_columns());
        if text.is_some() {
            sql.push(&format!(
                "snippet(utterances_fts, 0, '{MARK_START}', '{MARK_END}', '{ELLIPSIS}', {SNIPPET_TOKENS})
                 FROM utterances_fts JOIN utterances u ON u.id = utterances_fts.rowid"
            ));
            sql.push(&hit_joins(self.dated_meetings()));
        } else if q.person.is_none() {
            sql.push(&format!(
                "u.text FROM {} m CROSS JOIN utterances u ON u.meeting_id = m.id{}",
                self.dated_meetings(),
                HIT_NAMES,
            ));
        } else {
            sql.push("u.text FROM utterances u");
            sql.push(&hit_joins_ordered(
                self.dated_meetings(),
                q.meeting.is_none(),
            ));
        }
        sql.push(" WHERE 1 = 1");
        if let Some(text) = text {
            sql.transcript_match(self, q, text)?;
        }
        sql.person_filter(q, "u");
        sql.meeting_filters(q, voices)?;
        if text.is_some() {
            sql.push(" ORDER BY bm25(utterances_fts), m.started_unix DESC, m.id, u.start_s, u.segment_id, u.id");
        } else {
            sql.push(" ORDER BY m.started_unix DESC, m.id, u.start_s, u.segment_id, u.id");
        }

        let mut stmt = self.conn.prepare(&sql.text).map_err(db)?;
        let rows: Vec<RawHit> = stmt
            .query_map(params_from_iter(sql.params.iter()), raw_hit)
            .map_err(db)?
            .collect::<rusqlite::Result<_>>()
            .map_err(db)?;
        rows.into_iter()
            .map(|r| to_hit(r).map(|(h, _)| h))
            .collect()
    }

    /// Windows passing the filters whose cached vector for the query's model
    /// is closest to the query, best first, with their cosine similarity.
    /// Empty without the vector cache.
    fn semantic_windows(
        &self,
        q: &SearchQuery,
        v: &QueryVector,
        voices: &MeetingVoices,
    ) -> Result<Vec<(String, f32)>> {
        if !self.ensure_vectors() {
            return Ok(Vec::new());
        }
        let mut query = v.vector.clone();
        normalize(&mut query);
        if query.is_empty() || query.iter().any(|x| !x.is_finite()) {
            return Ok(Vec::new());
        }
        let meetings = self.dated_meetings();

        // Max-heap ordered worst-first so `peek()` is the lowest-ranked entry
        // currently in the top-K, avoiding allocating `window_id` for the ~99.9%
        // of rows that cannot enter the top `SEMANTIC_CANDIDATES`.
        struct WorstFirst {
            score: f32,
            id: String,
        }
        impl PartialEq for WorstFirst {
            fn eq(&self, other: &Self) -> bool {
                self.score.total_cmp(&other.score) == Ordering::Equal && self.id == other.id
            }
        }
        impl Eq for WorstFirst {}
        impl PartialOrd for WorstFirst {
            fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
                Some(self.cmp(other))
            }
        }
        impl Ord for WorstFirst {
            fn cmp(&self, other: &Self) -> Ordering {
                other
                    .score
                    .total_cmp(&self.score)
                    .then_with(|| self.id.cmp(&other.id))
            }
        }

        fn push_top_k(
            heap: &mut BinaryHeap<WorstFirst>,
            score: f32,
            row: &rusqlite::Row<'_>,
        ) -> Result<bool> {
            if heap.len() < SEMANTIC_CANDIDATES {
                heap.push(WorstFirst {
                    score,
                    id: row.get(0).map_err(db)?,
                });
                return Ok(true);
            }
            let worst = heap.peek().expect("full candidate heap");
            match score.total_cmp(&worst.score) {
                Ordering::Less => Ok(false),
                Ordering::Greater => {
                    let id: String = row.get(0).map_err(db)?;
                    heap.pop();
                    heap.push(WorstFirst { score, id });
                    Ok(true)
                }
                Ordering::Equal => {
                    let id_ref = row
                        .get_ref(0)
                        .map_err(db)?
                        .as_str()
                        .map_err(|e| bad_row("window ID", e))?;
                    if id_ref < worst.id.as_str() {
                        let id = id_ref.to_owned();
                        heap.pop();
                        heap.push(WorstFirst { score, id });
                    }
                    Ok(true)
                }
            }
        }

        let mut heap: BinaryHeap<WorstFirst> = BinaryHeap::with_capacity(SEMANTIC_CANDIDATES + 1);

        // When selective meeting or person filters are active, force SQLite
        // to prune meetings/windows BEFORE probing the large `vec.vectors` table.
        // Without filters, scan `vec.vectors` sequentially with zero SQLite JOINs
        // and only probe `windows` (via `windows_text`) for the ~K * ln(N/K)
        // vectors whose cosine score can enter the top-K heap.
        let has_meeting_filter = q.since.is_some()
            || q.until.is_some()
            || q.meeting.is_some()
            || q.tag.is_some()
            || q.topic.is_some()
            || q.app.is_some()
            || q.source.is_some()
            || q.needs_names.is_some()
            || q.has_summary.is_some();

        let query_dim = i64::try_from(query.len()).unwrap_or(i64::MAX);

        if !has_meeting_filter && q.person.is_none() {
            let mut vec_stmt = self
                .conn
                .prepare(
                    "SELECT text_sha256, vector FROM vec.vectors WHERE model = ?1 AND dim = ?2",
                )
                .map_err(db)?;
            let mut win_stmt = self
                .conn
                .prepare(&format!(
                    "SELECT w.id FROM windows w
                     JOIN {meetings} m ON m.id = w.meeting_id
                     WHERE w.text_sha256 = ?1"
                ))
                .map_err(db)?;
            let mut rows = vec_stmt
                .query(params![v.model.as_str(), query_dim])
                .map_err(db)?;
            while let Some(row) = rows.next().map_err(db)? {
                let blob = row
                    .get_ref(1)
                    .map_err(db)?
                    .as_blob()
                    .map_err(|e| bad_row("vector", e))?;
                let Some(score) = dot_blob(blob, &query) else {
                    continue;
                };
                if heap.len() == SEMANTIC_CANDIDATES
                    && heap
                        .peek()
                        .is_some_and(|w| score.total_cmp(&w.score) == Ordering::Less)
                {
                    continue;
                }
                let hash = row
                    .get_ref(0)
                    .map_err(db)?
                    .as_str()
                    .map_err(|e| bad_row("text_sha256", e))?;
                let mut win_rows = win_stmt.query([hash]).map_err(db)?;
                while let Some(wrow) = win_rows.next().map_err(db)? {
                    if !push_top_k(&mut heap, score, wrow)? {
                        break;
                    }
                }
            }
        } else {
            let from = if q.person.is_some() && q.meeting.is_none() {
                // Drive from `windows_person` when filtering by person without
                // a specific meeting ID so broad meeting filters (e.g. `source`)
                // do not force a scan over every meeting in the library.
                format!("windows w CROSS JOIN {meetings} m ON m.id = w.meeting_id")
            } else {
                // Prune meetings/windows first and sort candidates by text_sha256
                // so probes into the large `vec.vectors(model, text_sha256)` B-tree
                // sweep monotonically instead of seeking randomly across pages.
                format!("{meetings} m CROSS JOIN windows w ON w.meeting_id = m.id")
            };
            let sql = {
                let mut s = Sql::new(format!(
                    "WITH cand AS MATERIALIZED (
                         SELECT w.id, w.text_sha256 FROM {from}
                         WHERE 1 = 1"
                ));
                s.bind(v.model.clone());
                let dim_param = s.bind(query_dim);
                s.person_filter(q, "w");
                s.meeting_filters(q, voices)?;
                s.push(&format!(
                    " ORDER BY w.text_sha256
                     )
                     SELECT c.id, c.text_sha256, v.vector FROM cand c
                     CROSS JOIN vec.vectors v
                       ON v.model = ?1 AND v.text_sha256 = c.text_sha256 AND v.dim = ?{dim_param}"
                ));
                s
            };

            let mut stmt = self.conn.prepare(&sql.text).map_err(db)?;
            let mut rows = stmt
                .query(params_from_iter(sql.params.iter()))
                .map_err(db)?;
            // `cand` is ordered by `text_sha256`, so consecutive rows sharing the
            // same text hash reuse the last dot product instead of rescanning the blob.
            let mut last_hash = String::new();
            let mut last_score: Option<f32> = None;
            while let Some(row) = rows.next().map_err(db)? {
                let hash = row
                    .get_ref(1)
                    .map_err(db)?
                    .as_str()
                    .map_err(|e| bad_row("text_sha256", e))?;
                if last_hash.is_empty() || hash != last_hash {
                    let blob = row
                        .get_ref(2)
                        .map_err(db)?
                        .as_blob()
                        .map_err(|e| bad_row("vector", e))?;
                    last_hash.clear();
                    last_hash.push_str(hash);
                    last_score = dot_blob(blob, &query);
                }
                let Some(score) = last_score else {
                    continue;
                };
                push_top_k(&mut heap, score, row)?;
            }
        }
        let mut scored: Vec<(String, f32)> = heap.into_iter().map(|w| (w.id, w.score)).collect();
        scored.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        Ok(scored)
    }

    /// The hits fused windows are shown as, in order: the best keyword segment,
    /// else the longest; scored by cosine (semantic) or fused RRF score.
    fn fused_hits(
        &self,
        q: &SearchQuery,
        fts_text: Option<&str>,
        ranked: Vec<(FusedKey, Fused)>,
    ) -> Result<Vec<(FusedKey, SearchHit)>> {
        let uids: Vec<i64> = ranked.iter().filter_map(|(_, f)| f.keyword_uid).collect();
        let mut keyword = match fts_text {
            Some(text) => self.snippet_hits(text, &uids)?,
            None => HashMap::new(),
        };
        let mut out = Vec::with_capacity(ranked.len());
        for (key, fused) in ranked {
            let hit = match (fused.keyword_uid, fts_text) {
                (Some(uid), Some(_)) => keyword.remove(&uid),
                _ => self.longest_segment(&key.window)?,
            };
            if let Some(mut hit) = hit {
                hit.score = Some(match q.mode {
                    SearchMode::Semantic => f64::from(fused.cosine.unwrap_or_default()),
                    _ => fused.score,
                });
                out.push((key, hit));
            }
        }
        Ok(out)
    }

    /// The window's longest segment (its whole text as the snippet), one of
    /// its person's when it has one.
    pub(super) fn longest_segment(&self, window: &str) -> Result<Option<SearchHit>> {
        let sql = format!(
            "{}u.text FROM windows w CROSS JOIN utterances u{}
             WHERE w.id = ?1 AND {WINDOW_LINES}
             ORDER BY u.person_id IS NOT w.person_id, (u.end_s - u.start_s) DESC,
                      u.start_s, u.segment_id
             LIMIT 1",
            hit_columns(),
            hit_joins("meetings"),
        );
        let mut stmt = self.conn.prepare_cached(&sql).map_err(db)?;
        let raw = stmt.query_row([window], raw_hit).optional().map_err(db)?;
        raw.map(|r| to_hit(r).map(|(h, _)| h)).transpose()
    }

    /// Whether the attached vector cache holds any vector of `model`.
    pub fn has_vectors(&self, model: &str) -> Result<bool> {
        if !self.ensure_vectors() {
            return Ok(false);
        }
        self.conn
            .prepare("SELECT 1 FROM vec.vectors WHERE model = ?1 LIMIT 1")
            .and_then(|mut s| s.exists([model]))
            .map_err(db)
    }

    /// The meeting's indexed window-hash revision, `None` when not indexed.
    pub fn window_revision(&self, id: &MeetingId) -> Result<Option<String>> {
        self.conn
            .query_row(
                "SELECT window_revision FROM meetings WHERE id = ?1",
                [id.as_str()],
                |r| r.get(0),
            )
            .optional()
            .map_err(db)
    }

    /// Whether `windows_text` and `vec.vectors_text` both exist so a full-library
    /// missing-hash diff can run as an ordered covering-index `MERGE (EXCEPT)`.
    fn can_ordered_vector_diff(&self, has_vectors: bool, meeting: Option<&MeetingId>) -> bool {
        meeting.is_none()
            && has_vectors
            && (|| -> rusqlite::Result<bool> {
                let has_win: bool = self.conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM main.sqlite_master WHERE type = 'index' AND name = 'windows_text')",
                    [],
                    |r| r.get(0),
                )?;
                let has_vec: bool = self.conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM vec.sqlite_master WHERE type = 'index' AND name = 'vectors_text')",
                    [],
                    |r| r.get(0),
                )?;
                Ok(has_win && has_vec)
            })()
            .unwrap_or(false)
    }

    /// Compact references to non-empty windows (of one meeting, or all) without
    /// a vector for `model` in the attached cache, ordered by `(meeting_id,
    /// window_id)` without joining `utterances`. Duplicate `text_sha256` entries
    /// are preserved so callers can fall back to the next valid window if an
    /// earlier window is malformed or concurrently modified.
    pub fn pending_window_refs(
        &self,
        model: &str,
        meeting: Option<&MeetingId>,
    ) -> Result<Vec<PendingWindowRef>> {
        let has_vectors = self.ensure_vectors();
        let sql = if self.can_ordered_vector_diff(has_vectors, meeting) {
            let mut sql = Sql::new(
                "WITH missing AS MATERIALIZED (
                     SELECT text_sha256
                     FROM windows INDEXED BY windows_text
                     WHERE text_sha256 <> ",
            );
            let empty = sql.bind(sha256_hex(b""));
            let m = sql.bind(model.to_owned());
            sql.push(&format!(
                "?{empty}
                     EXCEPT
                     SELECT text_sha256
                     FROM vec.vectors INDEXED BY vectors_text
                     WHERE model = ?{m}
                     ORDER BY 1
                 )
                 SELECT w.meeting_id, w.id, w.text_sha256
                 FROM missing x
                 CROSS JOIN windows w ON w.text_sha256 = x.text_sha256
                 ORDER BY w.meeting_id, w.id"
            ));
            sql
        } else {
            let mut sql = Sql::new("SELECT w.meeting_id, w.id, w.text_sha256 FROM windows w");
            let empty = sql.bind(sha256_hex(b""));
            sql.push(&format!(" WHERE w.text_sha256 <> ?{empty}"));
            if let Some(id) = meeting {
                let n = sql.bind(id.as_str().to_owned());
                sql.push(&format!(" AND w.meeting_id = ?{n}"));
            }
            if has_vectors {
                let n = sql.bind(model.to_owned());
                sql.push(&format!(
                    " AND NOT EXISTS (SELECT 1 FROM vec.vectors v
                                      WHERE v.model = ?{n} AND v.text_sha256 = w.text_sha256)"
                ));
            }
            sql.push(" ORDER BY w.meeting_id, w.id");
            sql
        };

        let mut stmt = self.conn.prepare(&sql.text).map_err(db)?;
        let mut rows = stmt
            .query(params_from_iter(sql.params.iter()))
            .map_err(db)?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().map_err(db)? {
            let mid_ref = row
                .get_ref(0)
                .map_err(db)?
                .as_str()
                .map_err(|e| bad_row("meeting ID", e))?;
            out.push(PendingWindowRef {
                meeting_id: meeting_id(mid_ref)?,
                window_id: row.get(1).map_err(db)?,
                text_sha256: row.get(2).map_err(db)?,
            });
        }
        Ok(out)
    }

    /// Reconstructs one window's text from its utterances via `utterances_meeting`
    /// (`WINDOW_LINES`) and checks it against `expected_sha256`. Returns `None`
    /// when the window is absent, empty, or no longer matches `expected_sha256`.
    pub fn load_window_text(
        &self,
        window_id: &str,
        expected_sha256: &str,
    ) -> Result<Option<String>> {
        let mut stmt = self
            .conn
            .prepare_cached(&format!(
                "SELECT u.text
                 FROM windows w
                 CROSS JOIN utterances u ON {WINDOW_LINES}
                 WHERE w.id = ?1
                 ORDER BY u.start_s, u.segment_id"
            ))
            .map_err(db)?;
        let texts: Vec<String> = stmt
            .query_map([window_id], |r| r.get(0))
            .map_err(db)?
            .collect::<rusqlite::Result<_>>()
            .map_err(db)?;
        let text = window_text(texts.iter().map(String::as_str));
        if text.is_empty() || sha256_hex(text.as_bytes()) != expected_sha256 {
            return Ok(None);
        }
        Ok(Some(text))
    }

    /// Distinct non-empty window texts (of one meeting, or all) without a
    /// vector for `model` in the attached cache; every text when the cache
    /// is not attached. Delegates to [`Self::pending_window_refs`] and
    /// [`Self::load_window_text`] inside one snapshot.
    #[cfg(any(test, feature = "test-support"))]
    pub fn pending_windows(
        &self,
        model: &str,
        meeting: Option<&MeetingId>,
    ) -> Result<Vec<PendingWindow>> {
        self.read_snapshot(|| {
            let refs = self.pending_window_refs(model, meeting)?;
            let mut seen = HashSet::new();
            let mut out = Vec::new();
            for r in refs {
                if seen.contains(&r.text_sha256) {
                    continue;
                }
                if let Some(text) = self.load_window_text(&r.window_id, &r.text_sha256)? {
                    seen.insert(r.text_sha256.clone());
                    out.push(PendingWindow {
                        meeting_id: r.meeting_id,
                        text_sha256: r.text_sha256,
                        text,
                    });
                }
            }
            Ok(out)
        })
    }

    /// Distinct non-empty meeting apps, sorted case-insensitively.
    pub fn meeting_apps(&self) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT min(app) FROM meetings
                 WHERE app IS NOT NULL AND trim(app) <> ''
                 GROUP BY app_fold ORDER BY app_fold",
            )
            .map_err(db)?;
        stmt.query_map([], |r| r.get(0))
            .map_err(db)?
            .collect::<rusqlite::Result<_>>()
            .map_err(db)
    }

    /// Tags in use and the number of meetings carrying each tag.
    pub fn meeting_tags(&self) -> Result<Vec<(String, u32)>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT min(tag), count(DISTINCT meeting_id) FROM tags
             GROUP BY tag_fold ORDER BY tag_fold",
            )
            .map_err(db)?;
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(db)?
            .collect::<rusqlite::Result<_>>()
            .map_err(db)
    }

    /// Searches the name, aliases, emails, company and role of indexed people
    /// by whole folded words, the [`open_word`] as the start of one.
    /// Each folded word must appear in at least one field. Returns only display fields.
    pub fn search_people_page(
        &self,
        text: &str,
        page_size: usize,
        after: Option<&CatalogCursor>,
    ) -> Result<CatalogPage<PersonSearchHit>> {
        let terms = self.catalog_words(text)?;
        self.catalog_page(terms, page_size, after, |terms, after, take| {
            let (name, id) = match after {
                Some(CatalogKey::Person(name, id)) => (name.as_str(), id.as_str()),
                Some(_) => return Err(invalid_key()),
                None => ("", ""),
            };
            let crm_match = if self.version >= PERSON_CRM_VERSION {
                "AND (p.company IS NULL OR NOT search_has_word(p.company, term.value))
                 AND (p.role IS NULL OR NOT search_has_word(p.role, term.value))"
            } else {
                ""
            };
            let mut stmt = self
                .conn
                .prepare(&format!(
                    "SELECT p.name_fold, p.id, p.name, p.is_self, p.hue
                 FROM people p
                 WHERE p.name_fold >= ?2 AND (p.name_fold, p.id) > (?2, ?3)
                   AND NOT EXISTS (
                       SELECT 1 FROM json_each(?1) term
                       WHERE NOT search_has_word(p.name, term.value)
                         AND NOT EXISTS (SELECT 1 FROM person_aliases a
                             WHERE a.person_id = p.id AND search_has_word(a.alias, term.value))
                         AND NOT EXISTS (SELECT 1 FROM person_emails e
                             WHERE e.person_id = p.id AND search_has_word(e.email, term.value))
                         {crm_match}
                   )
                 ORDER BY p.name_fold, p.id LIMIT ?4",
                ))
                .map_err(db)?;
            stmt.query(params![terms, name, id, take])
                .map_err(db)?
                .mapped(|row| {
                    Ok((
                        row.get(0)?,
                        row.get::<_, String>(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                })
                .map(|row| {
                    let (key, id, name, is_self, hue) = row.map_err(db)?;
                    let id = PersonId::parse(&id).map_err(|error| bad_row("person ID", error))?;
                    let hit = PersonSearchHit {
                        name,
                        is_self,
                        hue: person_hue(&id, hue),
                        id: id.clone(),
                    };
                    Ok((hit, CatalogKey::Person(key, id)))
                })
                .collect()
        })
    }

    /// Searches distinct tags the way [`Index::search_people_page`] does, with
    /// their meeting counts.
    pub fn search_tags_page(
        &self,
        text: &str,
        page_size: usize,
        after: Option<&CatalogCursor>,
    ) -> Result<CatalogPage<(String, u32)>> {
        let terms = self.catalog_words(text)?;
        self.catalog_page(terms, page_size, after, |terms, after, take| {
            let key = match after {
                Some(CatalogKey::Tag(key)) => key.as_str(),
                Some(_) => return Err(invalid_key()),
                None => "",
            };
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT tag_fold, min(tag) AS label, count(DISTINCT meeting_id)
                 FROM tags WHERE tag_fold > ?2
                 GROUP BY tag_fold
                 HAVING NOT EXISTS (
                     SELECT 1 FROM json_each(?1) term WHERE NOT search_has_word(label, term.value)
                 )
                 ORDER BY tag_fold LIMIT ?3",
                )
                .map_err(db)?;
            stmt.query_map(params![terms, key, take], |row| {
                Ok(((row.get(1)?, row.get(2)?), CatalogKey::Tag(row.get(0)?)))
            })
            .map_err(db)?
            .collect::<rusqlite::Result<_>>()
            .map_err(db)
        })
    }

    fn catalog_words(&self, text: &str) -> Result<String> {
        let folded = fold_search_text(text);
        let mut words: Vec<_> = search_words(&folded).map(str::to_owned).collect();
        if words.is_empty() {
            return Ok(String::new());
        }
        if open_word(text)
            && let Some(last) = words.last_mut()
        {
            // No word holds `*`, so it can mark the one that may go on.
            last.push('*');
        }
        let terms: BTreeSet<_> = words.into_iter().collect();
        self.conn
            .create_scalar_function(
                "search_has_word",
                2,
                FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
                |args| {
                    let field = fold_search_text(args.get_raw(0).as_str()?);
                    let term = args.get_raw(1).as_str()?;
                    Ok(match term.strip_suffix('*') {
                        Some(open) => search_words(&field).any(|word| word.starts_with(open)),
                        None => search_words(&field).any(|word| word == term),
                    })
                },
            )
            .map_err(db)?;
        serde_json::to_string(&terms)
            .map_err(|error| Error::Internal(format!("search terms: {error}")))
    }

    /// Bind the cursor to the expression used for ranking: folded words for
    /// people and tags, the full FTS query for generated text.
    pub(super) fn catalog_page<T>(
        &self,
        terms: String,
        page_size: usize,
        after: Option<&CatalogCursor>,
        rows: impl FnOnce(&str, Option<&CatalogKey>, i64) -> Result<Vec<(T, CatalogKey)>>,
    ) -> Result<CatalogPage<T>> {
        if !(1..=MAX_PAGE_SIZE).contains(&page_size) {
            return Err(Error::InvalidInput(format!(
                "page size must be 1 to {MAX_PAGE_SIZE}, not {page_size}"
            )));
        }
        self.read_snapshot_without_vectors(|| {
            let revision = self.read_revision()?;
            if let Some(after) = after {
                if after.revision != revision {
                    return Err(Error::Service {
                        code: CURSOR_STALE,
                        message: "the search index changed since this catalog page was read".into(),
                    });
                }
                if after.terms != terms {
                    return Err(Error::Service {
                        code: CURSOR_MISMATCH,
                        message: "this catalog cursor belongs to another query".into(),
                    });
                }
            }
            let mut rows = if terms.is_empty() {
                Vec::new()
            } else {
                rows(&terms, after.map(|after| &after.key), page_size as i64 + 1)?
            };
            let next_cursor = if rows.len() > page_size {
                rows.truncate(page_size);
                rows.last().map(|(_, key)| CatalogCursor {
                    revision,
                    terms,
                    key: key.clone(),
                })
            } else {
                None
            };
            Ok(CatalogPage {
                items: rows.into_iter().map(|(item, _)| item).collect(),
                next_cursor,
            })
        })
    }

    /// Total indexed meetings, matching an unfiltered [`Index::search_meetings_page`].
    pub fn meeting_count(&self) -> Result<usize> {
        self.read_snapshot_without_vectors(|| {
            let count: i64 = self
                .conn
                .query_row("SELECT COUNT(*) FROM meetings", [], |r| r.get(0))
                .map_err(db)?;
            usize::try_from(count).map_err(|_| Error::Schema("negative meeting count".into()))
        })
    }

    /// Meetings whose title, tags or participants match the text, with the
    /// same filters as [`Index::search`]. The person filter matches named
    /// speakers, participants (linked person, name or e-mail) and people a
    /// line is attributed to.
    pub fn search_meetings(&self, q: &SearchQuery) -> Result<Vec<MeetingHit>> {
        self.read_snapshot_without_vectors(|| {
            let voices = MeetingVoices::read(self, q)?;
            self.search_meetings_in_snapshot(q, &voices, None)
        })
    }

    /// Resolve a page of transcript matches with a single voice projection and
    /// one set of detail statements. Callers restore transcript rank by ID.
    pub fn search_meetings_by_ids(
        &self,
        q: &SearchQuery,
        ids: &[MeetingId],
    ) -> Result<Vec<MeetingHit>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let ids = serde_json::to_string(ids).map_err(|e| Error::Internal(e.to_string()))?;
        self.read_snapshot_without_vectors(|| {
            let voices = MeetingVoices::read(self, q)?;
            self.search_meetings_in_snapshot(q, &voices, Some(ids))
        })
    }

    fn search_meetings_in_snapshot(
        &self,
        q: &SearchQuery,
        voices: &MeetingVoices,
        ids: Option<String>,
    ) -> Result<Vec<MeetingHit>> {
        let Ok(text) = text_match(q) else {
            return Ok(Vec::new());
        };
        let meetings = self.dated_meetings();
        let mut sql = Sql::new(format!("SELECT {MEETING_COLUMNS}, "));
        if text.is_some() {
            sql.push(&format!(
                "snippet(meetings_fts, -1, '{MARK_START}', '{MARK_END}', '{ELLIPSIS}', {SNIPPET_TOKENS}), {MATCH_COLUMN}, {MATCHED_PEOPLE}
                 FROM meetings_fts JOIN {meetings} m ON m.id = meetings_fts.meeting_id"
            ));
        } else {
            sql.push(&format!("NULL, NULL, NULL FROM {meetings} m"));
        }
        sql.push(" WHERE 1 = 1");
        if let Some(text) = &text {
            let n = sql.bind(text.clone());
            sql.push(&format!(" AND meetings_fts MATCH ?{n}"));
        }
        if let Some(ids) = ids {
            let param = sql.bind(ids);
            sql.push(&format!(
                " AND m.id IN (SELECT value FROM json_each(?{param}))"
            ));
        }
        sql.meeting_person_filter(q);
        sql.meeting_filters(q, voices)?;
        if text.is_some() {
            sql.push(" ORDER BY bm25(meetings_fts), m.started_unix DESC, m.id, meetings_fts.rowid");
        } else {
            sql.push(q.meeting_order.date_order());
        }
        sql.limit(q.limit);

        let rows: Vec<MeetingRaw> = {
            let mut stmt = self.conn.prepare(&sql.text).map_err(db)?;
            stmt.query_map(params_from_iter(sql.params.iter()), meeting_raw)
                .map_err(db)?
                .collect::<rusqlite::Result<_>>()
                .map_err(db)?
        };
        self.hydrate_meeting_hits(q, rows, voices)
    }

    /// One page of [`Index::search_meetings`]: the same meetings in the same
    /// order (ties broken by full-text row), read in one snapshot. The
    /// query's `limit` must be unset; `mode` and `query_vector` are ignored
    /// as there.
    pub fn search_meetings_page(
        &self,
        q: &SearchQuery,
        page: &CursorRequest,
    ) -> Result<Page<MeetingHit>> {
        self.meeting_page_reader(q)(page)
    }

    /// Reuse naming evidence only during a single multi-page read. Each
    /// page still validates its cursor against the current index snapshot.
    pub fn meeting_page_reader<'a>(
        &'a self,
        q: &'a SearchQuery,
    ) -> impl FnMut(&CursorRequest) -> Result<Page<MeetingHit>> + 'a {
        let mut cached: Option<(IndexRevision, MeetingVoices)> = None;
        move |page| {
            unpaged_limit(q.limit)?;
            self.read_snapshot_without_vectors(|| {
                let revision = self.read_revision()?;
                let voices = match &mut cached {
                    Some((previous, voices)) if *previous == revision => &*voices,
                    _ => &cached.insert((revision, MeetingVoices::read(self, q)?)).1,
                };
                self.read_page_with_snapshot(
                    PageKind::Meetings,
                    page,
                    false,
                    |fp| {
                        if q.text.is_none() && q.meeting_order == MeetingOrder::Oldest {
                            fp.text("order", Some("oldest"));
                        }
                        if let Some(ids) = &voices.actionable_ids {
                            fp.text("actionable_meetings", Some(ids));
                        }
                        fingerprint_filters(fp, q)
                    },
                    |_, after, take| self.meeting_page_rows(q, after, take, voices),
                )
            })
        }
    }

    /// Up to `take` meetings after `after`. With text, the matches' sort
    /// keys are ranked first and snippets are made only for the page.
    fn meeting_page_rows(
        &self,
        q: &SearchQuery,
        after: Option<&PageKey>,
        take: usize,
        voices: &MeetingVoices,
    ) -> Result<Vec<(MeetingHit, PageKey)>> {
        let Ok(text) = text_match(q) else {
            return Ok(Vec::new());
        };
        let meetings = self.dated_meetings();
        let Some(text) = text else {
            let mut sql = Sql::new(format!(
                "SELECT {MEETING_COLUMNS}, NULL, NULL, NULL, m.started_unix FROM {meetings} m WHERE 1 = 1",
            ));
            sql.meeting_person_filter(q);
            sql.meeting_filters(q, voices)?;
            match after {
                None => {}
                Some(PageKey::Meeting { started, id }) => {
                    let condition = after_sql(
                        vec![
                            (
                                "m.started_unix",
                                q.meeting_order.date_direction(),
                                Value::Text(started.clone()),
                            ),
                            ("m.id", Dir::Asc, Value::Text(id.as_str().to_owned())),
                        ],
                        |v| sql.bind(v),
                    );
                    sql.push(&format!(" AND {condition}"));
                }
                Some(_) => return Err(invalid_key()),
            }
            sql.push(q.meeting_order.date_order());
            sql.limit(Some(take));
            let mut raw_rows = Vec::new();
            let mut started_keys = Vec::new();
            {
                let mut stmt = self.conn.prepare(&sql.text).map_err(db)?;
                let mut rows = stmt
                    .query(params_from_iter(sql.params.iter()))
                    .map_err(db)?;
                while let Some(r) = rows.next().map_err(db)? {
                    raw_rows.push(meeting_raw(r).map_err(db)?);
                    started_keys.push(r.get::<_, String>(10).map_err(db)?);
                }
            }
            let hits = self.hydrate_meeting_hits(q, raw_rows, voices)?;
            return Ok(hits
                .into_iter()
                .zip(started_keys)
                .map(|(hit, started)| {
                    let key = PageKey::Meeting {
                        started,
                        id: hit.meeting_id.clone(),
                    };
                    (hit, key)
                })
                .collect());
        };

        // bm25 is ranked inside a materialized CTE: the keyset condition
        // then compares plain values, never the FTS function itself.
        let mut sql = Sql::new(format!(
            "WITH hits AS MATERIALIZED (
                 SELECT meetings_fts.rowid AS fts_row, bm25(meetings_fts) AS score,
                        m.started_unix AS started, m.id AS mid
                 FROM meetings_fts JOIN {meetings} m ON m.id = meetings_fts.meeting_id
                 WHERE 1 = 1",
        ));
        let n = sql.bind(text.clone());
        sql.push(&format!(" AND meetings_fts MATCH ?{n}"));
        sql.meeting_person_filter(q);
        sql.meeting_filters(q, voices)?;
        sql.push(") SELECT fts_row, score, started, mid FROM hits WHERE 1 = 1");
        match after {
            None => {}
            Some(PageKey::RankedMeeting {
                score,
                started,
                id,
                row,
            }) => {
                let condition = after_sql(
                    vec![
                        ("score", Dir::Asc, real(*score)),
                        ("started", Dir::Desc, Value::Text(started.clone())),
                        ("mid", Dir::Asc, Value::Text(id.as_str().to_owned())),
                        ("fts_row", Dir::Asc, Value::Integer(*row)),
                    ],
                    |v| sql.bind(v),
                );
                sql.push(&format!(" AND {condition}"));
            }
            Some(_) => return Err(invalid_key()),
        }
        sql.push(" ORDER BY score, started DESC, mid, fts_row");
        sql.limit(Some(take));
        let keys: Vec<(i64, f64, String, String)> = {
            let mut stmt = self.conn.prepare(&sql.text).map_err(db)?;
            stmt.query_map(params_from_iter(sql.params.iter()), |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })
            .map_err(db)?
            .collect::<rusqlite::Result<_>>()
            .map_err(db)?
        };
        let mut stmt = self
            .conn
            .prepare(&format!(
                "SELECT {MEETING_COLUMNS},
                        snippet(meetings_fts, -1, '{MARK_START}', '{MARK_END}', '{ELLIPSIS}', {SNIPPET_TOKENS}), {MATCH_COLUMN}, {MATCHED_PEOPLE}
                 FROM meetings_fts JOIN meetings m ON m.id = meetings_fts.meeting_id
                 WHERE meetings_fts MATCH ?1 AND meetings_fts.rowid = ?2"
            ))
            .map_err(db)?;
        let mut raw_rows = Vec::with_capacity(keys.len());
        let mut page_keys = Vec::with_capacity(keys.len());
        for (row, score, started, mid) in keys {
            let raw = stmt
                .query_row(params![text, row], meeting_raw)
                .optional()
                .map_err(db)?
                .ok_or_else(|| {
                    Error::Internal("index: a ranked meeting left its snapshot".into())
                })?;
            raw_rows.push(raw);
            page_keys.push(PageKey::RankedMeeting {
                score: score.to_bits(),
                started,
                id: meeting_id(&mid)?,
                row,
            });
        }
        let hits = self.hydrate_meeting_hits(q, raw_rows, voices)?;
        Ok(hits.into_iter().zip(page_keys).collect())
    }

    /// Batch-loads summary/status/import-kind facts and top-N participants for
    /// all distinct meeting IDs in `ids_json` using 2 SQL queries instead of
    /// 2*N per-meeting queries. Shared by [`Self::hydrate_meeting_hits`] and
    /// [`Self::fill_search_details`].
    fn batch_meeting_details(
        &self,
        ids_json: &str,
        voices: &MeetingVoices,
        include_provisional: bool,
    ) -> Result<HashMap<String, MeetingDetails>> {
        let provisional = if include_provisional && voices.reviews.is_some() {
            "m.provisional_session_id"
        } else {
            "NULL"
        };
        let kind = if self.version >= super::schema::IMPORT_KIND_VERSION {
            "m.import_kind"
        } else {
            "'meeting'"
        };
        let mut facts_by_meeting: HashMap<String, (bool, String, Option<String>, Option<String>)> =
            HashMap::new();
        {
            let mut stmt = self
                .conn
                .prepare_cached(&format!(
                    "SELECT m.id, {HAS_SUMMARY}, m.processing_status, {provisional},
                            CASE WHEN m.source = 'import' THEN {kind} END
                     FROM meetings m
                     JOIN (SELECT DISTINCT value AS meeting_id FROM json_each(?1)) ids
                       ON ids.meeting_id = m.id"
                ))
                .map_err(db)?;
            let mut qrows = stmt.query([ids_json]).map_err(db)?;
            while let Some(r) = qrows.next().map_err(db)? {
                let mid: String = r.get(0).map_err(db)?;
                facts_by_meeting.insert(
                    mid,
                    (
                        r.get(1).map_err(db)?,
                        r.get(2).map_err(db)?,
                        r.get(3).map_err(db)?,
                        r.get(4).map_err(db)?,
                    ),
                );
            }
        }

        let name = display_name_sql("p");
        let mut people_by_meeting: HashMap<String, (Vec<MeetingParticipant>, u32)> =
            HashMap::with_capacity(facts_by_meeting.len());
        {
            let mut stmt = self
                .conn
                .prepare_cached(&format!(
                    "WITH target_ids AS (SELECT DISTINCT value AS meeting_id FROM json_each(?1)),
                     attendees AS (
                         SELECT DISTINCT pm.meeting_id, pm.person_id
                         FROM person_meetings pm
                         JOIN target_ids t ON t.meeting_id = pm.meeting_id
                         WHERE pm.relation IN ('participant', 'speaker', 'line')
                     ),
                     ranked AS (
                         SELECT a.meeting_id, p.id, {name} AS display_name, p.is_self, p.hue,
                                count(*) OVER (PARTITION BY a.meeting_id) AS total_people,
                                row_number() OVER (
                                    PARTITION BY a.meeting_id
                                    ORDER BY p.is_self DESC, p.name_fold, p.id
                                ) AS rn
                         FROM attendees a
                         JOIN people p ON p.id = a.person_id
                         WHERE {name} IS NOT NULL
                     )
                     SELECT meeting_id, id, display_name, is_self, hue, total_people
                     FROM ranked
                     WHERE rn <= {ROW_PARTICIPANT_LIMIT}
                     ORDER BY meeting_id, rn"
                ))
                .map_err(db)?;
            let mut qrows = stmt.query([ids_json]).map_err(db)?;
            while let Some(r) = qrows.next().map_err(db)? {
                let mid: String = r.get(0).map_err(db)?;
                let pid_str: String = r.get(1).map_err(db)?;
                let person_id = PersonId::parse(&pid_str).map_err(|e| bad_row("person ID", e))?;
                let stored_hue: u8 = r.get(4).map_err(db)?;
                let hue = person_hue(&person_id, i64::from(stored_hue));
                let total: u32 = r.get(5).map_err(db)?;
                let entry = people_by_meeting
                    .entry(mid)
                    .or_insert_with(|| (Vec::new(), 0));
                entry.0.push(MeetingParticipant {
                    person_id,
                    display_name: r.get(2).map_err(db)?,
                    is_self: r.get(3).map_err(db)?,
                    hue,
                });
                entry.1 = total;
            }
        }

        let fallback = self.import_kind_fallback()?;
        let lookup = std::cell::OnceCell::new();
        let mut out = HashMap::with_capacity(facts_by_meeting.len());
        for (id, (has_summary, status, provisional_session_id, kind)) in facts_by_meeting {
            let import_kind = match (kind, fallback.as_ref()) {
                (None, _) => ImportKind::Meeting,
                (Some(kind), None) => parse_enum(kind)?,
                (Some(_), Some(lib)) => {
                    let mid = meeting_id(&id)?;
                    lookup
                        .get_or_init(|| lib.meeting_lookup_tolerant().ok())
                        .as_ref()
                        .and_then(|lookup| lookup.load_without_segments(&mid).ok())
                        .map_or(ImportKind::Meeting, |m| m.import_kind)
                }
            };
            let voice = voices.count(&id);
            let (participants, people_count) = people_by_meeting.remove(&id).unwrap_or_default();
            out.insert(
                id,
                MeetingDetails {
                    row: MeetingRowDetails {
                        import_kind,
                        participants,
                        people_count,
                        unnamed_voice_count: voice.map(|c| c.actionable),
                        short_voice_count: voice.map(|c| c.short),
                        has_summary,
                    },
                    status: parse_enum(status)?,
                    provisional_session_id,
                },
            );
        }
        Ok(out)
    }

    /// Hydrates a batch of [`MeetingRaw`] rows into [`MeetingHit`]s using 3
    /// batched SQL queries (tags, facts, top-N participants) instead of 3*N
    /// per-row queries.
    fn hydrate_meeting_hits(
        &self,
        q: &SearchQuery,
        rows: Vec<MeetingRaw>,
        voices: &MeetingVoices,
    ) -> Result<Vec<MeetingHit>> {
        if rows.is_empty() {
            return Ok(Vec::new());
        }
        let ids: Vec<&str> = rows.iter().map(|r| r.0.as_str()).collect();
        let ids_json = serde_json::to_string(&ids).map_err(|e| Error::Internal(e.to_string()))?;

        let mut tags_by_meeting: HashMap<String, Vec<String>> = HashMap::with_capacity(rows.len());
        {
            let mut stmt = self
                .conn
                .prepare_cached(
                    "SELECT t.meeting_id, t.tag FROM tags t
                     JOIN (SELECT DISTINCT value AS meeting_id FROM json_each(?1)) ids
                       ON ids.meeting_id = t.meeting_id
                     ORDER BY t.meeting_id, t.tag_fold",
                )
                .map_err(db)?;
            let mut qrows = stmt.query([&ids_json]).map_err(db)?;
            while let Some(r) = qrows.next().map_err(db)? {
                let mid: String = r.get(0).map_err(db)?;
                let tag: String = r.get(1).map_err(db)?;
                tags_by_meeting.entry(mid).or_default().push(tag);
            }
        }

        let mut details_by_meeting = self.batch_meeting_details(&ids_json, voices, true)?;

        let mut out = Vec::with_capacity(rows.len());
        for raw in rows {
            let (
                id,
                title,
                started,
                duration_s,
                source,
                app,
                participant_count,
                snippet,
                metadata_match,
                people,
            ) = raw;
            let tags = tags_by_meeting.remove(&id).unwrap_or_default();
            let details = details_by_meeting
                .remove(&id)
                .ok_or_else(|| Error::Internal(format!("index: meeting {id} left its snapshot")))?;
            out.push(MeetingHit {
                meeting_id: meeting_id(&id)?,
                title,
                started_at: timestamp(&started)?,
                duration_s,
                source: parse_enum(source)?,
                app,
                tags,
                snippet,
                processing_status: details.status,
                participant_count,
                row: details.row,
                provisional_session_id: details.provisional_session_id,
                metadata_match: metadata_match.map(parse_enum).transpose()?,
                matched_person: people
                    .and_then(|people| people.contains('\u{1f}').then_some(people))
                    .map(|people| {
                        let texts = people_texts(&self.conn, &id)?;
                        let query = q.text.as_deref().unwrap_or_default();
                        Ok::<_, Error>(matched_person(query, &people, texts))
                    })
                    .transpose()?
                    .flatten(),
            });
        }
        Ok(out)
    }

    /// Indexed review candidates, most talk time first. Trusted automatic
    /// names need no manual confirmation; identity placeholders still do.
    /// Review readers load all candidates and classify canonical evidence
    /// and recurring voices before applying a display limit.
    pub fn review_queue(&self, limit: Option<usize>) -> Result<Vec<ReviewItem>> {
        self.read_review_items(limit, "", |item, _| Ok(item))
    }

    fn read_review_items<T>(
        &self,
        limit: Option<usize>,
        extra_columns: &str,
        decode: impl Fn(ReviewItem, &rusqlite::Row<'_>) -> Result<T>,
    ) -> Result<Vec<T>> {
        let person = display_name_sql("pp");
        let suggested = display_name_sql("sp");
        let meetings = self.dated_meetings();
        let mut sql = Sql::new(format!(
            "SELECT s.meeting_id, m.title, m.started_at, s.speaker_id, s.talk_s, s.assignment,
                    s.person_id, {person}, s.score,
                    s.suggested_person_id, {suggested}, s.suggested_score {extra_columns}
             FROM speakers s
             JOIN {meetings} m ON m.id = s.meeting_id
             LEFT JOIN people pp ON pp.id = s.person_id
             LEFT JOIN people sp ON sp.id = s.suggested_person_id
             WHERE {REVIEW_CANDIDATE}
             ORDER BY s.talk_s DESC, m.started_unix DESC, s.meeting_id, s.speaker_id"
        ));
        sql.limit(limit);
        let mut stmt = self.conn.prepare(&sql.text).map_err(db)?;
        let mut rows = stmt
            .query(params_from_iter(sql.params.iter()))
            .map_err(db)?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().map_err(db)? {
            let item = ReviewItem {
                meeting_id: meeting_id(&row.get::<_, String>(0).map_err(db)?)?,
                meeting_title: row.get(1).map_err(db)?,
                started_at: timestamp(&row.get::<_, String>(2).map_err(db)?)?,
                speaker_id: speaker_id(&row.get::<_, String>(3).map_err(db)?)?,
                talk_s: row.get(4).map_err(db)?,
                assignment: parse_enum(row.get(5).map_err(db)?)?,
                person_id: person_id(row.get(6).map_err(db)?)?,
                person_name: row.get(7).map_err(db)?,
                score: row.get::<_, Option<f64>>(8).map_err(db)?.map(|s| s as f32),
                suggested_person_id: person_id(row.get(9).map_err(db)?)?,
                suggested_name: row.get(10).map_err(db)?,
                suggested_score: row.get::<_, Option<f64>>(11).map_err(db)?.map(|s| s as f32),
            };
            out.push(decode(item, row)?);
        }
        Ok(out)
    }

    pub fn review_evidence_ready(&self) -> Result<bool> {
        Ok(self.version >= REVIEW_EVIDENCE_VERSION
            && super::schema::is_complete(&self.conn)?
            && !super::schema::review_rebuild_required(&self.conn)?)
    }

    pub(crate) fn indexed_review_candidates(&self) -> Result<Vec<IndexedReviewItem>> {
        self.read_review_items(
            None,
            ", s.review_evidence, m.dir, m.review_audio",
            |item, row| {
                let (evidence, group) =
                    projection_from_json(&row.get::<_, String>(12).map_err(db)?)?;
                Ok(IndexedReviewItem {
                    item,
                    evidence,
                    group,
                    dir: row.get(13).map_err(db)?,
                    audio: row
                        .get::<_, Option<String>>(14)
                        .map_err(db)?
                        .as_deref()
                        .map(projection_from_json)
                        .transpose()?,
                })
            },
        )
    }

    pub(crate) fn identity_check_evidence(
        &self,
        pending: &BTreeSet<MeetingId>,
    ) -> Result<Vec<CheckEvidence>> {
        self.identity_check_evidence_filtered(None, pending)
    }

    pub(crate) fn identity_check_evidence_for_person(
        &self,
        person: &PersonId,
        pending: &BTreeSet<MeetingId>,
    ) -> Result<Vec<CheckEvidence>> {
        self.identity_check_evidence_filtered(Some(person), pending)
    }

    fn identity_check_evidence_filtered(
        &self,
        person: Option<&PersonId>,
        pending: &BTreeSet<MeetingId>,
    ) -> Result<Vec<CheckEvidence>> {
        let mut stmt = self
            .conn
            .prepare(if person.is_some() {
                "SELECT meeting_id, check_evidence FROM speakers
                 WHERE person_id = ?1 AND check_evidence IS NOT NULL"
            } else {
                "SELECT meeting_id, check_evidence FROM speakers WHERE check_evidence IS NOT NULL"
            })
            .map_err(db)?;
        let mut rows = match person {
            Some(p) => stmt.query([p.as_str()]),
            None => stmt.query([]),
        }
        .map_err(db)?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().map_err(db)? {
            if !pending.is_empty()
                && pending.contains(&meeting_id(&row.get::<_, String>(0).map_err(db)?)?)
            {
                continue;
            }
            out.push(projection_from_json(&row.get::<_, String>(1).map_err(db)?)?);
        }
        Ok(out)
    }

    pub(crate) fn meeting_title(&self, id: &MeetingId) -> Result<Option<String>> {
        self.conn
            .query_row(
                "SELECT title FROM meetings WHERE id = ?1",
                [id.as_str()],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()
            .map_err(db)
            .map(Option::flatten)
    }

    pub fn has_auto_speaker_for_person(
        &self,
        meeting_id: &MeetingId,
        person_id: &PersonId,
    ) -> Result<bool> {
        self.conn
            .query_row(
                "SELECT 1 FROM speakers
                 WHERE meeting_id = ?1 AND person_id = ?2 AND assignment = 'auto'
                 LIMIT 1",
                [meeting_id.as_str(), person_id.as_str()],
                |_| Ok(()),
            )
            .optional()
            .map_err(db)
            .map(|row| row.is_some())
    }

    pub(crate) fn live_review_or_naming_ids(&self) -> Result<Vec<MeetingId>> {
        self.query_meeting_ids(
            "SELECT id FROM meetings WHERE has_live_review = 1 OR has_live_naming = 1",
        )
    }

    pub(crate) fn dismissed_meeting_ids(&self) -> Result<Vec<MeetingId>> {
        self.query_meeting_ids("SELECT DISTINCT meeting_id FROM speakers WHERE json_extract(review_evidence, '$[0].dismissed') = 1")
    }

    /// Up to `limit` meetings, newest first, where a shown speaker is
    /// confirmed as `person` and the recording is available, skipping
    /// `exclude` (which never takes a slot).
    pub(crate) fn confirmed_audio_meetings(
        &self,
        person: &PersonId,
        exclude: &[MeetingId],
        limit: usize,
    ) -> Result<Vec<MeetingId>> {
        let meetings = self.dated_meetings();
        let sql_limit = i64::try_from(limit.saturating_add(exclude.len())).unwrap_or(i64::MAX);
        let mut stmt = self
            .conn
            .prepare(&format!(
                "SELECT DISTINCT s.meeting_id, m.started_unix
                 FROM speakers s
                 JOIN {meetings} m ON m.id = s.meeting_id
                 WHERE s.person_id = ?1
                   AND s.assignment = 'confirmed'
                   AND m.recording_state = 'available'
                 ORDER BY m.started_unix DESC, m.id ASC
                 LIMIT ?2"
            ))
            .map_err(db)?;
        let mut rows = stmt
            .query(rusqlite::params![person.as_str(), sql_limit])
            .map_err(db)?;
        let mut ids = Vec::new();
        while ids.len() < limit
            && let Some(row) = rows.next().map_err(db)?
        {
            let id = meeting_id(&row.get::<_, String>(0).map_err(db)?)?;
            if !exclude.contains(&id) {
                ids.push(id);
            }
        }
        Ok(ids)
    }

    fn query_meeting_ids(&self, sql: &str) -> Result<Vec<MeetingId>> {
        let mut stmt = self.conn.prepare(sql).map_err(db)?;
        let mut rows = stmt.query([]).map_err(db)?;
        let mut ids = Vec::new();
        while let Some(row) = rows.next().map_err(db)? {
            ids.push(meeting_id(&row.get::<_, String>(0).map_err(db)?)?);
        }
        Ok(ids)
    }

    pub(crate) fn live_review_meeting_count(&self, pending: &BTreeSet<MeetingId>) -> Result<usize> {
        let mut count: i64 = self
            .conn
            .query_row(
                "SELECT count(*) FROM meetings WHERE has_live_review = 1",
                [],
                |r| r.get(0),
            )
            .map_err(db)?;
        if !pending.is_empty() {
            let mut stmt = self
                .conn
                .prepare("SELECT count(*) FROM meetings WHERE id = ?1 AND has_live_review = 1")
                .map_err(db)?;
            for id in pending {
                count -= stmt
                    .query_row([id.as_str()], |row| row.get::<_, i64>(0))
                    .map_err(db)?;
            }
        }
        usize::try_from(count).map_err(|e| bad_row("live Review meeting count", e))
    }

    /// Identify the self fallback without treating a saved name such as "Me"
    /// as a placeholder or reading every profile from disk.
    pub fn unnamed_self_id(&self) -> Result<Option<PersonId>> {
        let profile: Option<(String, String)> = self
            .conn
            .query_row(
                "SELECT id, name FROM people WHERE is_self = 1 ORDER BY id LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(db)?;
        person_id(profile.and_then(|(id, name)| name.trim().is_empty().then_some(id)))
    }

    pub(crate) fn duplicate_person_ids(&self) -> Result<Vec<PersonId>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id FROM people ORDER BY id")
            .map_err(db)?;
        stmt.query_map([], |row| row.get::<_, String>(0))
            .map_err(db)?
            .map(|id| {
                PersonId::parse(&id.map_err(db)?).map_err(|error| bad_row("person ID", error))
            })
            .collect()
    }

    /// Every indexed profile in [`Self::list_people`] order, without reading speakers.
    pub fn list_person_profiles(&self) -> Result<Vec<PersonProfile>> {
        self.read_snapshot_without_vectors(|| self.person_profiles_in_snapshot())
    }

    fn person_profiles_in_snapshot(&self) -> Result<Vec<PersonProfile>> {
        let (company, role) = if self.version >= PERSON_CRM_VERSION {
            ("p.company", "p.role")
        } else {
            ("NULL", "NULL")
        };
        let mut profiles = Vec::new();
        {
            let mut stmt = self
                .conn
                .prepare(&format!(
                    "SELECT p.id, p.name, p.is_self, p.hue, {company}, {role}
                     FROM people p ORDER BY p.name_fold, p.id",
                ))
                .map_err(db)?;
            let mut rows = stmt.query([]).map_err(db)?;
            while let Some(row) = rows.next().map_err(db)? {
                let id = PersonId::parse(&row.get::<_, String>(0).map_err(db)?)
                    .map_err(|e| bad_row("person ID", e))?;
                profiles.push(PersonProfile {
                    hue: person_hue(&id, row.get(3).map_err(db)?),
                    id,
                    name: row.get(1).map_err(db)?,
                    is_self: row.get(2).map_err(db)?,
                    company: row.get(4).map_err(db)?,
                    role: row.get(5).map_err(db)?,
                    aliases: Vec::new(),
                    emails: Vec::new(),
                });
            }
        }
        if profiles.is_empty() {
            return Ok(Vec::new());
        }
        let grouped = |sql: &str| -> Result<HashMap<String, Vec<String>>> {
            let mut map: HashMap<String, Vec<String>> = HashMap::new();
            let mut stmt = self.conn.prepare(sql).map_err(db)?;
            let mut rows = stmt.query([]).map_err(db)?;
            while let Some(row) = rows.next().map_err(db)? {
                map.entry(row.get(0).map_err(db)?)
                    .or_default()
                    .push(row.get(1).map_err(db)?);
            }
            Ok(map)
        };
        let mut aliases_by_person =
            grouped("SELECT person_id, alias FROM person_aliases ORDER BY rowid")?;
        let mut emails_by_person =
            grouped("SELECT person_id, email FROM person_emails ORDER BY rowid")?;
        for profile in &mut profiles {
            let id = profile.id.as_str();
            profile.aliases = aliases_by_person.remove(id).unwrap_or_default();
            profile.emails = emails_by_person.remove(id).unwrap_or_default();
        }
        Ok(profiles)
    }

    /// Every indexed person by name, with meeting count and talk time.
    pub fn list_people(&self) -> Result<Vec<PersonSummary>> {
        self.read_snapshot_without_vectors(|| self.list_people_in_snapshot())
    }

    fn list_people_in_snapshot(&self) -> Result<Vec<PersonSummary>> {
        let profiles = self.person_profiles_in_snapshot()?;
        if profiles.is_empty() {
            return Ok(Vec::new());
        }
        let mut stats: HashMap<String, (i64, f64)> = HashMap::new();
        {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT person_id, count(DISTINCT meeting_id), coalesce(sum(talk_s), 0.0)
                     FROM speakers
                     WHERE person_id IS NOT NULL AND assignment IN ('confirmed', 'auto')
                     GROUP BY person_id",
                )
                .map_err(db)?;
            let mut stat_rows = stmt.query([]).map_err(db)?;
            while let Some(row) = stat_rows.next().map_err(db)? {
                stats.insert(
                    row.get(0).map_err(db)?,
                    (row.get(1).map_err(db)?, row.get(2).map_err(db)?),
                );
            }
        }
        profiles
            .into_iter()
            .map(|profile| {
                let (meetings, talk_s) =
                    stats.get(profile.id.as_str()).copied().unwrap_or((0, 0.0));
                Ok(PersonSummary {
                    id: profile.id,
                    name: profile.name,
                    is_self: profile.is_self,
                    aliases: profile.aliases,
                    emails: profile.emails,
                    company: profile.company,
                    role: profile.role,
                    hue: profile.hue,
                    meetings: as_u32(meetings)?,
                    talk_s,
                })
            })
            .collect()
    }

    /// Adjacent indexed meetings in [`Index::meeting_ids`] order (`started_unix DESC, id ASC`):
    /// `[older, newer]`, using two indexed `LIMIT 1` lookups instead of loading all IDs.
    pub fn meeting_neighbours(&self, id: &MeetingId) -> Result<[Option<MeetingId>; 2]> {
        self.read_snapshot_without_vectors(|| {
            let meetings = self.dated_meetings();
            let started: Option<String> = self
                .conn
                .query_row(
                    &format!("SELECT started_unix FROM {meetings} WHERE id = ?1"),
                    [id.as_str()],
                    |r| r.get(0),
                )
                .optional()
                .map_err(db)?;
            let Some(started) = started else {
                return Ok([None, None]);
            };
            let older: Option<String> = self
                .conn
                .query_row(
                    &format!(
                        "SELECT id FROM {meetings}
                         WHERE started_unix < ?1 OR (started_unix = ?1 AND id > ?2)
                         ORDER BY started_unix DESC, id ASC
                         LIMIT 1"
                    ),
                    params![&started, id.as_str()],
                    |r| r.get(0),
                )
                .optional()
                .map_err(db)?;
            let newer: Option<String> = self
                .conn
                .query_row(
                    &format!(
                        "SELECT id FROM {meetings}
                         WHERE started_unix > ?1 OR (started_unix = ?1 AND id < ?2)
                         ORDER BY started_unix ASC, id DESC
                         LIMIT 1"
                    ),
                    params![&started, id.as_str()],
                    |r| r.get(0),
                )
                .optional()
                .map_err(db)?;
            Ok([
                older.as_deref().map(meeting_id).transpose()?,
                newer.as_deref().map(meeting_id).transpose()?,
            ])
        })
    }

    /// Every indexed meeting, newest first.
    pub fn meeting_ids(&self) -> Result<Vec<MeetingId>> {
        self.query_meeting_ids(&format!(
            "SELECT id FROM {} ORDER BY started_unix DESC, id",
            self.dated_meetings()
        ))
    }

    /// The meetings person `id` is related to, newest first (then by ID),
    /// each with how: a candidate list for reading the meetings' files,
    /// which decide (an index row never names anyone by itself).
    /// [`PersonRelation::LiveReview`] only says a live decision awaiting
    /// review targets the person, never that a line or speaker is theirs.
    pub fn person_meeting_candidates(&self, id: &PersonId) -> Result<Vec<PersonMeetingCandidate>> {
        Ok(self
            .person_meeting_candidates_with_dirs(id)?
            .into_iter()
            .map(|(candidate, _)| candidate)
            .collect())
    }

    /// The newest finished meeting before `now` that fits an event with `guests` guests, of
    /// whom `known` are in the library: the known ones who were there are more than half of
    /// the event's guests and more than half of the people that meeting identifies. Neither
    /// count has the user. Voices and guests without a person are left out: naming one later
    /// must not count it twice.
    /// Returns its first three open actions, without those an outdated or older summary had.
    pub fn last_shared_meeting(
        &self,
        known: &BTreeSet<PersonId>,
        guests: usize,
        now: &DateTime<FixedOffset>,
    ) -> Result<Option<SharedMeeting>> {
        self.read_snapshot_without_vectors(|| {
            let kind = match self.version >= super::schema::IMPORT_KIND_VERSION {
                true => "m.import_kind = 'meeting'",
                false => "true",
            };
            let sql = format!(
                "SELECT m.id, m.title, m.started_at FROM (
                     SELECT meeting_id, 2 * count(DISTINCT person_id) AS twice
                     FROM person_meetings
                     WHERE relation != 'live_review' AND person_id IN ({})
                     GROUP BY meeting_id HAVING twice > {guests}
                 ) shared JOIN {} m ON m.id = shared.meeting_id
                 WHERE m.processing_status = 'done' AND {kind} AND m.started_unix < ?
                   AND twice > (
                       SELECT count(DISTINCT r.person_id) FROM person_meetings r
                       WHERE r.meeting_id = m.id AND r.relation != 'live_review'
                         AND r.person_id NOT IN (SELECT id FROM people WHERE is_self)
                   )
                 ORDER BY m.started_unix DESC, m.id LIMIT 1",
                vec!["?"; known.len()].join(","),
                self.dated_meetings(),
            );
            let now = super::schema::start_key(now);
            let bound = known.iter().map(PersonId::as_str).chain([now.as_str()]);
            let row: Option<(String, Option<String>, String)> = self
                .conn
                .query_row(&sql, params_from_iter(bound), |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })
                .optional()
                .map_err(db)?;
            let Some((id, title, started_at)) = row else {
                return Ok(None);
            };
            let meeting_id = meeting_id(&id)?;
            let mut open_actions = self.list_actions(&super::ActionQuery {
                meeting: Some(meeting_id.clone()),
                status: Some(crate::schema::ActionStatus::Open),
                ..Default::default()
            })?;
            open_actions.retain(|action| !action.stale && !action.enrichment_stale);
            open_actions.truncate(3);
            Ok(Some(SharedMeeting {
                meeting_id,
                title,
                started_at: timestamp(&started_at)?,
                open_actions,
            }))
        })
    }

    /// Like [`Self::person_meeting_candidates`], also returning each
    /// meeting's indexed relative `dir` so canonical readers can open
    /// candidates directly without walking the whole library tree.
    pub(crate) fn person_meeting_candidates_with_dirs(
        &self,
        id: &PersonId,
    ) -> Result<Vec<(PersonMeetingCandidate, String)>> {
        self.read_snapshot_without_vectors(|| {
            let meetings = self.dated_meetings();
            let rows: Vec<(String, String, String, String)> = {
                let mut stmt = self
                    .conn
                    .prepare(&format!(
                        "SELECT r.meeting_id, m.started_at, r.relation, m.dir
                         FROM person_meetings r JOIN {meetings} m ON m.id = r.meeting_id
                         WHERE r.person_id = ?1
                         ORDER BY m.started_unix DESC, r.meeting_id",
                    ))
                    .map_err(db)?;
                stmt.query_map([id.as_str()], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                })
                .map_err(db)?
                .collect::<rusqlite::Result<_>>()
                .map_err(db)?
            };
            let mut out: Vec<(PersonMeetingCandidate, String)> = Vec::new();
            for (meeting, started, relation, dir) in rows {
                let relation: PersonRelation = parse_enum(relation)?;
                match out.last_mut() {
                    Some((last, _)) if last.meeting_id.as_str() == meeting => {
                        last.relations.push(relation);
                    }
                    _ => out.push((
                        PersonMeetingCandidate {
                            meeting_id: meeting_id(&meeting)?,
                            started_at: timestamp(&started)?,
                            relations: vec![relation],
                        },
                        dir,
                    )),
                }
            }
            for (candidate, _) in &mut out {
                candidate.relations.sort();
            }
            Ok(out)
        })
    }
}
