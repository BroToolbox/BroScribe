//! Generated-content rows (plan M2 §2, §9.5, §10.2, §10.11; design §7.1):
//! the meeting's summary, topics, decisions and actions, its template results
//! (`template_results`, index version 6), plus `enrichment_fts` (`kind` =
//! `summary`, `decision`, `action` or `template`). That table also holds the
//! user's own words, literally: `note`, `bookmark` and the private
//! `saved_note` (Saved Notes), so every query of it names the kinds it wants.
//!
//! The tables keep the prose as stored in `meeting.json` (with `{{S#}}`
//! placeholders), except that line labels (`{{P#}}`, and `by_name` /
//! `owner_name` equal to a label) are stored as `{{<person ID>}}` through the
//! `line_people` of the enrichment or template result the text belongs to
//! (`Unknown` without an entry). The FTS rows and every value returned by
//! the queries carry the prose with the placeholders replaced by current
//! names ([`render::substitute_speakers`]). A voice without a name is a
//! [`render::voice_token`] in the FTS rows; queries write it in the reader's
//! language ([`Index::with_voice_words`]). Names come from the index's own
//! `speakers` and `people` rows, so renaming or naming refreshes them
//! without reading files.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::rc::Rc;

use chrono::{DateTime, Datelike as _, Days, FixedOffset, NaiveDate};
use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension, params, params_from_iter};
use serde::{Deserialize, Serialize};

use super::page::{
    CursorRequest, Dir, Page, PageKey, PageKind, after_sql, invalid_key, unpaged_limit,
};
use super::search::{
    CatalogCursor, CatalogKey, CatalogPage, bad_row, fts_terms, open_word, parse_enum, timestamp,
    typed_fts_query,
};
use super::{
    Index, PendingRepair, action_status_str, db, enum_str, fold, projection_json, status_source_str,
};
use crate::render::{self, PeopleLookup, VoiceWords};
use crate::schema::{ActionStatus, Assignment, Meeting, Person, Source, Speaker, StatusSource};
use crate::transcript::has_text;
use crate::{Error, MeetingId, PersonId, Result, SpeakerId};

/// Tables holding one meeting's generated-content rows (FTS excluded).
pub(super) const TABLES: &[&str] = &[
    "enrichments",
    "topics",
    "decisions",
    "actions",
    "template_results",
];

/// Which texts around the transcript [`Index::search_generated`] looks
/// through; each is a `kind` of `enrichment_fts`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GeneratedKind {
    Summary,
    Template,
    /// A note taken while recording.
    Note,
    /// A bookmark's label.
    Bookmark,
    /// The private Saved Notes: only where the user asked for them by name.
    SavedNote,
}

/// One text found by [`Index::search_generated`].
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct GeneratedHit {
    pub meeting_id: MeetingId,
    pub meeting_title: Option<String>,
    pub started_at: DateTime<FixedOffset>,
    pub kind: GeneratedKind,
    /// Tells apart the texts of one meeting, for a list that refreshes.
    #[serde(skip)]
    pub key: String,
    /// Where in the recording a note or a bookmark is, and the line there:
    /// the last one begun by then, else the first.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub at_s: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub segment_id: Option<u32>,
    /// The template's ID and name; `None` for the other kinds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub template_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub template_name: Option<String>,
    /// The transcript, its names or the date changed after it was written.
    pub stale: bool,
    /// The matching passage on one line, names substituted, terms marked
    /// `**…**`.
    pub snippet: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionSource {
    Summary,
    Manual,
}

/// Which due dates [`ActionQuery`] keeps, in local days.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Due {
    /// From the first day to the last, both included.
    Between(NaiveDate, NaiveDate),
    /// Open and due before this day.
    OverdueOn(NaiveDate),
    Unset,
}

/// The Sunday that ends the week of `day`.
pub fn week_end(day: NaiveDate) -> NaiveDate {
    day + Days::new(6 - u64::from(day.weekday().num_days_from_monday()))
}

/// Filters of [`Index::list_actions`].
#[derive(Clone, Debug, Default)]
pub struct ActionQuery {
    pub source: Option<ActionSource>,
    /// An explicit manual assignment or a summary where the speaker is named as this person, or
    /// (without a named owner speaker) the owner is a line labelled as them
    /// or the provider's owner name is their name or an alias.
    pub owner: Option<PersonId>,
    pub status: Option<ActionStatus>,
    pub due: Option<Due>,
    /// Meeting start (or standalone creation) at or after this time.
    pub since: Option<DateTime<FixedOffset>>,
    /// Meeting start (or standalone creation) before this time.
    pub until: Option<DateTime<FixedOffset>>,
    pub meeting: Option<MeetingId>,
    /// Words the action text must contain (names substituted).
    pub text: Option<String>,
    /// As [`super::SearchQuery::prefix`].
    pub prefix: bool,
    pub limit: Option<usize>,
}

/// Filters of [`Index::list_decisions`].
#[derive(Clone, Debug, Default)]
pub struct DecisionQuery {
    /// Meetings with an enrichment topic containing this (case-insensitive).
    pub topic: Option<String>,
    pub since: Option<DateTime<FixedOffset>>,
    pub until: Option<DateTime<FixedOffset>>,
    pub meeting: Option<MeetingId>,
    /// Words the decision text must contain (names substituted).
    pub text: Option<String>,
    /// As [`super::SearchQuery::prefix`].
    pub prefix: bool,
    pub limit: Option<usize>,
}

/// One action item with names resolved.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ActionItem {
    pub source: ActionSource,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    pub meeting_id: Option<MeetingId>,
    pub meeting_title: Option<String>,
    pub started_at: DateTime<FixedOffset>,
    pub action_id: String,
    /// Literal manual text, or summary text with speaker placeholders replaced by current names.
    pub text: String,
    pub owner_speaker: Option<SpeakerId>,
    /// The person the owner speaker is named as, else the line person the
    /// owner label refers to.
    pub owner_person_id: Option<PersonId>,
    /// Name shown for the owner: the speaker's label, else the provider's
    /// owner name; `None` without an owner.
    pub owner: Option<String>,
    pub due: Option<NaiveDate>,
    /// `None` for a manual action: the index does not hold its time
    /// ([`crate::manual_actions::add_times`]).
    pub at_s: Option<f64>,
    pub status: ActionStatus,
    pub status_source: StatusSource,
    pub status_updated_at: Option<DateTime<FixedOffset>>,
    /// A user-set action the latest enrichment no longer produced.
    pub stale: bool,
    /// The meeting's enrichment predates changes to its transcript
    /// (reprocessing or line attribution).
    pub enrichment_stale: bool,
}

/// One decision with names resolved.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct DecisionItem {
    pub meeting_id: MeetingId,
    pub meeting_title: Option<String>,
    pub started_at: DateTime<FixedOffset>,
    pub decision_id: String,
    pub text: String,
    pub by_speaker: Option<SpeakerId>,
    pub by_person_id: Option<PersonId>,
    pub by: Option<String>,
    pub at_s: f64,
    /// The meeting's enrichment topics.
    pub topics: Vec<String>,
    pub enrichment_stale: bool,
}

/// The `meeting_fts_rowids` kinds of a meeting's `enrichment_fts` rows:
/// generated prose, written again when a name changes, and the user's words.
const PROSE: &str = "enrichment";
const NOTES: &str = "note";

/// Adds `rows` (kind, item ID and text) to the meeting's `enrichment_fts`.
fn insert_fts_rows<T: AsRef<str>>(
    conn: &Connection,
    id: &str,
    map_kind: &str,
    rows: impl IntoIterator<Item = (&'static str, String, T)>,
) -> Result<()> {
    let mut insert = conn
        .prepare_cached(
            "INSERT INTO enrichment_fts(meeting_id, kind, item_id, text) VALUES (?1, ?2, ?3, ?4)",
        )
        .map_err(db)?;
    let mut map = conn
        .prepare_cached(
            "INSERT INTO meeting_fts_rowids(kind, meeting_id, fts_rowid) VALUES (?1, ?2, ?3)",
        )
        .map_err(db)?;
    for (kind, item, text) in rows {
        if !text.as_ref().trim().is_empty() {
            insert
                .execute(params![id, kind, item, text.as_ref()])
                .map_err(db)?;
            map.execute(params![map_kind, id, conn.last_insert_rowid()])
                .map_err(db)?;
        }
    }
    Ok(())
}

/// Writes the user's own words of the meeting, summarized or not. The item ID
/// is the place in the recording after a number that keeps two at one time apart.
fn write_notes(conn: &Connection, m: &Meeting) -> Result<()> {
    let notes = m.notes.iter().map(|n| ("note", n.at_s, &n.text));
    let marks = (m.bookmarks.iter()).filter_map(|b| Some(("bookmark", b.at_s, b.label.as_ref()?)));
    let timed = (notes.chain(marks).enumerate())
        .map(|(i, (kind, at_s, text))| (kind, format!("{i} {at_s}"), text));
    let saved = (m.notes_body.iter()).map(|text| ("saved_note", String::new(), text));
    insert_fts_rows(conn, m.id.as_str(), NOTES, timed.chain(saved))
}

/// Deletes the meeting's enrichment rows and FTS entries.
pub(super) fn delete_rows(conn: &Connection, id: &str) -> Result<()> {
    super::delete_fts_rows(conn, id, PROSE)?;
    super::delete_fts_rows(conn, id, NOTES)?;
    for table in TABLES {
        conn.execute(&format!("DELETE FROM {table} WHERE meeting_id = ?1"), [id])
            .map_err(db)?;
    }
    Ok(())
}

/// Writes the meeting's enrichment and template-result rows (its `speakers`
/// rows must already be written), their FTS entries and those of its notes.
/// Rows are deleted by the caller first. Only writers call this, and they hold the current
/// layout. Reuses caller-computed `window_rev` and `attr_rev` to avoid
/// recomputing windowing and SHA-256 per generated artifact.
pub(super) fn write_rows(
    conn: &Connection,
    m: &Meeting,
    window_rev: &str,
    attr_rev: Option<&str>,
) -> Result<()> {
    let id = m.id.as_str();
    write_notes(conn, m)?;
    let computed_attr;
    let attr = match attr_rev {
        Some(a) => a,
        None if !m.template_results.is_empty() || m.enrichment.is_some() => {
            computed_attr = crate::ops::attribution_revision(m);
            &computed_attr
        }
        None => "",
    };
    if !m.template_results.is_empty() {
        let mut stmt = conn
            .prepare_cached(
                "INSERT OR REPLACE INTO template_results(meeting_id, template_id, template_name,
                                                        stale, revision, markdown)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )
            .map_err(db)?;
        for r in &m.template_results {
            stmt.execute(params![
                id,
                r.template_id,
                r.template_name,
                crate::ops::generated_is_stale(r, || window_rev, || attr),
                r.revision,
                shown_speakers(m, &line_tokens(&r.line_people, &r.markdown)),
            ])
            .map_err(db)?;
        }
    }
    let Some(e) = &m.enrichment else {
        return refresh_fts_inner(conn, id, false);
    };
    // Speaker references are stored as the shown speaker (a grouped member's
    // group), whose `speakers` row exists.
    let lp = &e.line_people;
    let shown = |s: Option<SpeakerId>| s.map(|s| crate::ops::effective_speaker(m, s).to_string());
    let prose = |t: &str| shown_speakers(m, &line_tokens(lp, t));
    let name =
        |n: &Option<String>| line_name_token(lp, n.as_deref()).map(|t| shown_speakers(m, &t));
    let summary = prose(&e.summary);
    {
        let mut stmt = conn
            .prepare_cached(
                "INSERT INTO enrichments(meeting_id, provider, model, created_at, stale, revision, summary,
                                         requested_model, model_reported)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            )
            .map_err(db)?;
        stmt.execute(params![
            id,
            e.provider,
            e.model,
            e.created_at.to_rfc3339(),
            crate::ops::generated_is_stale(e, || window_rev, || attr),
            e.revision,
            summary,
            e.requested_model,
            e.model_reported,
        ])
        .map_err(db)?;
    }
    if !e.topics.is_empty() {
        let mut stmt = conn
            .prepare_cached(
                "INSERT OR IGNORE INTO topics(meeting_id, topic, topic_fold) VALUES (?1, ?2, ?3)",
            )
            .map_err(db)?;
        for label in &e.topics {
            let folded = fold(label);
            if !folded.is_empty() {
                stmt.execute(params![id, label.trim(), folded])
                    .map_err(db)?;
            }
        }
    }
    if !e.decisions.is_empty() {
        let mut stmt = conn
            .prepare_cached(
                "INSERT OR REPLACE INTO decisions(meeting_id, decision_id, ord, text, at_s,
                                                  by_speaker, by_name)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )
            .map_err(db)?;
        for (ord, d) in e.decisions.iter().enumerate() {
            stmt.execute(params![
                id,
                d.id,
                i64::try_from(ord).unwrap_or(i64::MAX),
                prose(&d.text),
                d.at_s,
                shown(d.by_speaker),
                name(&d.by_name),
            ])
            .map_err(db)?;
        }
    }
    if !e.actions.is_empty() {
        let mut stmt = conn
            .prepare_cached(
                "INSERT OR REPLACE INTO actions(meeting_id, action_id, ord, text, at_s, owner_speaker,
                                                owner_name, owner_name_fold, due, status,
                                                status_source, status_updated_at, stale)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            )
            .map_err(db)?;
        for (ord, a) in e.actions.iter().enumerate() {
            let owner_name = name(&a.owner_name);
            stmt.execute(params![
                id,
                a.id,
                i64::try_from(ord).unwrap_or(i64::MAX),
                prose(&a.text),
                a.at_s,
                shown(a.owner_speaker),
                owner_name,
                owner_name.as_deref().map(fold),
                a.due.map(|d| d.format("%Y-%m-%d").to_string()),
                action_status_str(a.status),
                status_source_str(a.status_source),
                a.status_updated_at.map(|t| t.to_rfc3339()),
                a.stale,
            ])
            .map_err(db)?;
        }
    }
    refresh_fts_inner(conn, id, false)
}

/// Prose with its `{{S#}}` placeholders rewritten to the shown speaker.
fn shown_speakers(m: &Meeting, text: &str) -> String {
    if m.speaker_groups.is_empty() {
        return text.to_owned();
    }
    render::map_placeholders(text, |inner| {
        let id = SpeakerId::parse(inner).ok()?;
        Some(format!("{{{{{}}}}}", crate::ops::effective_speaker(m, id)))
    })
}

/// `{{<person ID>}}`: how the index stores a line person reference.
fn person_token(person: &PersonId) -> String {
    format!("{{{{{person}}}}}")
}

/// The line person a label stands for as a token, else `Unknown`.
fn label_token(line_people: &BTreeMap<String, PersonId>, label: &str) -> String {
    line_people
        .get(label)
        .map_or_else(|| "Unknown".to_owned(), person_token)
}

/// Prose with its `{{P#}}` placeholders stored as person tokens, through
/// the `line_people` of the content it belongs to.
fn line_tokens(line_people: &BTreeMap<String, PersonId>, text: &str) -> String {
    render::map_placeholders(text, |inner| {
        render::is_line_label(inner).then(|| label_token(line_people, inner))
    })
}

/// A provider name that is a line label, stored as a person token.
fn line_name_token(line_people: &BTreeMap<String, PersonId>, name: Option<&str>) -> Option<String> {
    name.map(|n| {
        if render::is_line_label(n.trim()) {
            label_token(line_people, n.trim())
        } else {
            n.to_owned()
        }
    })
}

/// The person of a stored person token (exactly `{{<person ID>}}`).
fn token_person(s: &str) -> Option<PersonId> {
    s.strip_prefix("{{")
        .and_then(|s| s.strip_suffix("}}"))
        .and_then(|s| PersonId::parse(s).ok())
}

/// Adds every person `text` names by token to `out`.
fn token_people(text: &str, out: &mut BTreeSet<String>) {
    render::map_placeholders(text, |inner| {
        if PersonId::parse(inner).is_ok() {
            out.insert(inner.to_owned());
        }
        None
    });
}

/// Rewrites the meeting's `enrichment_fts` rows from the stored prose with
/// the speakers' current names (after naming or a person change): the
/// enrichment's summary, decisions and actions, and every template result,
/// with or without an enrichment. The user's notes are literal and stay as
/// they are. Writers only (current layout).
pub(super) fn refresh_fts(conn: &Connection, id: &str) -> Result<()> {
    refresh_fts_inner(conn, id, true)
}

pub(super) fn refresh_fts_inner(conn: &Connection, id: &str, delete_existing: bool) -> Result<()> {
    if delete_existing {
        super::delete_fts_rows(conn, id, PROSE)?;
    }
    let summary: Option<String> = conn
        .prepare_cached("SELECT summary FROM enrichments WHERE meeting_id = ?1")
        .map_err(db)?
        .query_row([id], |r| r.get(0))
        .optional()
        .map_err(db)?;
    let templates: Vec<(String, String)> = {
        let mut stmt = conn
            .prepare_cached(
                "SELECT template_id, markdown FROM template_results WHERE meeting_id = ?1",
            )
            .map_err(db)?;
        stmt.query_map([id], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(db)?
            .collect::<rusqlite::Result<_>>()
            .map_err(db)?
    };
    if summary.is_none() && templates.is_empty() {
        return Ok(());
    }
    let mut rows: Vec<(&'static str, String, String)> = Vec::new();
    if let Some(s) = summary {
        rows.push(("summary", String::new(), s));
    }
    for (kind, sql) in [
        (
            "decision",
            "SELECT decision_id, text FROM decisions WHERE meeting_id = ?1",
        ),
        (
            "action",
            "SELECT action_id, text FROM actions WHERE meeting_id = ?1",
        ),
    ] {
        let mut stmt = conn.prepare_cached(sql).map_err(db)?;
        let items: Vec<(String, String)> = stmt
            .query_map([id], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(db)?
            .collect::<rusqlite::Result<_>>()
            .map_err(db)?;
        for (item, text) in items {
            rows.push((kind, item, text));
        }
    }
    for (template, markdown) in templates {
        rows.push(("template", template, markdown));
    }
    let texts = rows.iter().map(|(_, _, text)| text.as_str());
    let names = Names::load(conn, &[id].into(), texts, render::NameStyle::Token, None)?;
    let rows = rows
        .into_iter()
        .map(|(kind, item, text)| (kind, item, names[id].substitute(&text)));
    insert_fts_rows(conn, id, PROSE, rows)
}

/// A meeting's speakers and the people they are named as or its generated
/// rows name by token, read from the index, for
/// [`render::substitute_speakers`] and [`render::speaker_label`].
struct Names {
    meeting: Meeting,
    /// Shared by the meetings loaded together.
    people: Rc<PeopleLookup>,
    style: render::NameStyle,
    /// Written for each [`render::voice_token`]; `None` leaves them.
    words: Option<VoiceWords>,
}

impl Names {
    /// The names of each meeting in `ids`, read together. `texts`: the rows'
    /// prose and stored names, whose person tokens (line references) are
    /// resolved too. `words`: for the voice tokens that `style` can write;
    /// `None` leaves them, as the FTS rows store them.
    fn load<'t>(
        conn: &Connection,
        ids: &BTreeSet<&str>,
        texts: impl IntoIterator<Item = &'t str>,
        style: render::NameStyle,
        words: Option<&VoiceWords>,
    ) -> Result<HashMap<String, Self>> {
        let mut meetings = HashMap::with_capacity(ids.len());
        for &id in ids {
            let parsed = MeetingId::parse(id).map_err(|e| bad_row("meeting ID", e))?;
            let meeting = Meeting::new(parsed, Source::Import, crate::schema::now());
            meetings.insert(id.to_owned(), meeting);
        }
        let mut person_ids = BTreeSet::new();
        for text in texts {
            token_people(text, &mut person_ids);
        }
        let ids = projection_json(ids)?;
        let mut stmt = conn
            .prepare_cached(
                "SELECT meeting_id, speaker_id, person_id, assignment, track FROM speakers
                 WHERE meeting_id IN (SELECT value FROM json_each(?1))
                 ORDER BY meeting_id, speaker_id",
            )
            .map_err(db)?;
        let mut rows = stmt.query([&ids]).map_err(db)?;
        while let Some(r) = rows.next().map_err(db)? {
            let speaker: String = r.get(1).map_err(db)?;
            let person: Option<String> = r.get(2).map_err(db)?;
            let track: String = r.get(4).map_err(db)?;
            let mut s = Speaker::new(
                SpeakerId::parse(&speaker).map_err(|e| bad_row("speaker ID", e))?,
                &track,
            );
            s.person_id = person
                .as_deref()
                .map(|p| PersonId::parse(p).map_err(|e| bad_row("person ID", e)))
                .transpose()?;
            s.assignment = parse_enum::<Assignment>(r.get(3).map_err(db)?)?;
            person_ids.extend(person);
            if let Some(m) = meetings.get_mut(&r.get::<_, String>(0).map_err(db)?) {
                m.speakers.push(s);
            }
        }
        let mut stmt = conn
            .prepare_cached(
                "SELECT id, setup FROM meetings WHERE id IN (SELECT value FROM json_each(?1))",
            )
            .map_err(db)?;
        let mut rows = stmt.query([&ids]).map_err(db)?;
        while let Some(r) = rows.next().map_err(db)? {
            if let Some(m) = meetings.get_mut(&r.get::<_, String>(0).map_err(db)?) {
                m.setup = r.get(1).map_err(db)?;
            }
        }
        let mut stmt = conn
            .prepare_cached(
                "SELECT id, name, is_self FROM people
                 WHERE id IN (SELECT value FROM json_each(?1))",
            )
            .map_err(db)?;
        let mut rows = stmt.query([projection_json(&person_ids)?]).map_err(db)?;
        let mut people = Vec::with_capacity(person_ids.len());
        while let Some(r) = rows.next().map_err(db)? {
            let id: String = r.get(0).map_err(db)?;
            let mut p = Person::new(
                PersonId::parse(&id).map_err(|e| bad_row("person ID", e))?,
                r.get::<_, String>(1).map_err(db)?,
            );
            p.is_self = r.get(2).map_err(db)?;
            people.push(p);
        }
        let people = Rc::new(PeopleLookup::new(people));
        Ok(meetings
            .into_iter()
            .map(|(id, meeting)| {
                let people = people.clone();
                let names = Self {
                    meeting,
                    people,
                    style,
                    words: words.cloned(),
                };
                (id, names)
            })
            .collect())
    }

    /// Stored prose has line labels as person tokens already: no label map.
    fn substitute(&self, text: &str) -> String {
        self.written(render::substitute_speakers_as(
            &self.meeting,
            &BTreeMap::new(),
            text,
            &self.people,
            self.style,
        ))
    }

    fn written(&self, text: String) -> String {
        match &self.words {
            Some(words) => words.expand(&text),
            None => text,
        }
    }

    /// The person a speaker is named as (`confirmed` or `auto`), else the
    /// line person a stored owner token names.
    fn person(&self, speaker: Option<SpeakerId>, name: Option<&str>) -> Option<PersonId> {
        match speaker.and_then(|s| self.meeting.speaker(s)) {
            Some(s) => s.named_person().cloned(),
            None => name.and_then(token_person),
        }
    }

    /// The speaker's label when it exists in the meeting, else `fallback`
    /// with its placeholders (a line person token) substituted.
    fn label(&self, speaker: Option<SpeakerId>, fallback: Option<String>) -> Option<String> {
        match speaker.filter(|s| self.meeting.speaker(*s).is_some()) {
            Some(s) => Some(self.written(render::speaker_label_as(
                &self.meeting,
                Some(s),
                &self.people,
                self.style,
            ))),
            None => fallback
                .filter(|n| !n.trim().is_empty())
                .map(|n| self.substitute(&n)),
        }
    }
}

/// What a voice without a name is called in the app's languages. Prose can
/// also spell it `Speaker N`.
const VOICE_WORDS: &[&str] = &["voice", "speaker", "voz", "voix"];
const UNKNOWN_WORDS: &[&str] = &["unknown", "desconhecido", "inconnu"];
const MICROPHONE_WORDS: &[&str] = &["mic", "microfone", "micro"];

/// The full-text query for `text`. A voice without a name matches its
/// [`render::voice_token`] in any language, and the same words in copied
/// prose. Word boundaries find it; SQLite handles the rest of the punctuation.
pub(super) fn label_fts_query(text: &str, prefix: bool) -> Option<String> {
    let words: Vec<_> = super::search::search_word_spans(text).collect();
    let is = |word: &str, any: &[&str]| any.iter().any(|w| word.eq_ignore_ascii_case(w));
    let mut clauses = Vec::new();
    let mut tail = 0;
    for (i, &(start, name)) in words.iter().enumerate() {
        let number = words
            .get(i + 1)
            .filter(|(_, n)| is(name, VOICE_WORDS) && n.bytes().all(|b| b.is_ascii_digit()));
        if start < tail || (number.is_none() && !is(name, UNKNOWN_WORDS)) {
            continue;
        }
        let (at, last) = *number.unwrap_or(&(start, name));
        let end = at + last.len();
        let microphone = words
            .get(i + 1 + usize::from(number.is_some()))
            .filter(|(at, word)| {
                is(word, MICROPHONE_WORDS)
                    && text[end..*at].trim() == "("
                    && text[at + word.len()..].starts_with(')')
            });
        let (clause, end) = match (number, microphone) {
            (Some((_, n)), Some((at, mic))) => {
                let token = render::voice_token(n, true);
                let clause = format!(r#"("{name} {n} {mic}" OR "{token}")"#);
                (clause, at + mic.len() + 1)
            }
            (Some((_, n)), None) => {
                let token = render::voice_token(n, false);
                let clause =
                    format!(r#"("{name} {n}" OR "Voice {n}" OR "Speaker {n}" OR "{token}")"#);
                (clause, end)
            }
            (None, Some((at, mic))) => {
                let any = format!("{}m", render::VOICE_MARK);
                let clause = format!(r#"("{name} {mic}" OR "Unknown mic" OR "{any}"*)"#);
                (clause, at + mic.len() + 1)
            }
            (None, None) => continue,
        };
        clauses.extend(fts_terms(&text[tail..start], false));
        clauses.push(clause);
        tail = end;
    }
    clauses.extend(fts_terms(&text[tail..], prefix && open_word(text)));
    (!clauses.is_empty()).then(|| clauses.join(" AND "))
}

/// A snippet of Markdown marked with U+0002 and U+0003, as one line of plain
/// text marked `**…**`. The source's own `*` would read as marks; a table's
/// `|` and rules and a heading's `#` are not words.
fn marked_snippet(snippet: &str) -> String {
    let rule = |word: &str| {
        word.len() >= 2 && word.contains('-') && word.chars().all(|c| matches!(c, '-' | ':'))
    };
    let line = snippet
        .replace('*', "")
        .replace('|', " ")
        .split_whitespace()
        .filter(|word| !word.chars().all(|c| c == '#') && !rule(word))
        .collect::<Vec<_>>()
        .join(" ")
        .replace(['\u{2}', '\u{3}'], super::search::MARK_START);
    render::NameStyle::Plain.apply(&line)
}

/// Query text with its positional parameters.
pub(super) struct Sql {
    pub(super) text: String,
    pub(super) params: Vec<Value>,
}

impl Sql {
    fn bind(&mut self, v: impl Into<Value>) -> usize {
        self.params.push(v.into());
        self.params.len()
    }

    fn push(&mut self, s: &str) {
        self.text.push_str(s);
    }

    fn meeting_filters(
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

    /// Restricts item alias `x` (kind `kind`) to FTS matches of `text`; `false`
    /// when the text has no searchable term (nothing matches).
    fn text_filter(
        &mut self,
        text: Option<&str>,
        prefix: bool,
        kind: &str,
        id_column: &str,
    ) -> bool {
        let Some(text) = text else {
            return true;
        };
        let Some(q) = label_fts_query(text, prefix) else {
            return false;
        };
        let n = self.bind(q);
        let k = self.bind(kind.to_owned());
        self.push(&format!(
            " AND (x.meeting_id, x.{id_column}) IN (
                  SELECT f.meeting_id, f.item_id FROM enrichment_fts f
                  WHERE f.enrichment_fts MATCH ?{n} AND f.kind = ?{k})"
        ));
        true
    }

    fn limit(&mut self, limit: Option<usize>) {
        if let Some(limit) = limit {
            let n = self.bind(i64::try_from(limit).unwrap_or(i64::MAX));
            self.push(&format!(" LIMIT ?{n}"));
        }
    }
}

/// One row of [`action_sql`]: the item's columns, then the meeting's
/// `started_unix` and the item's `ord` (its sort key).
type ActionRow = (
    String,
    Option<String>,
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<f64>,
    String,
    String,
    Option<String>,
    bool,
    bool,
    String,
    i64,
    Option<String>,
    Option<String>,
);

/// The action rows `q` selects, without order or limit; `None` when its
/// text holds no searchable term (nothing matches).
fn action_sql(q: &ActionQuery, version: u32, meetings: &str) -> Result<Option<Sql>> {
    let mut sql = Sql {
        text: format!(
            "SELECT * FROM (
               SELECT m.id, m.title, m.started_at, x.action_id, x.text, x.owner_speaker,
                      x.owner_name, x.due, x.at_s, x.status, x.status_source,
                      x.status_updated_at, x.stale, e.stale AS enrichment_stale, m.started_unix, x.ord,
                      NULL AS owner_id, NULL AS revision
               FROM actions x
               JOIN {meetings} m ON m.id = x.meeting_id
               JOIN enrichments e ON e.meeting_id = x.meeting_id
               WHERE 1 = 1"
        ),
        params: Vec::new(),
    };
    if q.source == Some(ActionSource::Manual) {
        sql.push(" AND 0");
    }
    if let Some(owner) = &q.owner {
        let n = sql.bind(owner.as_str().to_owned());
        // A written name counts only while it names nobody else.
        sql.push(&format!(
            " AND (EXISTS (SELECT 1 FROM speakers s WHERE s.meeting_id = x.meeting_id
                    AND s.speaker_id = x.owner_speaker AND s.person_id = ?{n}
                    AND s.assignment IN ('confirmed', 'auto'))
               OR (NOT EXISTS (SELECT 1 FROM speakers s WHERE s.meeting_id = x.meeting_id
                    AND s.speaker_id = x.owner_speaker AND s.person_id IS NOT NULL
                    AND s.assignment IN ('confirmed', 'auto'))
                   AND (x.owner_name = '{{{{' || ?{n} || '}}}}'
                        OR (x.owner_name_fold IN (
                            SELECT name_fold FROM people WHERE id = ?{n}
                            UNION SELECT alias_fold FROM person_aliases
                            WHERE person_id = ?{n})
                          AND NOT EXISTS (SELECT 1 FROM people o
                            WHERE o.name_fold = x.owner_name_fold AND o.id <> ?{n})
                          AND NOT EXISTS (SELECT 1 FROM person_aliases o
                            WHERE o.alias_fold = x.owner_name_fold AND o.person_id <> ?{n})))))"
        ));
    }
    if !sql.text_filter(q.text.as_deref(), q.prefix, "action", "action_id") {
        return Ok(None);
    }
    if version >= super::schema::MANUAL_ACTIONS_VERSION && q.source != Some(ActionSource::Summary) {
        sql.push(&format!(
            " UNION ALL
            SELECT coalesce(m.id,''), m.title, coalesce(m.started_at,x.created_at),
                   x.action_id, x.text, NULL, {}, x.due, NULL, x.status, 'user',
                   x.status_updated_at, 0, 0, coalesce(m.started_unix,x.created_key), 0,
                   x.owner_person_id, x.revision
            FROM manual_actions x
            LEFT JOIN meetings m ON m.id=x.meeting_id
            LEFT JOIN people p ON p.id=x.owner_person_id WHERE 1=1",
            super::search::display_name_sql("p")
        ));
        if let Some(owner) = &q.owner {
            let n = sql.bind(owner.as_str().to_owned());
            sql.push(&format!(" AND x.owner_person_id = ?{n}"));
        }
        if let Some(meeting) = &q.meeting {
            // Uses the index; the filter on `m.id` below still decides.
            let n = sql.bind(meeting.as_str().to_owned());
            sql.push(&format!(" AND x.meeting_id = ?{n}"));
        }
        if let Some(text) = &q.text {
            let Some(words) = typed_fts_query(text, q.prefix) else {
                return Ok(None);
            };
            let n = sql.bind(words);
            sql.push(&format!(" AND x.action_id IN (SELECT action_id FROM manual_actions_fts WHERE manual_actions_fts MATCH ?{n})"));
        }
    }
    sql.push(") m WHERE 1=1");
    if let Some(status) = &q.status {
        let n = sql.bind(enum_str(status)?);
        sql.push(&format!(" AND m.status = ?{n}"));
    }
    match q.due {
        Some(Due::Between(first, last)) => {
            let (first, last) = (sql.bind(first.to_string()), sql.bind(last.to_string()));
            sql.push(&format!(" AND m.due BETWEEN ?{first} AND ?{last}"));
        }
        Some(Due::OverdueOn(day)) => {
            let n = sql.bind(day.to_string());
            sql.push(&format!(" AND m.status = 'open' AND m.due < ?{n}"));
        }
        Some(Due::Unset) => sql.push(" AND m.due IS NULL"),
        None => {}
    }
    sql.meeting_filters(q.since.as_ref(), q.until.as_ref(), q.meeting.as_ref());
    Ok(Some(sql))
}

type DecisionRow = (
    String,
    Option<String>,
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    f64,
    bool,
);

impl Index {
    /// What `provider`'s requested models last resolved to: for each
    /// requested model (`None`: the provider's default), the model reported
    /// by the newest enrichment with a reported model. Records without one
    /// (requested model only, or written before models were reported) are
    /// ignored.
    pub fn resolved_models(&self, provider: &str) -> Result<BTreeMap<Option<String>, String>> {
        let mut out: BTreeMap<Option<String>, (DateTime<FixedOffset>, String)> = BTreeMap::new();
        let mut stmt = self
            .conn
            .prepare(
                "SELECT requested_model, model, created_at FROM enrichments
                 WHERE provider = ?1 AND model_reported = 1 AND model IS NOT NULL",
            )
            .map_err(db)?;
        let rows = stmt
            .query_map([provider], |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })
            .map_err(db)?;
        for row in rows {
            let (requested, model, created_at) = row.map_err(db)?;
            // Offsets may differ between rows: compare instants, not text.
            let at = timestamp(&created_at)?;
            match out.get(&requested) {
                Some((newest, _)) if *newest >= at => {}
                _ => {
                    out.insert(requested, (at, model));
                }
            }
        }
        Ok(out.into_iter().map(|(k, (_, m))| (k, m)).collect())
    }

    /// The texts of `kinds` matching `text` (keyword search, generated prose
    /// with current names), best match first; at most `limit`. `prefix`: the
    /// last word may still be being typed. Empty for text without a
    /// searchable term. The user's own words of a meeting that waits for a
    /// repair are left out: they may be gone from its files
    /// ([`Self::generated_incomplete`]).
    pub fn search_generated(
        &self,
        kinds: &[GeneratedKind],
        text: &str,
        prefix: bool,
        limit: Option<usize>,
    ) -> Result<Vec<GeneratedHit>> {
        let before = self.unindexed()?;
        let rows = self.read_snapshot_without_vectors(|| {
            self.generated_rows(kinds, text, prefix, None, limit, before)
        })?;
        Ok(rows.into_iter().map(|(hit, _)| hit).collect())
    }

    /// Whether [`Self::search_generated`] can have missed a text: the index is
    /// of an older layout, or meetings or people wait to be indexed. Ask after
    /// the search: what it left out counts, also when it is repaired by now.
    pub fn generated_incomplete(&self) -> Result<bool> {
        self.unindexed()?;
        Ok(self.missed.get())
    }

    /// What waits to be indexed, noted for [`Self::generated_incomplete`].
    fn unindexed(&self) -> Result<PendingRepair> {
        use super::schema::{MEETINGS_BACKFILL, NOTES_VERSION, has_mark, review_rebuild_required};
        // The marks first: what an upgrade could not read is listed before
        // they go.
        let upgrading = self.version < NOTES_VERSION
            || review_rebuild_required(&self.conn)?
            || has_mark(&self.conn, MEETINGS_BACKFILL)?;
        let pending = super::read_pending(&self.lib_root)?;
        if upgrading
            || pending.rebuild
            || !(pending.meetings.is_empty() && pending.people.is_empty())
        {
            self.missed.set(true);
        }
        Ok(pending)
    }

    /// The transcript line at `at_s`: the last one begun by then, else the first.
    fn line_at(&self, meeting: &str, at_s: f64) -> Result<Option<u32>> {
        for sql in [
            "SELECT segment_id, text FROM utterances WHERE meeting_id = ?1 AND start_s <= ?2
             ORDER BY start_s DESC, segment_id DESC",
            "SELECT segment_id, text FROM utterances WHERE meeting_id = ?1 AND start_s > ?2
             ORDER BY start_s, segment_id",
        ] {
            let mut stmt = self.conn.prepare_cached(sql).map_err(db)?;
            let mut rows = stmt.query(params![meeting, at_s]).map_err(db)?;
            while let Some(r) = rows.next().map_err(db)? {
                if has_text(&r.get::<_, String>(1).map_err(db)?) {
                    return r.get(0).map(Some).map_err(db);
                }
            }
        }
        Ok(None)
    }

    /// Global Search's page of [`Index::search_generated`] over every kind,
    /// the last word still being typed. It shows the user their Saved Notes.
    pub fn search_generated_page(
        &self,
        text: &str,
        page_size: usize,
        after: Option<&CatalogCursor>,
    ) -> Result<CatalogPage<GeneratedHit>> {
        use GeneratedKind::*;
        let kinds = [Summary, Template, Note, Bookmark, SavedNote];
        let before = self.unindexed()?;
        self.catalog_page(text, page_size, after, |_, after, take| {
            self.generated_rows(&kinds, text, true, after, Some(take as usize), before)
        })
    }

    pub(super) fn generated_candidates_sql(
        kinds: &[GeneratedKind],
        q: String,
        after: Option<&CatalogKey>,
        pending: &PendingRepair,
    ) -> Result<Sql> {
        let kinds = serde_json::to_string(kinds).map_err(|e| Error::Internal(e.to_string()))?;
        let mut sql = Sql {
            text: "WITH hits AS MATERIALIZED (
                     SELECT f.rowid AS fts_row, bm25(enrichment_fts) AS score,
                            f.meeting_id AS mid, f.kind AS kind, f.item_id AS item_id,
                            f.kind || ':' || f.item_id AS item
                     FROM enrichment_fts f
                     WHERE enrichment_fts MATCH ?1
                       AND f.kind IN (SELECT value FROM json_each(?2))
                       AND (f.kind IN ('summary', 'template')
                         OR (NOT ?4 AND f.meeting_id NOT IN (SELECT value FROM json_each(?3))))
                   )
                   SELECT fts_row, score, mid, kind, item_id, item FROM hits"
                .into(),
            params: vec![
                Value::Text(q),
                Value::Text(kinds),
                Value::Text(projection_json(&pending.meetings)?),
                Value::Integer(pending.rebuild.into()),
            ],
        };
        match after {
            None => {}
            Some(CatalogKey::Generated(score, meeting, item)) => {
                let condition = after_sql(
                    vec![
                        ("score", Dir::Asc, Value::Real(*score)),
                        ("mid", Dir::Asc, Value::Text(meeting.clone())),
                        ("item", Dir::Asc, Value::Text(item.clone())),
                    ],
                    |v| sql.bind(v),
                );
                sql.push(&format!(" WHERE {condition}"));
            }
            Some(_) => return Err(invalid_key()),
        }
        sql.push(" ORDER BY score, mid, item");
        Ok(sql)
    }

    /// Runs in the search's snapshot. `pending`: what waited before it. A
    /// repair can end in between, and the snapshot still has the old rows.
    fn generated_rows(
        &self,
        kinds: &[GeneratedKind],
        text: &str,
        prefix: bool,
        after: Option<&CatalogKey>,
        limit: Option<usize>,
        mut pending: PendingRepair,
    ) -> Result<Vec<(GeneratedHit, CatalogKey)>> {
        #[cfg(test)]
        super::meanwhile();
        let now = self.unindexed()?;
        pending.rebuild |= now.rebuild;
        pending.meetings.extend(now.meetings);
        let Some(q) = label_fts_query(text, prefix) else {
            return Ok(Vec::new());
        };
        // Stream narrow ranked candidates in explicit `(score, mid, item)`
        // order so selection never depends on unordered CTE scan order
        // (including under `PRAGMA reverse_unordered_selects = ON`), probing
        // `meetings`, `template_results`, and `enrichments` lazily until
        // `limit` non-orphan rows are collected.
        let sql = Self::generated_candidates_sql(kinds, q.clone(), after, &pending)?;
        if limit == Some(0) {
            return Ok(Vec::new());
        }
        struct Winner {
            fts_row: i64,
            score: f64,
            meeting: String,
            item: String,
            template_name: Option<String>,
            stale: bool,
            meeting_title: Option<String>,
            started_at: String,
        }
        let mut winners = Vec::new();
        {
            let mut stmt = self.conn.prepare(&sql.text).map_err(db)?;
            let mut rows = stmt
                .query(params_from_iter(sql.params.iter()))
                .map_err(db)?;
            let mut meeting_stmt = self
                .conn
                .prepare_cached("SELECT title, started_at FROM meetings WHERE id = ?1")
                .map_err(db)?;
            let mut template_stmt = self
                .conn
                .prepare_cached(
                    "SELECT template_name, stale FROM template_results
                     WHERE meeting_id = ?1 AND template_id = ?2",
                )
                .map_err(db)?;
            let mut summary_stmt = self
                .conn
                .prepare_cached("SELECT stale FROM enrichments WHERE meeting_id = ?1")
                .map_err(db)?;
            while let Some(r) = rows.next().map_err(db)? {
                let fts_row: i64 = r.get(0).map_err(db)?;
                let score: f64 = r.get(1).map_err(db)?;
                let meeting: String = r.get(2).map_err(db)?;
                let kind_str: String = r.get(3).map_err(db)?;
                let item_id: String = r.get(4).map_err(db)?;
                let item: String = r.get(5).map_err(db)?;
                let Some((meeting_title, started_at)): Option<(Option<String>, String)> =
                    meeting_stmt
                        .query_row([&meeting], |mr| Ok((mr.get(0)?, mr.get(1)?)))
                        .optional()
                        .map_err(db)?
                else {
                    continue;
                };
                let (template_name, stale) = match kind_str.as_str() {
                    "template" => {
                        let Some((name, stale)): Option<(String, bool)> = template_stmt
                            .query_row(params![&meeting, &item_id], |tr| {
                                Ok((tr.get(0)?, tr.get(1)?))
                            })
                            .optional()
                            .map_err(db)?
                        else {
                            continue;
                        };
                        (Some(name), stale)
                    }
                    "summary" => {
                        let Some(stale): Option<bool> = summary_stmt
                            .query_row([&meeting], |er| er.get(0))
                            .optional()
                            .map_err(db)?
                        else {
                            continue;
                        };
                        (None, stale)
                    }
                    _ => (None, false),
                };
                winners.push(Winner {
                    fts_row,
                    score,
                    meeting,
                    item,
                    template_name,
                    stale,
                    meeting_title,
                    started_at,
                });
                if limit.is_some_and(|n| winners.len() >= n) {
                    break;
                }
            }
        }
        if winners.is_empty() {
            return Ok(Vec::new());
        }
        // Fetch snippets only for the winning page's rowids, bounding the FTS
        // scan to `[min(fts_row), max(fts_row)]`.
        use super::search::{ELLIPSIS, SNIPPET_TOKENS};
        let mut min_row = i64::MAX;
        let mut max_row = i64::MIN;
        let mut rowids = Vec::with_capacity(winners.len());
        for w in &winners {
            min_row = min_row.min(w.fts_row);
            max_row = max_row.max(w.fts_row);
            rowids.push(w.fts_row);
        }
        let rowids_json =
            serde_json::to_string(&rowids).map_err(|e| Error::Internal(e.to_string()))?;
        let snippet_sql = format!(
            "SELECT f.rowid,
                    snippet(enrichment_fts, 3, char(2), char(3), '{ELLIPSIS}', {SNIPPET_TOKENS})
             FROM enrichment_fts f
             WHERE enrichment_fts MATCH ?1
               AND f.rowid BETWEEN ?2 AND ?3
               AND f.rowid IN (SELECT value FROM json_each(?4))"
        );
        let mut snippets: HashMap<i64, String> = HashMap::with_capacity(winners.len());
        {
            let mut stmt = self.conn.prepare_cached(&snippet_sql).map_err(db)?;
            let mut rows = stmt
                .query(params![q, min_row, max_row, rowids_json])
                .map_err(db)?;
            while let Some(r) = rows.next().map_err(db)? {
                snippets.insert(r.get(0).map_err(db)?, r.get(1).map_err(db)?);
            }
        }
        let words = self.voice_words.clone().unwrap_or_default();
        let mut hits = Vec::with_capacity(winners.len());
        for w in winners {
            let (kind, id) = w.item.split_once(':').unwrap_or_default();
            let kind = parse_enum(kind.to_owned())?;
            let (at_s, segment_id) = match kind {
                GeneratedKind::Note | GeneratedKind::Bookmark => {
                    let at_s = id.split_once(' ').and_then(|(_, at_s)| at_s.parse().ok());
                    let at_s: f64 = at_s.ok_or_else(|| bad_row("time", id))?;
                    (Some(at_s), self.line_at(&w.meeting, at_s)?)
                }
                _ => (None, None),
            };
            let raw_snippet = snippets.remove(&w.fts_row).unwrap_or_default();
            let snippet = marked_snippet(&raw_snippet);
            let snippet = match kind {
                GeneratedKind::Summary | GeneratedKind::Template => words.expand(&snippet),
                _ => snippet,
            };
            let hit = GeneratedHit {
                meeting_id: MeetingId::parse(&w.meeting).map_err(|e| bad_row("meeting ID", e))?,
                meeting_title: w.meeting_title,
                started_at: timestamp(&w.started_at)?,
                kind,
                key: w.item.clone(),
                at_s,
                segment_id,
                template_id: (kind == GeneratedKind::Template).then(|| id.to_owned()),
                template_name: w.template_name,
                stale: w.stale,
                snippet,
            };
            hits.push((hit, CatalogKey::Generated(w.score, w.meeting, w.item)));
        }
        Ok(hits)
    }

    /// Action items, newest meeting first, in meeting order within one.
    pub fn list_actions(&self, q: &ActionQuery) -> Result<Vec<ActionItem>> {
        self.read_snapshot_without_vectors(|| self.list_actions_in_snapshot(q))
    }

    fn list_actions_in_snapshot(&self, q: &ActionQuery) -> Result<Vec<ActionItem>> {
        let Some(mut sql) = action_sql(q, self.version, self.dated_meetings())? else {
            return Ok(Vec::new());
        };
        sql.push(" ORDER BY m.started_unix DESC, m.id, m.ord, m.action_id");
        sql.limit(q.limit);
        self.action_items(&sql)
    }

    fn action_items(&self, sql: &Sql) -> Result<Vec<ActionItem>> {
        let rows = self.action_rows(sql)?;
        let names = self.action_names(&rows)?;
        rows.into_iter()
            .map(|row| Self::action_item(&names, row))
            .collect()
    }

    /// Open actions due from `first` to `last`, both included, unassigned
    /// manual actions too.
    pub fn open_actions_due_between(
        &self,
        first: NaiveDate,
        last: NaiveDate,
    ) -> Result<Vec<ActionItem>> {
        self.list_actions(&ActionQuery {
            status: Some(ActionStatus::Open),
            due: Some(Due::Between(first, last)),
            ..Default::default()
        })
    }

    /// Count all open items for the owner, resolving names only for the preview.
    pub fn open_action_preview(
        &self,
        owner: PersonId,
        limit: usize,
    ) -> Result<(usize, Vec<ActionItem>)> {
        self.read_snapshot_without_vectors(|| {
            let query = ActionQuery {
                status: Some(ActionStatus::Open),
                owner: Some(owner),
                ..Default::default()
            };
            let Some(mut sql) = action_sql(&query, self.version, self.dated_meetings())? else {
                return Ok((0, Vec::new()));
            };
            let total = self
                .conn
                .query_row(
                    &format!("SELECT count(*) FROM ({})", sql.text),
                    params_from_iter(&sql.params),
                    |row| row.get::<_, i64>(0),
                )
                .map_err(db)?;
            sql.push(
                " ORDER BY m.due IS NULL, m.due, m.started_unix DESC, m.id, m.ord, m.action_id",
            );
            sql.limit(Some(limit));
            Ok((total as usize, self.action_items(&sql)?))
        })
    }

    /// One page of [`Index::list_actions`]: the same items in the same
    /// order, read in one snapshot. The query's `limit` must be unset.
    pub fn list_actions_page(
        &self,
        q: &ActionQuery,
        page: &CursorRequest,
    ) -> Result<Page<ActionItem>> {
        unpaged_limit(q.limit)?;
        self.read_page(
            PageKind::Actions,
            page,
            false,
            |fp| {
                fp.text(
                    "source",
                    q.source.as_ref().map(enum_str).transpose()?.as_deref(),
                );
                fp.text(
                    "manual_text",
                    q.text
                        .as_deref()
                        .and_then(|text| typed_fts_query(text, q.prefix))
                        .as_deref(),
                );
                fp.text("owner", q.owner.as_ref().map(PersonId::as_str));
                let status = q.status.as_ref().map(enum_str).transpose()?;
                fp.text("status", status.as_deref());
                fp.text("due", q.due.map(|due| format!("{due:?}")).as_deref());
                fp.date("since", q.since.as_ref());
                fp.date("until", q.until.as_ref());
                fp.text("meeting", q.meeting.as_ref().map(MeetingId::as_str));
                // As the text filter applies it; `""` matches nothing.
                let text = q
                    .text
                    .as_deref()
                    .map(|t| label_fts_query(t, q.prefix).unwrap_or_default());
                fp.text("text", text.as_deref());
                Ok(())
            },
            |after, take| {
                let Some(mut sql) = action_sql(q, self.version, self.dated_meetings())? else {
                    return Ok(Vec::new());
                };
                match after {
                    None => {}
                    Some(PageKey::Action {
                        started,
                        meeting,
                        ord,
                        action,
                    }) => {
                        let condition = after_sql(
                            vec![
                                ("m.started_unix", Dir::Desc, Value::Text(started.clone())),
                                (
                                    "m.id",
                                    Dir::Asc,
                                    Value::Text(
                                        meeting.as_ref().map_or("", MeetingId::as_str).to_owned(),
                                    ),
                                ),
                                ("m.ord", Dir::Asc, Value::Integer(*ord)),
                                ("m.action_id", Dir::Asc, Value::Text(action.clone())),
                            ],
                            |v| sql.bind(v),
                        );
                        sql.push(&format!(" AND {condition}"));
                    }
                    Some(_) => return Err(invalid_key()),
                }
                sql.push(" ORDER BY m.started_unix DESC, m.id, m.ord, m.action_id");
                sql.limit(Some(take));
                let rows = self.action_rows(&sql)?;
                let names = self.action_names(&rows)?;
                rows.into_iter()
                    .map(|row| {
                        let started = row.14.clone();
                        let ord = row.15;
                        let item = Self::action_item(&names, row)?;
                        let key = PageKey::Action {
                            started,
                            meeting: item.meeting_id.clone(),
                            ord,
                            action: item.action_id.clone(),
                        };
                        Ok((item, key))
                    })
                    .collect()
            },
        )
    }

    fn action_rows(&self, sql: &Sql) -> Result<Vec<ActionRow>> {
        let mut stmt = self.conn.prepare(&sql.text).map_err(db)?;
        stmt.query_map(params_from_iter(sql.params.iter()), |r| {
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
                r.get(11)?,
                r.get(12)?,
                r.get(13)?,
                r.get(14)?,
                r.get(15)?,
                r.get(16)?,
                r.get(17)?,
            ))
        })
        .map_err(db)?
        .collect::<rusqlite::Result<_>>()
        .map_err(db)
    }

    /// The [`Names`] the summary actions in `rows` need; manual ones need none.
    fn action_names(&self, rows: &[ActionRow]) -> Result<HashMap<String, Names>> {
        let summary = || rows.iter().filter(|row| row.17.is_none());
        self.names(
            summary().map(|row| row.0.as_str()).collect(),
            summary().flat_map(|row| [Some(row.4.as_str()), row.6.as_deref()]),
        )
    }

    fn names<'t>(
        &self,
        ids: BTreeSet<&str>,
        texts: impl Iterator<Item = Option<&'t str>>,
    ) -> Result<HashMap<String, Names>> {
        let words = self.voice_words.as_ref();
        let style = words.map_or(render::NameStyle::Json, |_| render::NameStyle::Token);
        Names::load(&self.conn, &ids, texts.flatten(), style, words)
    }

    /// The item of an [`action_sql`] row, names resolved through `names`
    /// ([`Self::action_names`] of the same rows).
    fn action_item(names: &HashMap<String, Names>, row: ActionRow) -> Result<ActionItem> {
        let (id, title, started, action_id, text, owner, owner_name, due, at_s) = (
            row.0, row.1, row.2, row.3, row.4, row.5, row.6, row.7, row.8,
        );
        let owner_speaker = owner
            .as_deref()
            .map(|s| SpeakerId::parse(s).map_err(|e| bad_row("speaker ID", e)))
            .transpose()?;
        let (source, text, owner_person_id, owner) = if row.17.is_some() {
            let person = row.16.as_deref().map(PersonId::parse).transpose()?;
            (ActionSource::Manual, text, person, owner_name)
        } else {
            let n = &names[&id];
            (
                ActionSource::Summary,
                n.substitute(&text),
                n.person(owner_speaker, owner_name.as_deref()),
                n.label(owner_speaker, owner_name),
            )
        };
        Ok(ActionItem {
            source,
            revision: row.17,
            meeting_id: (!id.is_empty())
                .then(|| MeetingId::parse(&id).map_err(|e| bad_row("meeting ID", e)))
                .transpose()?,
            meeting_title: title,
            started_at: timestamp(&started)?,
            action_id,
            text,
            owner_speaker,
            owner_person_id,
            owner,
            due: due
                .map(|d| NaiveDate::parse_from_str(&d, "%Y-%m-%d").map_err(|e| bad_row("date", e)))
                .transpose()?,
            at_s,
            status: parse_enum(row.9)?,
            status_source: parse_enum(row.10)?,
            status_updated_at: row.11.as_deref().map(timestamp).transpose()?,
            stale: row.12,
            enrichment_stale: row.13,
        })
    }

    /// Decisions, newest meeting first, in meeting order within one.
    pub fn list_decisions(&self, q: &DecisionQuery) -> Result<Vec<DecisionItem>> {
        self.read_snapshot_without_vectors(|| self.list_decisions_in_snapshot(q))
    }

    fn list_decisions_in_snapshot(&self, q: &DecisionQuery) -> Result<Vec<DecisionItem>> {
        let meetings = self.dated_meetings();
        let mut sql = Sql {
            text: format!(
                "SELECT m.id, m.title, m.started_at, x.decision_id, x.text, x.by_speaker,
                          x.by_name, x.at_s, e.stale
                   FROM decisions x
                   JOIN {meetings} m ON m.id = x.meeting_id
                   JOIN enrichments e ON e.meeting_id = x.meeting_id
                   WHERE 1 = 1"
            ),
            params: Vec::new(),
        };
        if let Some(topic) = q.topic.as_deref().map(fold).filter(|t| !t.is_empty()) {
            let n = sql.bind(topic);
            sql.push(&format!(
                " AND EXISTS (SELECT 1 FROM topics t WHERE t.meeting_id = x.meeting_id
                      AND instr(t.topic_fold, ?{n}) > 0)"
            ));
        }
        sql.meeting_filters(q.since.as_ref(), q.until.as_ref(), q.meeting.as_ref());
        if !sql.text_filter(q.text.as_deref(), q.prefix, "decision", "decision_id") {
            return Ok(Vec::new());
        }
        sql.push(" ORDER BY m.started_unix DESC, m.id, x.ord");
        sql.limit(q.limit);
        let rows: Vec<DecisionRow> = {
            let mut stmt = self.conn.prepare(&sql.text).map_err(db)?;
            stmt.query_map(params_from_iter(sql.params.iter()), |r| {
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
                ))
            })
            .map_err(db)?
            .collect::<rusqlite::Result<_>>()
            .map_err(db)?
        };
        let ids: BTreeSet<&str> = rows.iter().map(|row| row.0.as_str()).collect();
        let mut topics: HashMap<String, Vec<String>> = HashMap::new();
        {
            let mut stmt = self
                .conn
                .prepare_cached(
                    "SELECT meeting_id, topic FROM topics
                     WHERE meeting_id IN (SELECT value FROM json_each(?1))
                     ORDER BY meeting_id, rowid",
                )
                .map_err(db)?;
            let mut found = stmt.query([projection_json(&ids)?]).map_err(db)?;
            while let Some(r) = found.next().map_err(db)? {
                let meeting = r.get(0).map_err(db)?;
                let topic = r.get(1).map_err(db)?;
                topics.entry(meeting).or_default().push(topic);
            }
        }
        let names = self.names(
            ids,
            rows.iter()
                .flat_map(|row| [Some(row.4.as_str()), row.6.as_deref()]),
        )?;
        let mut out = Vec::with_capacity(rows.len());
        for (id, title, started, decision_id, text, by, by_name, at_s, stale) in rows {
            let n = &names[&id];
            let by_speaker = by
                .as_deref()
                .map(|s| SpeakerId::parse(s).map_err(|e| bad_row("speaker ID", e)))
                .transpose()?;
            out.push(DecisionItem {
                meeting_id: MeetingId::parse(&id).map_err(|e| bad_row("meeting ID", e))?,
                meeting_title: title,
                started_at: timestamp(&started)?,
                decision_id,
                text: n.substitute(&text),
                by_speaker,
                by_person_id: n.person(by_speaker, by_name.as_deref()),
                by: n.label(by_speaker, by_name),
                at_s,
                topics: topics.get(&id).cloned().unwrap_or_default(),
                enrichment_stale: stale,
            });
        }
        Ok(out)
    }
}
