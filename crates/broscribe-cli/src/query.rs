//! Filters → core queries, shared by the CLI read commands and the MCP read
//! tools so both answer the same question the same way. Each front end keeps
//! its own defaults (limits, guards) and output shape.

use std::path::Path;

use chrono::{DateTime, FixedOffset, Local, Utc};

use broscribe_core::config::Config;
use broscribe_core::export::{self, ExportDoc, ExportFormat, ExportSection};
use broscribe_core::index::{
    ActionItem, ActionQuery, ActionSource, CursorRequest, DecisionQuery, GeneratedHit,
    GeneratedKind, Index, IndexRevision, MAX_PAGE_SIZE, Page, PageCursor, SearchQuery,
};
use broscribe_core::ops;
use broscribe_core::render;
use broscribe_core::schema::{ActionStatus, Meeting};
use broscribe_core::templates::{self, Template};
use broscribe_core::transcript::TranscriptSegment;
use broscribe_core::{Error, Library, MeetingId, Result};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::args::parse_time_bound_at;

/// Adds who said one transcript segment, as core's projection decides it
/// ([`broscribe_core::transcript`]), to a front end's row: `person_id`,
/// `person_name`, `attribution` (`"line"` or `"speaker"`), the shown
/// speaker's `assignment` and, for a line correction made from a live
/// decision, `live_decision`.
pub(crate) fn provenance(s: &TranscriptSegment<'_>, row: &mut Value) {
    row["person_id"] = json!(s.person_id);
    row["person_name"] = json!(s.person_name);
    row["attribution"] = json!(s.attribution.as_str());
    row["assignment"] = json!(s.assignment);
    if s.overlapping_speech {
        row["overlapping_speech"] = json!(true);
    }
    if let Some(decision) = s.live_decision {
        row["live_decision"] = json!(decision);
    }
}

/// The page a CLI or MCP read asks for: `None` without `page_size` (an
/// unpaged read). `page_size` is 1 to [`MAX_PAGE_SIZE`]; `cursor` needs it
/// and must be one a page returned (`invalid_cursor` otherwise). A first
/// page is anchored at `now`, the instant its relative date filters resolve
/// at; a continuation keeps its first page's anchor ([`resolve_at`]).
pub(crate) fn page_request(
    page_size: Option<usize>,
    cursor: Option<&str>,
    now: DateTime<Utc>,
) -> Result<Option<CursorRequest>> {
    let Some(size) = page_size else {
        return match cursor {
            Some(_) => Err(Error::InvalidInput(
                "a cursor continues a paged read: give page_size too".into(),
            )),
            None => Ok(None),
        };
    };
    if !(1..=MAX_PAGE_SIZE).contains(&size) {
        return Err(Error::InvalidInput(format!(
            "page_size must be 1 to {MAX_PAGE_SIZE}"
        )));
    }
    Ok(Some(match cursor {
        Some(c) => CursorRequest::after(PageCursor::parse(c)?, size),
        None => CursorRequest::first_at(size, now),
    }))
}

/// The instant a read resolves its relative date filters (`30d`, `12h`)
/// at: a continued page's first-page anchor, so every page of one read sees
/// the same date window however much later it is asked for; otherwise
/// `now`.
pub(crate) fn resolve_at(page: Option<&CursorRequest>, now: DateTime<Utc>) -> DateTime<Utc> {
    page.and_then(|p| p.anchor).unwrap_or(now)
}

/// One page as the CLI and MCP show it: its rows under `key`, the index
/// `revision` it was read at and, unless it is the last page,
/// `next_cursor`.
pub(crate) fn page_value<T>(
    key: &str,
    page: Page<T>,
    row: impl FnMut(T) -> Result<Value>,
) -> Result<Value> {
    let rows = page
        .items
        .into_iter()
        .map(row)
        .collect::<Result<Vec<_>>>()?;
    Ok(rows_value(
        key,
        rows,
        Some(&page.revision),
        page.next_cursor.as_ref(),
    ))
}

/// Unpaged reads omit both paging fields, even when the list is empty.
pub(crate) fn rows_value(
    key: &str,
    rows: Vec<Value>,
    revision: Option<&IndexRevision>,
    next_cursor: Option<&PageCursor>,
) -> Value {
    let mut value = serde_json::Map::new();
    value.insert(key.to_owned(), Value::Array(rows));
    if let Some(revision) = revision {
        value.insert("revision".into(), json!(revision));
    }
    if let Some(cursor) = next_cursor {
        value.insert("next_cursor".into(), json!(cursor));
    }
    Value::Object(value)
}

/// The slice of a transcript's segments the CLI or MCP asked for.
pub(crate) struct TranscriptPage {
    pub rows: std::ops::Range<usize>,
    total: usize,
    sliced: bool,
}

impl TranscriptPage {
    pub(crate) fn new(total: usize, offset: Option<usize>, limit: Option<usize>) -> Self {
        let start = offset.unwrap_or(0).min(total);
        let end = limit.map_or(total, |n| start.saturating_add(n).min(total));
        Self {
            rows: start..end,
            total,
            sliced: offset.is_some() || limit.is_some(),
        }
    }

    /// Where the next page starts; `None` on the last one.
    pub(crate) fn next_offset(&self) -> Option<usize> {
        (self.rows.end < self.total).then_some(self.rows.end)
    }

    /// Add `total` and `next_offset`; a whole read keeps its old shape.
    pub(crate) fn describe(&self, value: &mut Value) {
        if self.sliced {
            value["total"] = json!(self.total);
            if let Some(next) = self.next_offset() {
                value["next_offset"] = json!(next);
            }
        }
    }
}

/// Filters of a meeting or utterance search, as given (unparsed).
#[derive(Debug, Default)]
pub(crate) struct SearchFilters<'a> {
    pub query: Option<&'a str>,
    pub person: Option<&'a str>,
    pub tag: Option<&'a str>,
    pub topic: Option<&'a str>,
    pub app: Option<&'a str>,
    pub source: Option<broscribe_core::schema::Source>,
    pub needs_names: Option<bool>,
    pub has_summary: Option<bool>,
    pub since: Option<&'a str>,
    pub until: Option<&'a str>,
    pub meeting: Option<&'a str>,
    pub limit: Option<usize>,
}

/// Filters of an action-item listing, as given.
#[derive(Debug, Default)]
pub(crate) struct ActionFilters<'a> {
    pub source: Option<ActionSource>,
    /// `me`, or a person ID, name, alias or e-mail.
    pub owner: Option<&'a str>,
    pub status: Option<ActionStatus>,
    pub due: Option<crate::cli::DueArg>,
    pub since: Option<&'a str>,
    pub until: Option<&'a str>,
    pub meeting: Option<&'a str>,
    pub query: Option<&'a str>,
    pub limit: Option<usize>,
}

/// Filters of a decision listing, as given.
#[derive(Debug, Default)]
pub(crate) struct DecisionFilters<'a> {
    pub topic: Option<&'a str>,
    pub since: Option<&'a str>,
    pub until: Option<&'a str>,
    pub meeting: Option<&'a str>,
    pub query: Option<&'a str>,
    pub limit: Option<usize>,
}

/// Query text, trimmed; blank text is no text.
pub(crate) fn text(query: Option<&str>) -> Option<String> {
    query
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_owned)
}

/// People-list rows (CLI `people`, MCP `list_people`): each person's index
/// summary plus `voice_samples`, the count the app's People list shows. An
/// unreadable voiceprint file counts as none and is logged by its code.
pub(crate) fn people_rows(
    lib: &Library,
    people: &[broscribe_core::index::PersonSummary],
) -> Result<Vec<(Value, usize)>> {
    people
        .iter()
        .map(|p| {
            let count = ops::voiceprint_summary(lib, &p.id).map(|summary| summary.1);
            if let Err(e) = &count {
                tracing::warn!(code = e.code(), "reading voiceprints");
            }
            let count = count.unwrap_or_default();
            let mut row = serde_json::to_value(p).map_err(|e| Error::Internal(e.to_string()))?;
            row["voice_samples"] = json!(count);
            Ok((row, count))
        })
        .collect()
}

/// The meeting's summary with current names and who produced it, for `show`
/// and `meeting_view`:
/// `model` is the one the provider reported when `model_reported`, else the
/// one requested (`null`: the provider's default); `null` without an
/// enrichment.
pub(crate) fn enrichment_view(m: &Meeting, people: &render::PeopleLookup) -> Value {
    m.enrichment.as_ref().map_or(Value::Null, |e| {
        let sources = broscribe_core::summary_sources::SummarySources::resolve(m);
        let mut view = json!({
            "summary": export::summary_text(m, people, render::NameStyle::Json),
            "provider": e.provider,
            "instructions": e.instructions,
            "tags": e.tags,
            "topics": e.topics,
            "template_id": e.template_id,
            "template_name": e.template_name,
            "model": e.model,
            "requested_model": e.requested_model,
            "model_reported": e.model_reported,
            "created_at": e.created_at,
            "can_restore": m.previous_enrichment.is_some(),
            "stale": sources.is_stale(),
        });
        // Meeting metadata must not grant access to the transcript, or to
        // text fingerprints. Resolve the IDs through the separate read tools.
        if !e.sources.is_empty() {
            view["sources"] = json!({
                "decisions": e.decisions.iter().map(|d| (&d.id, sources.decision(d)))
                    .collect::<std::collections::BTreeMap<_, _>>(),
                "actions": e.actions.iter().map(|a| {
                    let mut row = json!(sources.action(a));
                    row["user_edited"] = json!(a.is_user_edited());
                    (&a.id, row)
                }).collect::<std::collections::BTreeMap<_, _>>()
            });
        }
        view
    })
}

/// Template definitions (built-in and user, each with `auto` when it runs
/// after each meeting's summary) for `templates list` and `list_templates`;
/// with `meeting`, also that meeting's stored results, including those whose
/// definition was deleted since (`defined: false`).
pub(crate) fn templates_view(
    data_dir: &Path,
    config: &Config,
    meeting: Option<&Meeting>,
) -> Result<Value> {
    let defined = templates::list(data_dir)?;
    let rows: Vec<Value> = defined
        .iter()
        .map(|t| template_row(t, config))
        .collect::<Result<_>>()?;
    let mut value = serde_json::Map::new();
    value.insert("templates".into(), Value::Array(rows));
    let mut value = Value::Object(value);
    if let Some(m) = meeting {
        let staleness = ops::Staleness::new(m);
        let results: Vec<Value> = m
            .template_results
            .iter()
            .map(|r| {
                json!({
                    "template_id": r.template_id,
                    "template_name": r.template_name,
                    "created_at": r.created_at,
                    "stale": staleness.is_stale(r),
                    "defined": defined.iter().any(|t| t.id == r.template_id),
                })
            })
            .collect();
        value["meeting_id"] = json!(m.id);
        value["results"] = Value::Array(results);
    }
    Ok(value)
}

/// One template definition as `templates list|show` and `list_templates`
/// show it.
pub(crate) fn template_row(t: &Template, config: &Config) -> Result<Value> {
    let mut v = crate::to_value(t)?;
    v["auto"] = json!(config.templates.auto.contains(&t.id));
    v["definition_sha256"] = json!(broscribe_core::confirmation::digest(t)?);
    Ok(v)
}

/// A meeting's result for one template (`templates result`,
/// `get_template_result`): its Markdown with names filled in through the
/// result's own line attribution, and who produced it. A result outlives
/// its definition.
pub(crate) fn template_result_view(
    lib: &Library,
    meeting: &MeetingId,
    template_id: &str,
) -> Result<Value> {
    let m = lib.load_meeting_without_words(meeting)?;
    let r = m
        .template_results
        .iter()
        .find(|r| r.template_id == template_id)
        .ok_or_else(|| {
            Error::NotFound(format!(
                "a result of template {template_id:?} in meeting {meeting}"
            ))
        })?;
    let people = lib.people_lookup_for_meeting(&m)?;
    Ok(json!({
        "meeting_id": m.id,
        "template_id": r.template_id,
        "template_name": r.template_name,
        "instructions_sha256": r.instructions_sha256,
        "provider": r.provider,
        "model": r.model,
        "requested_model": r.requested_model,
        "model_reported": r.model_reported,
        "created_at": r.created_at,
        "can_restore": m.previous_template_results.contains_key(template_id),
        "stale": ops::template_is_stale(&m, r),
        // Markdown: substituted names are escaped so a name can never open
        // a heading, list, link or HTML; the template's own prose is kept.
        "markdown": render::substitute_speakers_as(
            &m,
            &r.line_people,
            &r.markdown,
            &people,
            render::NameStyle::Markdown,
        ),
    }))
}

/// The texts of `kinds` matching every word (keyword only), for `search --in`,
/// `search_summaries` and `search_templates`, and whether the index can miss
/// some. Words are required: there is no listing of every one.
pub(crate) fn generated_hits(
    lib: &Library,
    kinds: &[GeneratedKind],
    query: Option<&str>,
    prefix: bool,
    limit: usize,
) -> Result<(Vec<GeneratedHit>, bool)> {
    let words = text(query).ok_or_else(|| Error::InvalidInput("give words to find".into()))?;
    let index = Index::open_readonly(lib.root())?;
    let hits = index.search_generated(kinds, &words, prefix, Some(limit))?;
    Ok((hits, index.generated_incomplete()?))
}

/// The export of `export` and `export_meeting`: `include` names sections
/// (`transcript`, `summary`, `decisions`, `actions`, `notes`, `template:<id>`);
/// empty means every section the meeting has except private Saved Notes
/// (`notes_body`), which require the explicit section and opt-in. `srt` is the transcript
/// as timed cues: only `transcript` may be named, and `timestamps` is ignored.
/// `translation` puts that saved translation in place of the original
/// transcript; no provider is ever called.
/// With `saved_notes_revision`, Saved Notes other than those the user agreed
/// to include are `notes_changed`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn export_doc_with_notes_options(
    lib: &Library,
    meeting: &MeetingId,
    include: &[String],
    format: ExportFormat,
    timestamps: bool,
    include_saved_notes: bool,
    include_timed_notes: Option<bool>,
    translation: Option<&str>,
    saved_notes_revision: Option<&str>,
) -> Result<ExportDoc> {
    let m = if format == ExportFormat::Srt {
        lib.load_meeting(meeting)?
    } else {
        lib.load_meeting_without_words(meeting)?
    };
    export_loaded_doc_with_notes_options(
        lib,
        m,
        include,
        format,
        timestamps,
        include_saved_notes,
        include_timed_notes,
        translation,
        saved_notes_revision,
    )
}

/// Renders an already-loaded meeting with the same section, notes-approval and
/// format checks as [`export_doc_with_notes_options`], so batch exports can
/// reuse a single [`broscribe_core::library::MeetingLookup`].
#[allow(clippy::too_many_arguments)]
pub(crate) fn export_loaded_doc_with_notes_options(
    lib: &Library,
    mut m: Meeting,
    include: &[String],
    format: ExportFormat,
    timestamps: bool,
    include_saved_notes: bool,
    include_timed_notes: Option<bool>,
    translation: Option<&str>,
    saved_notes_revision: Option<&str>,
) -> Result<ExportDoc> {
    if include.is_empty() || !include_saved_notes {
        m.notes_body = None;
    } else if saved_notes_revision.is_some_and(|seen| seen != ops::notes_body_revision(&m)) {
        return Err(Error::Service {
            code: ops::NOTES_CHANGED,
            message: "The saved notes changed. Check them, then export again.".into(),
        });
    }
    if include_timed_notes == Some(false) {
        m.bookmarks.clear();
        m.notes.clear();
    }
    let sections = if include.is_empty() && format == ExportFormat::Srt {
        vec![ExportSection::Transcript]
    } else if include.is_empty() {
        export::available_sections(&m)
    } else {
        include
            .iter()
            .map(|s| ExportSection::parse(s.trim()))
            .collect::<Result<Vec<_>>>()?
    };
    if format == ExportFormat::Srt && sections.iter().any(|s| *s != ExportSection::Transcript) {
        return Err(Error::InvalidInput(
            "an .srt export holds the transcript only (include: transcript)".into(),
        ));
    }
    export::render_export_in(
        &m,
        &lib.people_lookup_for_meeting(&m)?,
        &sections,
        format,
        timestamps,
        translation,
    )
}

/// A `since`/`until` filter resolved at `at` (relative ages count back from
/// it; dates and times are absolute).
fn bound(
    value: Option<&str>,
    end_of_day: bool,
    at: DateTime<Utc>,
) -> Result<Option<DateTime<FixedOffset>>> {
    let now = at.with_timezone(&Local).fixed_offset();
    value
        .map(|s| parse_time_bound_at(s, end_of_day, now))
        .transpose()
}

fn meeting(value: Option<&str>) -> Result<Option<MeetingId>> {
    value.map(crate::cmd::meeting_id).transpose()
}

/// The [`SearchQuery`] of both `search`/`meetings` and `search_utterances`/
/// `search_meetings` (mode and query vector are the caller's), its relative
/// dates resolved at `at` ([`resolve_at`]).
pub(crate) fn search_query(f: &SearchFilters<'_>, at: DateTime<Utc>) -> Result<SearchQuery> {
    Ok(SearchQuery {
        text: text(f.query),
        person: f.person.map(str::to_owned),
        tag: f.tag.map(str::to_owned),
        topic: f.topic.map(str::to_owned),
        app: f.app.map(str::to_owned),
        source: f.source,
        needs_names: f.needs_names,
        has_summary: f.has_summary,
        since: bound(f.since, false, at)?,
        until: bound(f.until, true, at)?,
        meeting: meeting(f.meeting)?,
        limit: f.limit,
        ..SearchQuery::default()
    })
}

/// The [`ActionQuery`] of `actions` and `list_action_items`, its relative
/// dates resolved at `at` ([`resolve_at`]); resolving the owner reads the
/// people files.
pub(crate) fn action_query(
    lib: &Library,
    f: &ActionFilters<'_>,
    at: DateTime<Utc>,
) -> Result<ActionQuery> {
    Ok(ActionQuery {
        source: f.source,
        owner: f
            .owner
            .map(|o| crate::cmd::actions::owner_id(lib, o))
            .transpose()?,
        status: f.status,
        due: f
            .due
            .map(|due| due.on(at.with_timezone(&Local).date_naive())),
        since: bound(f.since, false, at)?,
        until: bound(f.until, true, at)?,
        meeting: meeting(f.meeting)?,
        text: text(f.query),
        limit: f.limit,
        ..Default::default()
    })
}

/// The count is library-wide, even when the action rows are filtered or paged.
pub(crate) fn action_list(
    lib: &Library,
    index: &Index,
    query: &ActionQuery,
    page: Option<&CursorRequest>,
) -> Result<(Vec<ActionItem>, Value)> {
    let (mut items, mut value) = index.read_snapshot_without_vectors(|| {
        let mut value =
            json!({ "meetings_without_summary": index.count_meetings_without_summary()? });
        let items = if let Some(request) = page {
            let page = index.list_actions_page(query, request)?;
            value["revision"] = json!(page.revision);
            if let Some(cursor) = page.next_cursor {
                value["next_cursor"] = json!(cursor);
            }
            page.items
        } else {
            index.list_actions(query)?
        };
        Ok((items, value))
    })?;
    broscribe_core::manual_actions::add_times(lib, &mut items);
    value["actions"] = crate::to_value(&items)?;
    Ok((items, value))
}

/// The [`DecisionQuery`] of `decisions` and `list_decisions`, its relative
/// dates resolved at `at`.
pub(crate) fn decision_query(f: &DecisionFilters<'_>, at: DateTime<Utc>) -> Result<DecisionQuery> {
    Ok(DecisionQuery {
        topic: f.topic.map(str::to_owned),
        since: bound(f.since, false, at)?,
        until: bound(f.until, true, at)?,
        meeting: meeting(f.meeting)?,
        text: text(f.query),
        limit: f.limit,
        ..Default::default()
    })
}

/// One JSON object read from stdin (`--query-stdin`), so query text and
/// names never appear in argv. `T` refuses unknown fields.
pub(crate) fn read_stdin<T: DeserializeOwned>(command: &str) -> Result<T> {
    serde_json::from_reader(std::io::stdin().lock())
        .map_err(|e| Error::InvalidInput(format!("{command} input on stdin: {e}")))
}

/// Stdin read whole, untrimmed and unvalidated: the one raw reader the text
/// transports build on, so sensitive text never appears in argv. A read
/// failure is `invalid_input` naming `command`.
pub(crate) fn read_stdin_whole(command: &str) -> Result<String> {
    use std::io::Read;
    let mut text = String::new();
    std::io::stdin()
        .lock()
        .read_to_string(&mut text)
        .map_err(|e| Error::InvalidInput(format!("{command} input on stdin: {e}")))?;
    Ok(text)
}

pub(crate) fn checked_instructions(mut text: String) -> Result<String> {
    text.truncate(text.trim_end().len());
    broscribe_core::config::validate_instructions(&text)?;
    Ok(text)
}

/// The core's title rule (trimmed, one non-empty line, bounded length),
/// applied before the agent or the library is asked.
pub(crate) use broscribe_core::ops::validate_title as checked_title;

#[cfg(test)]
mod tests {
    use super::*;
    use broscribe_core::schema::{
        Person, Strength, Voiceprint, VoiceprintKind, VoiceprintSource, Voiceprints, encode_vector,
        now,
    };

    #[test]
    fn people_rows_preserves_order_tracks_voiceprint_updates_and_falls_back_on_corrupt_file() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path()).unwrap();
        let p1 = Person::new(
            broscribe_core::PersonId::parse("p-0000a1").unwrap(),
            "Alice Synthetic",
        );
        let p2 = Person::new(
            broscribe_core::PersonId::parse("p-0000a2").unwrap(),
            "Bruno Synthetic",
        );
        let make_vp = |id: &str| Voiceprint {
            id: id.into(),
            model: "synthetic-embed".into(),
            dim: 2,
            vector_b64: encode_vector(&[1.0, 0.0]),
            source: VoiceprintSource {
                kind: VoiceprintKind::Enrollment,
                meeting_id: None,
                sha256: None,
                start: 0.0,
                end: 2.0,
                ranges: Vec::new(),
                speaker_id: None,
                speaker_track: None,
                speaker_namespace: String::new(),
                line: None,
            },
            device: None,
            strength: Strength::Confirmed,
            created_at: now(),
        };
        let mut vp1 = Voiceprints::empty(p1.id.clone());
        vp1.embeddings.push(make_vp("vp-1"));
        vp1.embeddings.push(make_vp("vp-2"));

        ops::with_index(&lib, |tx, index| {
            tx.save_person(&p1)?;
            tx.save_person(&p2)?;
            tx.save_voiceprints(&vp1)?;
            index.upsert_person(tx, &p1)?;
            index.upsert_person(tx, &p2)
        })
        .unwrap();

        let (people, _) = Index::read_people(&lib, || Ok(())).unwrap();
        assert_eq!(people.len(), 2);

        let rows = people_rows(&lib, &people).unwrap();
        assert_eq!(rows[0].0["id"], p1.id.as_str());
        assert_eq!(rows[0].1, 2);
        assert_eq!(rows[0].0["voice_samples"], 2);
        assert_eq!(rows[1].0["id"], p2.id.as_str());
        assert_eq!(rows[1].1, 0);
        assert_eq!(rows[1].0["voice_samples"], 0);

        // Updating p2's voiceprints.json invalidates its stat-checked summary entry.
        let mut vp2 = Voiceprints::empty(p2.id.clone());
        vp2.embeddings.push(make_vp("vp-3"));
        lib.write(|tx| tx.save_voiceprints(&vp2)).unwrap();
        let updated = people_rows(&lib, &people).unwrap();
        assert_eq!(updated[0].1, 2);
        assert_eq!(updated[1].1, 1);

        // A corrupt voiceprints.json for p1 logs a warning and falls back to 0,
        // preserving ordering and p2's count.
        std::fs::write(
            lib.person_dir(&p1.id)
                .join(broscribe_core::paths::VOICEPRINTS_JSON),
            b"{corrupt-voiceprints",
        )
        .unwrap();
        let after_corrupt = people_rows(&lib, &people).unwrap();
        assert_eq!(after_corrupt[0].0["id"], p1.id.as_str());
        assert_eq!(after_corrupt[0].1, 0);
        assert_eq!(after_corrupt[0].0["voice_samples"], 0);
        assert_eq!(after_corrupt[1].0["id"], p2.id.as_str());
        assert_eq!(after_corrupt[1].1, 1);
    }
}
