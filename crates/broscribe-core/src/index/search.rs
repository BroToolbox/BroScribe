//! Reads: keyword, semantic and hybrid search, meetings, review queue,
//! people, and the windows still missing a vector.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use chrono::{DateTime, FixedOffset};
use rusqlite::functions::FunctionFlags;
use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension, params, params_from_iter};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use super::page::{
    CURSOR_MISMATCH, CURSOR_STALE, CursorRequest, Dir, IndexRevision, MAX_PAGE_SIZE, Page, PageKey,
    PageKind, QueryFingerprint, after_sql, invalid_key, real, unpaged_limit,
};
use super::schema::{PERSON_CRM_VERSION, REVIEW_EVIDENCE_VERSION};
use super::vectors::{dot_blob, normalize};
use super::windows::window_text;
use super::{Index, db, enum_str, fold, projection_json, text_hashes};
use crate::names::fold_search_text;
use crate::ops::{CheckEvidence, GroupEvidence, ReviewAudio, ReviewEvidence};
use crate::render::{NameStyle, display_speaker_label, machine_unnamed_speaker_label, voice_label};
use crate::schema::{Assignment, ImportKind, ProcessingStatus, Source, sha256_hex};
use crate::{Error, Library, MeetingId, PersonId, Result, SpeakerId};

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

/// A page of global Search's People or Tags matches.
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
enum CatalogKey {
    Person(String, PersonId),
    Tag(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MetadataMatch {
    Title,
    Tags,
    People,
}

/// A window text that has no vector yet for the model asked about.
#[derive(Clone, Debug, PartialEq)]
pub struct PendingWindow {
    /// The first meeting (by ID) with a window holding this text.
    pub meeting_id: MeetingId,
    pub text_sha256: String,
    pub text: String,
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

/// Turns user text into a safe FTS5 query: each whitespace-separated term is
/// quoted (inner `"` doubled) and the terms are joined by `AND`, so operators,
/// `*`, `-`, `^`, column filters and parentheses are plain text. Terms without
/// a letter or digit are dropped; `None` when nothing is left.
pub fn fts_query(text: &str) -> Option<String> {
    let terms: Vec<String> = text
        .split_whitespace()
        .filter(|t| t.chars().any(char::is_alphanumeric))
        .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
        .collect();
    (!terms.is_empty()).then(|| terms.join(" AND "))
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

/// Index layout from which `speakers` rows hold their unnamed label.
const LABELS_VERSION: u32 = 7;

/// Index layout from which `person_meetings` exists.
const RELATIONS_VERSION: u32 = 8;

/// Index layout from which `people` rows hold their stored hue.
const PERSON_HUES_VERSION: u32 = 9;

const ROW_PARTICIPANT_LIMIT: u32 = 4;
const REVIEW_CANDIDATE: &str = "s.assignment NOT IN ('confirmed', 'auto')
    OR pp.needs_review = 1 OR (s.assignment = 'auto' AND pp.id IS NULL)";
const HAS_SUMMARY: &str = "EXISTS (SELECT 1 FROM enrichments e WHERE e.meeting_id = m.id AND length(trim(e.summary)) > 0)";

/// The utterance columns every hit query selects first (`u`, `m`, `p`
/// aliases, plus `s` for the utterance's shown speaker when `labels`; see
/// [`hit_joins`]), followed by the snippet or text column. An unnamed
/// mic speaker can retain its indexed `Unknown (mic)` label. Numbered
/// fallbacks come from the speaker ID so cached labels from earlier
/// versions and layouts without labels use the current display format.
fn hit_columns(labels: bool) -> String {
    let name = display_name_sql("p");
    let microphone = if labels {
        "coalesce(s.label = 'Unknown (mic)', 0)"
    } else {
        "0"
    };
    format!(
        "SELECT m.id, m.title, m.started_at, u.segment_id, u.speaker_id,
                {name}, {microphone}, u.start_s, u.end_s, u.window_id, "
    )
}

/// The joins [`hit_columns`] needs after `utterances u`.
fn hit_joins(labels: bool, meetings: &str) -> String {
    let labels = if labels {
        " LEFT JOIN speakers s ON s.meeting_id = u.meeting_id AND s.speaker_id = u.speaker_id"
    } else {
        ""
    };
    format!(
        " JOIN {meetings} m ON m.id = u.meeting_id LEFT JOIN people p ON p.id = u.person_id{labels}"
    )
}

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
/// start, duration, source, app and snippet.
type MeetingRaw = (
    String,
    Option<String>,
    String,
    f64,
    String,
    Option<String>,
    Option<String>,
    String,
    u32,
    Option<String>,
    Option<String>,
);

const MEETING_COLUMNS: &str = "m.id, m.title, m.started_at, m.duration_s, m.source, m.app,
    m.processing_status, (SELECT count(*) FROM participants p WHERE p.meeting_id = m.id)";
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
        r.get(8)?,
        r.get(6)?,
        r.get(7)?,
        r.get(9)?,
        r.get(10)?,
    ))
}

/// The hit of a meeting row, with its tags read through `tags`
/// ([`Index::tags_stmt`]).
fn meeting_hit(
    conn: &Connection,
    tags: &mut rusqlite::Statement<'_>,
    details: &mut MeetingDetailStatements<'_>,
    raw: MeetingRaw,
) -> Result<MeetingHit> {
    let (
        id,
        title,
        started,
        duration_s,
        source,
        app,
        snippet,
        processing_status,
        participant_count,
        metadata_match,
        people,
    ) = raw;
    let tags = tags
        .query_map([&id], |r| r.get(0))
        .map_err(db)?
        .collect::<rusqlite::Result<_>>()
        .map_err(db)?;
    let MeetingDetails {
        row,
        provisional_session_id,
        ..
    } = details.read(&id)?;
    Ok(MeetingHit {
        meeting_id: meeting_id(&id)?,
        title,
        started_at: timestamp(&started)?,
        duration_s,
        source: parse_enum(source)?,
        app,
        tags,
        snippet,
        processing_status: parse_enum(processing_status)?,
        participant_count,
        row,
        provisional_session_id,
        metadata_match: metadata_match.map(parse_enum).transpose()?,
        matched_person: people
            .and_then(|people| people.contains('\u{1f}').then_some(people))
            .map(|people| matched_person(conn, &id, &people))
            .transpose()?
            .flatten(),
    })
}

#[derive(Clone, Copy, Default)]
struct VoiceCounts {
    actionable: u32,
    short: u32,
}

#[derive(Default)]
struct MeetingVoices {
    /// Absent when a legacy snapshot still needs Review evidence backfilled.
    counts: Option<BTreeMap<String, VoiceCounts>>,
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
        let lib = Library::open_existing(&index.lib_root)?;
        let queue = crate::ops::indexed_meeting_naming_queue(&lib, index, &index.review_config)?;
        let mut counts = BTreeMap::<_, VoiceCounts>::new();
        for entry in queue.entries {
            if entry.needs_name() {
                counts
                    .entry(entry.item.meeting_id.to_string())
                    .or_default()
                    .actionable += 1;
            } else if entry.too_short {
                counts
                    .entry(entry.item.meeting_id.to_string())
                    .or_default()
                    .short += 1;
            }
        }
        let actionable_ids = if q.needs_names.is_some() {
            let ids: Vec<_> = counts
                .iter()
                .filter(|(_, counts)| counts.actionable > 0)
                .map(|(id, _)| id)
                .collect();
            Some(projection_json(&ids)?)
        } else {
            None
        };
        Ok(Self {
            counts: Some(counts),
            actionable_ids,
        })
    }

    fn count(&self, id: &str) -> Option<VoiceCounts> {
        self.counts
            .as_ref()
            .map(|counts| counts.get(id).copied().unwrap_or_default())
    }
}

struct MeetingDetailStatements<'a> {
    facts: rusqlite::Statement<'a>,
    participants: rusqlite::Statement<'a>,
    voices: &'a MeetingVoices,
    fallback: Option<&'a Library>,
    lookup: std::cell::OnceCell<Option<crate::library::TolerantMeetingLookup<'a>>>,
}

struct MeetingDetails {
    row: MeetingRowDetails,
    status: ProcessingStatus,
    provisional_session_id: Option<String>,
}

impl<'a> MeetingDetailStatements<'a> {
    fn new(
        index: &'a Index,
        voices: &'a MeetingVoices,
        fallback: Option<&'a Library>,
    ) -> Result<Self> {
        let provisional = if voices.counts.is_some() {
            "m.provisional_session_id"
        } else {
            "NULL"
        };
        let hue = if index.version >= PERSON_HUES_VERSION {
            "p.hue"
        } else {
            "0"
        };
        let name = display_name_sql("p");
        let kind = if index.version >= super::schema::IMPORT_KIND_VERSION {
            "m.import_kind"
        } else {
            "'meeting'"
        };
        let attendees = if index.version >= RELATIONS_VERSION
            && !super::schema::relations_rebuild_required(&index.conn)?
        {
            "SELECT DISTINCT person_id FROM person_meetings WHERE meeting_id = ?1
             AND relation IN ('participant', 'speaker', 'line')"
        } else {
            "SELECT person_id FROM participants WHERE meeting_id = ?1
             UNION
             SELECT person_id FROM speakers WHERE meeting_id = ?1 AND assignment IN ('confirmed', 'auto')
             UNION
             SELECT person_id FROM utterances WHERE meeting_id = ?1"
        };
        Ok(Self {
            facts: index
                .conn
                .prepare(&format!(
                    "SELECT {HAS_SUMMARY}, m.processing_status, {provisional},
                            CASE WHEN m.source = 'import' THEN {kind} END
                     FROM meetings m WHERE m.id = ?1"
                ))
                .map_err(db)?,
            participants: index
                .conn
                .prepare(&format!(
                    "WITH attendees AS ({attendees})
                 SELECT p.id, {name}, p.is_self, {hue}, count(*) OVER ()
                 FROM attendees a JOIN people p ON p.id = a.person_id
                 WHERE {name} IS NOT NULL
                 ORDER BY p.is_self DESC, p.name_fold, p.id LIMIT {ROW_PARTICIPANT_LIMIT}"
                ))
                .map_err(db)?,
            voices,
            fallback,
            lookup: std::cell::OnceCell::new(),
        })
    }

    fn read(&mut self, id: &str) -> Result<MeetingDetails> {
        let (has_summary, status, provisional_session_id, kind) = self
            .facts
            .query_row([id], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get::<_, Option<String>>(3)?,
                ))
            })
            .map_err(db)?;
        // Only imported rows need a file lookup until the kind is indexed.
        let import_kind = match (kind, self.fallback) {
            (None, _) => ImportKind::Meeting,
            (Some(kind), None) => parse_enum(kind)?,
            (Some(_), Some(lib)) => {
                let id = meeting_id(id)?;
                self.lookup
                    .get_or_init(|| lib.meeting_lookup_tolerant().ok())
                    .as_ref()
                    .and_then(|lookup| lookup.load(&id).ok())
                    .map_or(ImportKind::Meeting, |m| m.import_kind)
            }
        };
        let voices = self.voices.count(id);
        let mut participants = Vec::new();
        let mut people_count = 0;
        let mut rows = self.participants.query([id]).map_err(db)?;
        while let Some(row) = rows.next().map_err(db)? {
            let id: String = row.get(0).map_err(db)?;
            let person_id = PersonId::parse(&id).map_err(|e| bad_row("person ID", e))?;
            let stored_hue: u8 = row.get(3).map_err(db)?;
            let hue = if (1..=crate::schema::PERSON_HUES).contains(&stored_hue) {
                stored_hue
            } else {
                crate::schema::derived_hue(&person_id)
            };
            participants.push(MeetingParticipant {
                person_id,
                display_name: row.get(1).map_err(db)?,
                is_self: row.get(2).map_err(db)?,
                hue,
            });
            people_count = row.get(4).map_err(db)?;
        }
        Ok(MeetingDetails {
            row: MeetingRowDetails {
                import_kind,
                participants,
                people_count,
                unnamed_voice_count: voices.map(|count| count.actionable),
                short_voice_count: voices.map(|count| count.short),
                has_summary,
            },
            status: parse_enum(status)?,
            provisional_session_id,
        })
    }
}

fn matched_person(conn: &Connection, meeting: &str, people: &str) -> Result<Option<String>> {
    use crate::names::folded_name;
    let matches: Vec<_> = people
        .split('\u{1f}')
        .skip(1)
        .step_by(2)
        .map(folded_name)
        .filter(|term| !term.is_empty())
        .collect();
    let mut statement = conn
        .prepare_cached(
            "SELECT coalesce(nullif(p.name, ''), nullif(t.name, ''), t.email, ''),
                coalesce(t.name, '') || ' ' || coalesce(t.email, '')
         FROM participants t LEFT JOIN people p ON p.id = t.person_id
         WHERE t.meeting_id = ?1
         UNION ALL
         SELECT p.name, p.name FROM people p WHERE p.id IN (
             SELECT person_id FROM participants WHERE meeting_id = ?1
             UNION SELECT person_id FROM speakers WHERE meeting_id = ?1
                AND assignment IN ('confirmed', 'auto')
             UNION SELECT person_id FROM utterances WHERE meeting_id = ?1
         )",
        )
        .map_err(db)?;
    let mut candidates = statement.query([meeting]).map_err(db)?;
    let mut best = None;
    let mut best_score = 0;
    while let Some(row) = candidates.next().map_err(db)? {
        let name: String = row.get(0).map_err(db)?;
        let key: String = row.get(1).map_err(db)?;
        let key = folded_name(&format!("{name} {key}"));
        let score = matches
            .iter()
            .filter(|term| key.contains(term.as_str()))
            .count();
        if score > best_score && !name.is_empty() {
            best_score = score;
            best = Some(name);
        }
    }
    Ok(best)
}

/// Query text under construction with its positional parameters.
#[derive(Default)]
struct Sql {
    text: String,
    params: Vec<Value>,
}

impl Sql {
    fn new(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            params: Vec::new(),
        }
    }

    fn push(&mut self, s: &str) {
        self.text.push_str(s);
    }

    /// Binds a value and returns its `?N` index.
    fn bind(&mut self, v: impl Into<Value>) -> usize {
        self.params.push(v.into());
        self.params.len()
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
        if let Some(since) = &q.since {
            let n = self.bind(super::schema::start_key(since));
            self.push(&format!(" AND m.started_unix >= ?{n}"));
        }
        if let Some(until) = &q.until {
            let n = self.bind(super::schema::start_key(until));
            self.push(&format!(" AND m.started_unix < ?{n}"));
        }
        if let Some(id) = &q.meeting {
            let n = self.bind(id.as_str().to_owned());
            self.push(&format!(" AND m.id = ?{n}"));
        }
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
            self.push(&format!(" AND {HAS_SUMMARY} = ?{n}"));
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
                " AND (m.id IN (SELECT meeting_id FROM speakers
                               WHERE assignment IN ('confirmed', 'auto') AND person_id IN ({ids}))
                       OR m.id IN (SELECT meeting_id FROM participants
                                   WHERE person_id IN ({ids}) OR email_fold = ?{n} OR name_fold = ?{n})
                       OR m.id IN (SELECT meeting_id FROM utterances WHERE person_id IN ({ids})))"
            ));
        }
    }

    fn limit(&mut self, limit: Option<usize>) {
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
        Some(t) => fts_query(t).map(Some).ok_or(()),
    }
}

fn bad_row(what: &str, e: impl std::fmt::Display) -> Error {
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

fn timestamp(s: &str) -> Result<DateTime<FixedOffset>> {
    DateTime::parse_from_rfc3339(s).map_err(|e| bad_row("timestamp", e))
}

fn parse_enum<T: DeserializeOwned>(s: String) -> Result<T> {
    serde_json::from_value(serde_json::Value::String(s)).map_err(|e| bad_row("value", e))
}

fn as_u32(n: i64) -> Result<u32> {
    u32::try_from(n).map_err(|e| bad_row("number", e))
}

/// A window's standing in the fused ranking.
#[derive(Default)]
struct Fused {
    score: f64,
    keyword_rank: Option<usize>,
    semantic_rank: Option<usize>,
    cosine: Option<f32>,
    /// The best keyword segment of the window, when it has one.
    hit: Option<SearchHit>,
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

/// Reciprocal-rank fusion of the keyword leg (segment hits with their
/// window, best first) and the semantic leg (windows by cosine) at window
/// level, best first.
fn fuse(keyword: Vec<(SearchHit, String)>, semantic: Vec<(String, f32)>) -> Vec<(FusedKey, Fused)> {
    let mut windows: HashMap<String, Fused> = HashMap::new();
    let mut rank = 0;
    for (hit, window) in keyword {
        let entry = windows.entry(window).or_default();
        if entry.keyword_rank.is_some() {
            continue; // a better segment of this window ranked already
        }
        rank += 1;
        entry.keyword_rank = Some(rank);
        entry.score += 1.0 / (RRF_K + rank as f64);
        entry.hit = Some(hit);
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
            || super::schema::has_mark(&self.conn, super::schema::IMPORT_KIND_BACKFILL)?
        {
            return crate::Library::open_existing(&self.lib_root).map(Some);
        }
        Ok(None)
    }

    /// Fetch picker labels in one pass, without building review evidence,
    /// looking up attendees or loading summaries for every meeting.
    pub fn action_meetings(&self) -> Result<Vec<ActionMeeting>> {
        let mut stmt = self
            .conn
            .prepare(&format!(
                "SELECT id, title, started_at FROM {} WHERE processing_status != ?1
             ORDER BY started_unix DESC, id",
                self.dated_meetings()
            ))
            .map_err(db)?;
        let mut rows = stmt
            .query([enum_str(&ProcessingStatus::Provisional)?])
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
                let imported = lookup.as_ref().and_then(|lookup| lookup.load(&id).ok());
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
        self.read_snapshot(|| {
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
            return Ok(self
                .keyword_hits(q, text.as_deref(), q.limit, voices)?
                .into_iter()
                .map(|(h, _)| h)
                .collect());
        }
        let mut ranked = self.fused_ranking(q, voices)?;
        if let Some(limit) = q.limit {
            ranked.truncate(limit);
        }
        let mut out = Vec::with_capacity(ranked.len());
        for (key, fused) in ranked {
            out.extend(self.fused_hit(q, &key.window, fused)?);
        }
        Ok(out)
    }

    /// One page of [`Index::search`]: the same rows in the same order (ties
    /// broken by utterance row, or by window ID in the fused ranking), read
    /// in one snapshot. Semantic and hybrid pages are also bound to the
    /// vector cache they ranked with. The query's `limit` must be unset.
    pub fn search_page(&self, q: &SearchQuery, page: &CursorRequest) -> Result<Page<SearchHit>> {
        unpaged_limit(q.limit)?;
        let fused = q.mode != SearchMode::Keyword && q.text.is_some();
        self.read_snapshot(|| {
            let voices = MeetingVoices::read(self, q)?;
            self.read_page(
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
                |after, take| {
                    let mut rows = if fused {
                        self.fused_page_rows(q, after, take, &voices)?
                    } else {
                        self.keyword_page_rows(q, after, take, &voices)?
                    };
                    self.fill_search_details(rows.iter_mut().map(|(hit, _)| hit), &voices)?;
                    Ok(rows)
                },
            )
        })
    }

    fn fill_search_details<'a>(
        &self,
        hits: impl Iterator<Item = &'a mut SearchHit>,
        voices: &MeetingVoices,
    ) -> Result<()> {
        let fallback = self.import_kind_fallback()?;
        let mut details = MeetingDetailStatements::new(self, voices, fallback.as_ref())?;
        let mut cache = HashMap::new();
        for hit in hits {
            let details = match cache.entry(hit.meeting_id.clone()) {
                std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(details.read(hit.meeting_id.as_str())?)
                }
            };
            if !details.row.import_kind.is_meeting() {
                hit.speaker_name.clear();
                hit.speaker_display_name = None;
            }
            hit.meeting_details = details.row.clone();
            hit.meeting_processing_status = details.status;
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
        let labels = self.version >= LABELS_VERSION;
        let Some(text) = text else {
            let mut sql = Sql::new(hit_columns(labels));
            sql.push("u.text, m.started_unix, u.id FROM utterances u");
            sql.push(&hit_joins(labels, self.dated_meetings()));
            sql.push(" WHERE 1 = 1");
            sql.person_filter(q, "u");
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

        // bm25 is ranked inside a materialized CTE: the keyset condition
        // then compares plain values, never the FTS function itself.
        let meetings = self.dated_meetings();
        let mut sql = Sql::new(format!(
            "WITH hits AS MATERIALIZED (
                 SELECT u.id AS uid, bm25(utterances_fts) AS score, m.started_unix AS started,
                        m.id AS mid, u.start_s AS st, u.segment_id AS seg
                 FROM utterances_fts
                 JOIN utterances u ON u.id = utterances_fts.rowid
                 JOIN {meetings} m ON m.id = u.meeting_id
                 WHERE 1 = 1",
        ));
        let n = sql.bind(text.clone());
        sql.push(&format!(" AND utterances_fts MATCH ?{n}"));
        sql.person_filter(q, "u");
        sql.meeting_filters(q, voices)?;
        sql.push(") SELECT uid, score, started, mid, st, seg FROM hits WHERE 1 = 1");
        match after {
            None => {}
            Some(PageKey::RankedUtterance {
                score,
                started,
                meeting,
                start,
                segment,
                row,
            }) => {
                let condition = after_sql(
                    vec![
                        ("score", Dir::Asc, real(*score)),
                        ("started", Dir::Desc, Value::Text(started.clone())),
                        ("mid", Dir::Asc, Value::Text(meeting.as_str().to_owned())),
                        ("st", Dir::Asc, real(*start)),
                        ("seg", Dir::Asc, Value::Integer(*segment)),
                        ("uid", Dir::Asc, Value::Integer(*row)),
                    ],
                    |v| sql.bind(v),
                );
                sql.push(&format!(" AND {condition}"));
            }
            Some(_) => return Err(invalid_key()),
        }
        sql.push(" ORDER BY score, started DESC, mid, st, seg, uid");
        sql.limit(Some(take));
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
        let mut stmt = self
            .conn
            .prepare(&format!(
                "{}snippet(utterances_fts, 0, '{MARK_START}', '{MARK_END}', '{ELLIPSIS}', {SNIPPET_TOKENS})
                 FROM utterances_fts JOIN utterances u ON u.id = utterances_fts.rowid{}
                 WHERE utterances_fts MATCH ?1 AND utterances_fts.rowid = ?2",
                hit_columns(labels),
                hit_joins(labels, "meetings"),
            ))
            .map_err(db)?;
        let mut out = Vec::with_capacity(keys.len());
        for (uid, score, started, mid, start, segment) in keys {
            let raw = stmt
                .query_row(params![text, uid], raw_hit)
                .optional()
                .map_err(db)?
                .ok_or_else(|| {
                    Error::Internal("index: a ranked utterance left its snapshot".into())
                })?;
            let (hit, _) = to_hit(raw)?;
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

    /// Up to `take` hits of the fused (semantic or hybrid) ranking after
    /// `after`.
    fn fused_page_rows(
        &self,
        q: &SearchQuery,
        after: Option<&PageKey>,
        take: usize,
        voices: &MeetingVoices,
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
        let mut out = Vec::new();
        for (key, fused) in self.fused_ranking(q, voices)? {
            if out.len() == take {
                break;
            }
            if after
                .as_ref()
                .is_some_and(|a| key.cmp_rank(a) != Ordering::Greater)
            {
                continue;
            }
            if let Some(hit) = self.fused_hit(q, &key.window, fused)? {
                out.push((hit, key.page_key()));
            }
        }
        Ok(out)
    }

    /// Every window of the semantic or hybrid ranking, best first.
    fn fused_ranking(
        &self,
        q: &SearchQuery,
        voices: &MeetingVoices,
    ) -> Result<Vec<(FusedKey, Fused)>> {
        let semantic = match (&q.query_vector, q.mode) {
            (Some(v), _) => self.semantic_windows(q, v, voices)?,
            (None, SearchMode::Semantic) => {
                return Err(Error::InvalidInput(
                    "semantic search needs the query's text embedding".into(),
                ));
            }
            (None, _) => Vec::new(),
        };
        let keyword = match (q.mode, text_match(q)) {
            (SearchMode::Hybrid, Ok(Some(text))) => {
                self.keyword_hits(q, Some(&text), Some(KEYWORD_CANDIDATES), voices)?
            }
            _ => Vec::new(),
        };
        Ok(fuse(keyword, semantic))
    }

    /// Keyword (or, without text, listing) hits with their window IDs.
    fn keyword_hits(
        &self,
        q: &SearchQuery,
        text: Option<&str>,
        limit: Option<usize>,
        voices: &MeetingVoices,
    ) -> Result<Vec<(SearchHit, String)>> {
        let labels = self.version >= LABELS_VERSION;
        let mut sql = Sql::new(hit_columns(labels));
        if text.is_some() {
            sql.push(&format!(
                "snippet(utterances_fts, 0, '{MARK_START}', '{MARK_END}', '{ELLIPSIS}', {SNIPPET_TOKENS})
                 FROM utterances_fts JOIN utterances u ON u.id = utterances_fts.rowid"
            ));
        } else {
            sql.push("u.text FROM utterances u");
        }
        sql.push(&hit_joins(labels, self.dated_meetings()));
        sql.push(" WHERE 1 = 1");
        if let Some(text) = text {
            let n = sql.bind(text.to_owned());
            sql.push(&format!(" AND utterances_fts MATCH ?{n}"));
        }
        sql.person_filter(q, "u");
        sql.meeting_filters(q, voices)?;
        if text.is_some() {
            sql.push(" ORDER BY bm25(utterances_fts), m.started_unix DESC, m.id, u.start_s, u.segment_id, u.id");
        } else {
            sql.push(" ORDER BY m.started_unix DESC, m.id, u.start_s, u.segment_id, u.id");
        }
        sql.limit(limit);

        let mut stmt = self.conn.prepare(&sql.text).map_err(db)?;
        let rows: Vec<RawHit> = stmt
            .query_map(params_from_iter(sql.params.iter()), raw_hit)
            .map_err(db)?
            .collect::<rusqlite::Result<_>>()
            .map_err(db)?;
        rows.into_iter().map(to_hit).collect()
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
        if !self.vectors {
            return Ok(Vec::new());
        }
        let mut query = v.vector.clone();
        normalize(&mut query);
        if query.is_empty() || query.iter().any(|x| !x.is_finite()) {
            return Ok(Vec::new());
        }
        let meetings = self.dated_meetings();
        let mut sql = Sql::new(format!(
            "SELECT w.id, v.vector FROM windows w
             JOIN {meetings} m ON m.id = w.meeting_id
             JOIN vec.vectors v ON v.model = ?1 AND v.text_sha256 = w.text_sha256
             WHERE 1 = 1",
        ));
        sql.bind(v.model.clone());
        sql.person_filter(q, "w");
        sql.meeting_filters(q, voices)?;

        let mut stmt = self.conn.prepare(&sql.text).map_err(db)?;
        let mut rows = stmt
            .query(params_from_iter(sql.params.iter()))
            .map_err(db)?;
        let mut scored: Vec<(String, f32)> = Vec::new();
        while let Some(row) = rows.next().map_err(db)? {
            let blob = row
                .get_ref(1)
                .map_err(db)?
                .as_blob()
                .map_err(|e| bad_row("vector", e))?;
            if let Some(score) = dot_blob(blob, &query) {
                scored.push((row.get(0).map_err(db)?, score));
            }
        }
        scored.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        scored.truncate(SEMANTIC_CANDIDATES);
        Ok(scored)
    }

    /// The hit a fused window is shown as: its best keyword segment, else
    /// its longest segment; scored by cosine (semantic) or fused RRF score.
    fn fused_hit(&self, q: &SearchQuery, window: &str, fused: Fused) -> Result<Option<SearchHit>> {
        let hit = match fused.hit {
            Some(hit) => Some(hit),
            None => self.longest_segment(window)?,
        };
        Ok(hit.map(|mut hit| {
            hit.score = Some(match q.mode {
                SearchMode::Semantic => f64::from(fused.cosine.unwrap_or_default()),
                _ => fused.score,
            });
            hit
        }))
    }

    /// The window's longest segment (its whole text as the snippet).
    fn longest_segment(&self, window: &str) -> Result<Option<SearchHit>> {
        let labels = self.version >= LABELS_VERSION;
        let sql = format!(
            "{}u.text FROM utterances u{}
             WHERE u.window_id = ?1
             ORDER BY (u.end_s - u.start_s) DESC, u.start_s, u.segment_id
             LIMIT 1",
            hit_columns(labels),
            hit_joins(labels, "meetings"),
        );
        let raw = self
            .conn
            .query_row(&sql, [window], raw_hit)
            .optional()
            .map_err(db)?;
        raw.map(|r| to_hit(r).map(|(h, _)| h)).transpose()
    }

    /// Whether the attached vector cache holds any vector of `model`.
    pub fn has_vectors(&self, model: &str) -> Result<bool> {
        if !self.vectors {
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

    /// Every distinct window text hash in the index.
    pub fn text_hashes(&self) -> Result<HashSet<String>> {
        text_hashes(&self.conn)
    }

    /// Distinct non-empty window texts (of one meeting, or all) without a
    /// vector for `model` in the attached cache; every text when the cache
    /// is not attached. Texts are rebuilt from the utterances with
    /// [`window_text`] and checked against their stored hash.
    pub fn pending_windows(
        &self,
        model: &str,
        meeting: Option<&MeetingId>,
    ) -> Result<Vec<PendingWindow>> {
        let mut sql = Sql::new(
            "SELECT w.meeting_id, w.id, w.text_sha256, u.text FROM windows w
             JOIN utterances u ON u.window_id = w.id",
        );
        let empty = sql.bind(sha256_hex(b""));
        sql.push(&format!(" WHERE w.text_sha256 <> ?{empty}"));
        if let Some(id) = meeting {
            let n = sql.bind(id.as_str().to_owned());
            sql.push(&format!(" AND w.meeting_id = ?{n}"));
        }
        if self.vectors {
            let n = sql.bind(model.to_owned());
            sql.push(&format!(
                " AND NOT EXISTS (SELECT 1 FROM vec.vectors v
                                  WHERE v.model = ?{n} AND v.text_sha256 = w.text_sha256)"
            ));
        }
        sql.push(" ORDER BY w.meeting_id, w.id, u.start_s, u.segment_id");

        type Raw = (String, String, String, String);
        let rows: Vec<Raw> = {
            let mut stmt = self.conn.prepare(&sql.text).map_err(db)?;
            stmt.query_map(params_from_iter(sql.params.iter()), |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })
            .map_err(db)?
            .collect::<rusqlite::Result<_>>()
            .map_err(db)?
        };

        let mut out = Vec::new();
        let mut seen = HashSet::new();
        let mut i = 0;
        while i < rows.len() {
            let (meeting, window, hash, _) = &rows[i];
            let mut j = i;
            while j < rows.len() && rows[j].1 == *window {
                j += 1;
            }
            let text = window_text(rows[i..j].iter().map(|r| r.3.as_str()));
            // A window whose utterances no longer give its hash (duplicate
            // segment IDs) is skipped rather than cached under a wrong key.
            if sha256_hex(text.as_bytes()) == *hash && seen.insert(hash.clone()) {
                out.push(PendingWindow {
                    meeting_id: meeting_id(meeting)?,
                    text_sha256: hash.clone(),
                    text,
                });
            }
            i = j;
        }
        Ok(out)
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

    /// Searches the name, aliases, emails, company and role of indexed people.
    /// Each folded word must appear in at least one field. Returns only display fields.
    pub fn search_people_page(
        &self,
        text: &str,
        page_size: usize,
        after: Option<&CatalogCursor>,
    ) -> Result<CatalogPage<PersonSearchHit>> {
        self.catalog_page(text, page_size, after, |terms, after, take| {
            let (name, id) = match after {
                Some(CatalogKey::Person(name, id)) => (name.as_str(), id.as_str()),
                Some(_) => return Err(invalid_key()),
                None => ("", ""),
            };
            let hue = if self.version >= PERSON_HUES_VERSION {
                "p.hue"
            } else {
                "0"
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
                    "SELECT p.name_fold, p.id, p.name, p.is_self, {hue}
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

    /// Searches distinct tags by whole folded words, with their meeting counts.
    pub fn search_tags_page(
        &self,
        text: &str,
        page_size: usize,
        after: Option<&CatalogCursor>,
    ) -> Result<CatalogPage<(String, u32)>> {
        self.catalog_page(text, page_size, after, |terms, after, take| {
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

    fn catalog_page<T>(
        &self,
        text: &str,
        page_size: usize,
        after: Option<&CatalogCursor>,
        rows: impl FnOnce(&str, Option<&CatalogKey>, i64) -> Result<Vec<(T, CatalogKey)>>,
    ) -> Result<CatalogPage<T>> {
        if !(1..=MAX_PAGE_SIZE).contains(&page_size) {
            return Err(Error::InvalidInput(format!(
                "page size must be 1 to {MAX_PAGE_SIZE}, not {page_size}"
            )));
        }
        let folded = fold_search_text(text);
        let terms: BTreeSet<_> = search_words(&folded).collect();
        let terms = serde_json::to_string(&terms)
            .map_err(|error| Error::Internal(format!("search terms: {error}")))?;
        self.conn
            .create_scalar_function(
                "search_has_word",
                2,
                FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
                |args| {
                    let field = fold_search_text(args.get_raw(0).as_str()?);
                    let term = args.get_raw(1).as_str()?;
                    Ok(search_words(&field).any(|word| word == term))
                },
            )
            .map_err(db)?;
        self.read_snapshot(|| {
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
            let mut rows = if terms == "[]" {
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
        self.read_snapshot(|| {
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
        self.read_snapshot(|| {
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
        self.read_snapshot(|| {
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
        let mut tags = self.tags_stmt()?;
        let fallback = self.import_kind_fallback()?;
        let mut details = MeetingDetailStatements::new(self, voices, fallback.as_ref())?;
        rows.into_iter()
            .map(|raw| meeting_hit(&self.conn, &mut tags, &mut details, raw))
            .collect()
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
            self.read_snapshot(|| {
                let revision = self.read_revision()?;
                let voices = match &mut cached {
                    Some((previous, voices)) if *previous == revision => &*voices,
                    _ => &cached.insert((revision, MeetingVoices::read(self, q)?)).1,
                };
                self.read_page(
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
                    |after, take| self.meeting_page_rows(q, after, take, voices),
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
        let mut tags = self.tags_stmt()?;
        let fallback = self.import_kind_fallback()?;
        let mut details = MeetingDetailStatements::new(self, voices, fallback.as_ref())?;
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
            let rows: Vec<(MeetingRaw, String)> = {
                let mut stmt = self.conn.prepare(&sql.text).map_err(db)?;
                stmt.query_map(params_from_iter(sql.params.iter()), |r| {
                    Ok((meeting_raw(r)?, r.get(11)?))
                })
                .map_err(db)?
                .collect::<rusqlite::Result<_>>()
                .map_err(db)?
            };
            return rows
                .into_iter()
                .map(|(raw, started)| {
                    let hit = meeting_hit(&self.conn, &mut tags, &mut details, raw)?;
                    let key = PageKey::Meeting {
                        started,
                        id: hit.meeting_id.clone(),
                    };
                    Ok((hit, key))
                })
                .collect();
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
        let mut out = Vec::with_capacity(keys.len());
        for (row, score, started, mid) in keys {
            let raw = stmt
                .query_row(params![text, row], meeting_raw)
                .optional()
                .map_err(db)?
                .ok_or_else(|| {
                    Error::Internal("index: a ranked meeting left its snapshot".into())
                })?;
            let key = PageKey::RankedMeeting {
                score: score.to_bits(),
                started,
                id: meeting_id(&mid)?,
                row,
            };
            out.push((meeting_hit(&self.conn, &mut tags, &mut details, raw)?, key));
        }
        Ok(out)
    }

    fn tags_stmt(&self) -> Result<rusqlite::Statement<'_>> {
        self.conn
            .prepare("SELECT tag FROM tags WHERE meeting_id = ?1 ORDER BY tag_fold")
            .map_err(db)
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
        let mut stmt = self
            .conn
            .prepare(
                "SELECT meeting_id, check_evidence FROM speakers WHERE check_evidence IS NOT NULL",
            )
            .map_err(db)?;
        let mut rows = stmt.query([]).map_err(db)?;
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

    pub(crate) fn identity_check_evidence_for_person(
        &self,
        person: &PersonId,
        pending: &BTreeSet<MeetingId>,
    ) -> Result<Vec<CheckEvidence>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT meeting_id, check_evidence FROM speakers
                 WHERE person_id = ?1 AND check_evidence IS NOT NULL",
            )
            .map_err(db)?;
        let mut rows = stmt.query([person.as_str()]).map_err(db)?;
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
        self.review_meeting_ids(
            "SELECT id FROM meetings WHERE has_live_review = 1 OR has_live_naming = 1",
        )
    }

    pub(crate) fn dismissed_meeting_ids(&self) -> Result<Vec<MeetingId>> {
        self.review_meeting_ids("SELECT DISTINCT meeting_id FROM speakers WHERE json_extract(review_evidence, '$[0].dismissed') = 1")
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

    fn review_meeting_ids(&self, sql: &str) -> Result<Vec<MeetingId>> {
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

    /// Every indexed person by name, with meeting count and talk time.
    pub fn list_people(&self) -> Result<Vec<PersonSummary>> {
        self.read_snapshot(|| self.list_people_in_snapshot())
    }

    fn list_people_in_snapshot(&self) -> Result<Vec<PersonSummary>> {
        type Raw = (
            String,
            String,
            bool,
            i64,
            f64,
            i64,
            Option<String>,
            Option<String>,
        );
        let hue = if self.version >= PERSON_HUES_VERSION {
            "p.hue"
        } else {
            "0"
        };
        let (company, role) = if self.version >= PERSON_CRM_VERSION {
            ("p.company", "p.role")
        } else {
            ("NULL", "NULL")
        };
        let rows: Vec<Raw> = {
            let mut stmt = self
                .conn
                .prepare(&format!(
                    "SELECT p.id, p.name, p.is_self,
                            (SELECT count(DISTINCT s.meeting_id) FROM speakers s
                             WHERE s.person_id = p.id AND s.assignment IN ('confirmed', 'auto')),
                            (SELECT coalesce(sum(s.talk_s), 0.0) FROM speakers s
                             WHERE s.person_id = p.id AND s.assignment IN ('confirmed', 'auto')),
                            {hue}, {company}, {role}
                     FROM people p ORDER BY p.name_fold, p.id",
                ))
                .map_err(db)?;
            stmt.query_map([], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                ))
            })
            .map_err(db)?
            .collect::<rusqlite::Result<_>>()
            .map_err(db)?
        };
        let mut aliases = self
            .conn
            .prepare("SELECT alias FROM person_aliases WHERE person_id = ?1 ORDER BY rowid")
            .map_err(db)?;
        let mut emails = self
            .conn
            .prepare("SELECT email FROM person_emails WHERE person_id = ?1 ORDER BY rowid")
            .map_err(db)?;
        rows.into_iter()
            .map(
                |(id, name, is_self, meetings, talk_s, hue, company, role)| {
                    let aliases = aliases
                        .query_map([&id], |r| r.get(0))
                        .map_err(db)?
                        .collect::<rusqlite::Result<_>>()
                        .map_err(db)?;
                    let emails = emails
                        .query_map([&id], |r| r.get(0))
                        .map_err(db)?
                        .collect::<rusqlite::Result<_>>()
                        .map_err(db)?;
                    let id = PersonId::parse(&id).map_err(|e| bad_row("person ID", e))?;
                    let hue = person_hue(&id, hue);
                    Ok(PersonSummary {
                        id,
                        name,
                        is_self,
                        aliases,
                        emails,
                        company,
                        role,
                        hue,
                        meetings: as_u32(meetings)?,
                        talk_s,
                    })
                },
            )
            .collect()
    }

    /// Every indexed meeting, newest first.
    pub fn meeting_ids(&self) -> Result<Vec<MeetingId>> {
        let mut stmt = self
            .conn
            .prepare(&format!(
                "SELECT id FROM {} ORDER BY started_unix DESC, id",
                self.dated_meetings()
            ))
            .map_err(db)?;
        let ids: Vec<String> = stmt
            .query_map([], |r| r.get(0))
            .map_err(db)?
            .collect::<rusqlite::Result<_>>()
            .map_err(db)?;
        ids.iter().map(|s| meeting_id(s)).collect()
    }

    /// The meetings person `id` is related to, newest first (then by ID),
    /// each with how: a candidate list for reading the meetings' files,
    /// which decide (an index row never names anyone by itself).
    /// [`PersonRelation::LiveReview`] only says a live decision awaiting
    /// review targets the person, never that a line or speaker is theirs.
    ///
    /// Refused (`schema`, "run `broscribe index rebuild`") while the index
    /// holds rows written before it recorded relations: a layout older than
    /// 8 that a read-only open could not upgrade, or one upgraded in place
    /// and not rebuilt since ([`Index::health`] reports it
    /// [`super::IndexDatabase::Outdated`] and asks for the rebuild). An empty
    /// answer is then never passed off as current.
    pub fn person_meeting_candidates(&self, id: &PersonId) -> Result<Vec<PersonMeetingCandidate>> {
        self.read_snapshot(|| {
            if self.version < RELATIONS_VERSION
                || super::schema::relations_rebuild_required(&self.conn)?
            {
                return Err(Error::Schema(
                    "the index predates its person relations; run `broscribe index rebuild`".into(),
                ));
            }
            let meetings = self.dated_meetings();
            let rows: Vec<(String, String, String)> = {
                let mut stmt = self
                    .conn
                    .prepare(&format!(
                        "SELECT r.meeting_id, m.started_at, r.relation
                         FROM person_meetings r JOIN {meetings} m ON m.id = r.meeting_id
                         WHERE r.person_id = ?1
                         ORDER BY m.started_unix DESC, r.meeting_id",
                    ))
                    .map_err(db)?;
                stmt.query_map([id.as_str()], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                    .map_err(db)?
                    .collect::<rusqlite::Result<_>>()
                    .map_err(db)?
            };
            let mut out: Vec<PersonMeetingCandidate> = Vec::new();
            for (meeting, started, relation) in rows {
                let relation: PersonRelation = parse_enum(relation)?;
                match out.last_mut() {
                    Some(last) if last.meeting_id.as_str() == meeting => {
                        last.relations.push(relation);
                    }
                    _ => out.push(PersonMeetingCandidate {
                        meeting_id: meeting_id(&meeting)?,
                        started_at: timestamp(&started)?,
                        relations: vec![relation],
                    }),
                }
            }
            for candidate in &mut out {
                candidate.relations.sort();
            }
            Ok(out)
        })
    }
}
