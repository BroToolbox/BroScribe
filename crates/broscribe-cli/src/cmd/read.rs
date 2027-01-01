//! Read commands: search, show, transcript, people. They take no lock and
//! read the index through a short-lived read-only connection.

use broscribe_core::index::{GeneratedKind, Index, MeetingHit, SearchHit, SearchMode, SearchQuery};
use broscribe_core::render::{
    NameStyle, PeopleLookup, format_hms, speaker_label, speaker_label_as,
};
use broscribe_core::schema::{Assignment, GroupOrigin, Meeting, Strength};
use broscribe_core::transcript::{self, TranscriptFilter, TranscriptSegment};
use broscribe_core::{Error, PersonId, Result, SpeakerId, ops, translation};
use broscribe_integrations::{
    AccountRef, DirectoryPerson, IntegrationError, IntegrationId, MicrosoftAccount, PublicError,
};
use broscribe_pipeline::vectors;
use serde_json::{Value, json};
use std::path::PathBuf;

use super::{meeting_id, speaker_id};
use crate::args::parse_clock;
use crate::cli::{MeetingsArgs, SearchArgs, SearchInArg, SearchModeArg, TranscriptArgs};
use crate::query::{
    SearchFilters, TranscriptPage, enrichment_view, generated_hits, page_request, provenance,
    resolve_at, rows_value, search_query,
};
use crate::{Ctx, to_value};

/// `search --query-stdin` / `meetings --query-stdin` input: the query and
/// textual filters, kept out of argv by app callers.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchStdin {
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    person: Option<String>,
    #[serde(default)]
    tag: Option<String>,
    #[serde(default)]
    topic: Option<String>,
}

fn query_filter(name: &str, flag: Option<String>, stdin: Option<String>) -> Result<Option<String>> {
    if flag.is_some() && stdin.is_some() {
        return Err(Error::InvalidInput(format!(
            "give {name} on stdin or with --{name}, not both"
        )));
    }
    Ok(flag.or(stdin))
}

pub(super) fn search(ctx: &mut Ctx<'_>, mut a: SearchArgs) -> Result<()> {
    if a.query_stdin {
        let input: SearchStdin = ctx.input_json("search")?;
        a.query = input.query;
        a.person = input.person;
        a.tag = query_filter("tag", a.tag, input.tag)?;
        a.topic = query_filter("topic", a.topic, input.topic)?;
    }
    match a.scope {
        SearchInArg::Transcript => {}
        SearchInArg::Summary => return search_generated(ctx, &a, &[GeneratedKind::Summary]),
        SearchInArg::Template => return search_generated(ctx, &a, &[GeneratedKind::Template]),
        SearchInArg::Note => {
            return search_generated(ctx, &a, &[GeneratedKind::Note, GeneratedKind::Bookmark]);
        }
        SearchInArg::SavedNote => return search_generated(ctx, &a, &[GeneratedKind::SavedNote]),
    }
    let now = ctx.deps.clock.now();
    let page = page_request(a.page.page_size, a.page.cursor.as_deref(), now)?;
    let config = ctx.config()?;
    let lib = ctx.library_existing(&config)?;
    let mut q = search_query(
        &SearchFilters {
            query: a.query.as_deref(),
            person: a.person.as_deref(),
            tag: a.tag.as_deref(),
            topic: a.topic.as_deref(),
            app: a.app.as_deref(),
            source: a.source.map(Into::into),
            needs_names: a.needs_names,
            has_summary: a.has_summary,
            since: a.since.as_deref(),
            until: a.until.as_deref(),
            meeting: a.meeting.as_deref(),
            // A page is bounded by its size; `--limit` belongs to unpaged reads.
            limit: page.is_none().then_some(a.limit),
        },
        resolve_at(page.as_ref(), now),
    )?;
    q.prefix = a.typing.prefix;
    if q.text.is_none()
        && a.person.is_none()
        && a.tag.is_none()
        && a.topic.is_none()
        && a.app.is_none()
        && a.source.is_none()
        && a.needs_names.is_none()
        && a.has_summary.is_none()
        && a.since.is_none()
        && a.until.is_none()
        && a.meeting.is_none()
    {
        return Err(Error::InvalidInput(
            "give words to find or at least one filter (--person, --tag, --topic, --app, --source, --needs-names, --has-summary, --since, --until, --meeting)".into(),
        ));
    }
    ctx.try_review_index_upgrade(&lib)?;
    let note = prepare_utterance_query(ctx, &config, &lib, &mut q, a.mode)?;
    if let Some(n) = &note {
        ctx.note(format!("note: {n}"));
    }
    // A deferred backfill leaves the previous keyword index available.
    let index = Index::open_unmigrated(lib.root())?.with_review_config(&config);
    let (hits, revision, next) = match &page {
        None => (index.search(&q)?, None, None),
        Some(request) => {
            let page = index.search_page(&q, request)?;
            (page.items, Some(page.revision), page.next_cursor)
        }
    };
    let render_json = || {
        let results = hits
            .iter()
            .map(|h| {
                let mut v = to_value(h)?;
                v["timestamp"] = json!(format_hms(h.start));
                Ok(v)
            })
            .collect::<Result<Vec<_>>>()?;
        let mut value = rows_value("results", results, revision.as_ref(), next.as_ref());
        value["query"] = json!(a.query);
        value["mode"] = json!(q.mode);
        value["note"] = json!(note);
        Ok(value)
    };
    ctx.emit_try_lazy(render_json, |out| {
        if hits.is_empty() {
            writeln!(out, "No results.")?;
        }
        for h in &hits {
            writeln!(
                out,
                "{}  {}  {}  {}",
                h.meeting_id,
                h.started_at.format("%Y-%m-%d %H:%M"),
                plain_title(h.meeting_title.as_deref()),
                transcript::format_line(
                    h.start,
                    &h.display_speaker_name(),
                    &h.snippet,
                    NameStyle::Plain
                )
            )?;
        }
        write_next_page(out, next.as_ref())
    })
}

fn prepare_utterance_query(
    ctx: &Ctx<'_>,
    config: &broscribe_core::config::Config,
    lib: &broscribe_core::Library,
    q: &mut SearchQuery,
    mode: Option<SearchModeArg>,
) -> Result<Option<String>> {
    let requested = mode.and_then(|mode| match mode {
        SearchModeArg::Auto => None,
        SearchModeArg::Keyword => Some(SearchMode::Keyword),
        SearchModeArg::Semantic => Some(SearchMode::Semantic),
        SearchModeArg::Hybrid => Some(SearchMode::Hybrid),
    });
    // Ranking by meaning needs words; filters alone list by keyword rules.
    let note = if q.text.is_some() && requested != Some(SearchMode::Keyword) {
        let model = ctx.text_model(config)?;
        vectors::prepare_search(lib, &model, q, requested)?
    } else {
        q.mode = SearchMode::Keyword;
        None
    };
    Ok(note)
}

/// A meeting's title on one line; "(untitled)" for none or a blank one.
pub(super) fn plain_title(title: Option<&str>) -> String {
    let title = NameStyle::Plain.apply(title.unwrap_or_default());
    if title.is_empty() {
        return "(untitled)".into();
    }
    title
}

/// Human output's pointer to the next page, when there is one.
pub(super) fn write_next_page(
    out: &mut dyn std::io::Write,
    next: Option<impl std::fmt::Display>,
) -> std::io::Result<()> {
    match next {
        Some(cursor) => writeln!(out, "More: run again with --cursor {cursor}"),
        None => Ok(()),
    }
}

/// `search --in` anything but the transcript: those texts matching every word,
/// keyword only (they are not embedded) and by words alone.
fn search_generated(ctx: &mut Ctx<'_>, a: &SearchArgs, kinds: &[GeneratedKind]) -> Result<()> {
    if matches!(
        a.mode,
        Some(SearchModeArg::Semantic | SearchModeArg::Hybrid)
    ) {
        return Err(Error::InvalidInput(
            "search --in finds words only, outside the transcript (no vectors)".into(),
        ));
    }
    if a.person.is_some()
        || a.tag.is_some()
        || a.topic.is_some()
        || a.app.is_some()
        || a.source.is_some()
        || a.needs_names.is_some()
        || a.has_summary.is_some()
        || a.since.is_some()
        || a.until.is_some()
        || a.meeting.is_some()
        || a.page.page_size.is_some()
    {
        return Err(Error::InvalidInput(
            "search --in takes words, --prefix and --limit only, outside the transcript (no paging)".into(),
        ));
    }
    let config = ctx.config()?;
    let lib = ctx.library_existing(&config)?;
    let (hits, partial) =
        generated_hits(&lib, kinds, a.query.as_deref(), a.typing.prefix, a.limit)?;
    ctx.emit_try_lazy(
        || {
            let mut value = json!({
                "query": a.query,
                "in": kinds[0],
                "mode": SearchMode::Keyword,
                "results": to_value(&hits)?,
            });
            if partial {
                value["backfill_pending"] = json!(true);
            }
            Ok(value)
        },
        |out| {
            if partial {
                writeln!(out, "The index needs updating. Results may be incomplete.")?;
            } else if hits.is_empty() {
                writeln!(out, "No results.")?;
            }
            for h in &hits {
                write!(
                    out,
                    "{}  {}  {}",
                    h.meeting_id,
                    h.started_at.format("%Y-%m-%d %H:%M"),
                    plain_title(h.meeting_title.as_deref()),
                )?;
                if let (Some(name), Some(id)) = (&h.template_name, &h.template_id) {
                    write!(out, "  {} ({id})", NameStyle::Plain.apply(name))?;
                }
                if let Some(at_s) = h.at_s {
                    write!(out, "  {}", format_hms(at_s))?;
                }
                let stale = if h.stale { " (out of date)" } else { "" };
                writeln!(out, "{stale}: {}", h.snippet)?;
            }
            Ok(())
        },
    )
}

/// `meetings`: meetings whose title, tags or participants match, newest
/// first; without words or filters, the most recent ones.
pub(super) fn meetings(ctx: &mut Ctx<'_>, mut a: MeetingsArgs) -> Result<()> {
    if a.query_stdin {
        let input: SearchStdin = ctx.input_json("meetings")?;
        a.query = input.query;
        a.person = input.person;
        a.tag = query_filter("tag", a.tag, input.tag)?;
        a.topic = query_filter("topic", a.topic, input.topic)?;
    }
    let now = ctx.deps.clock.now();
    let page = page_request(a.page.page_size, a.page.cursor.as_deref(), now)?;
    let config = ctx.config()?;
    let lib = ctx.library_existing(&config)?;
    let mut q = search_query(
        &SearchFilters {
            query: a.query.as_deref(),
            person: a.person.as_deref(),
            tag: a.tag.as_deref(),
            topic: a.topic.as_deref(),
            app: a.app.as_deref(),
            source: a.source.map(Into::into),
            needs_names: a.needs_names,
            has_summary: a.has_summary,
            since: a.since.as_deref(),
            until: a.until.as_deref(),
            meeting: None,
            limit: page.is_none().then_some(a.limit),
        },
        resolve_at(page.as_ref(), now),
    )?;
    q.prefix = a.typing.prefix;
    ctx.try_review_index_upgrade(&lib)?;
    let index = Index::open_unmigrated(lib.root())?.with_review_config(&config);
    q.meeting_order = a.order.map(Into::into).unwrap_or_default();
    let (hits, revision, next) = match &page {
        None => (index.search_meetings(&q)?, None, None),
        Some(request) => {
            let page = index.search_meetings_page(&q, request)?;
            (page.items, Some(page.revision), page.next_cursor)
        }
    };
    let meeting_row = |h: &MeetingHit| -> Result<Value> {
        let mut row = to_value(h)?;
        row["speakers_need_name"] = json!(h.row.unnamed_voice_count);
        Ok(row)
    };
    let mut value = if ctx.json {
        let rows = hits.iter().map(meeting_row).collect::<Result<Vec<_>>>()?;
        rows_value("meetings", rows, revision.as_ref(), next.as_ref())
    } else {
        Value::Null
    };
    let transcript = if a.include_transcripts {
        let matches = library_transcript_hits(ctx, &config, &lib, &index, &q, &hits, a.limit)?;
        if ctx.json {
            let rows = matches
                .into_iter()
                .map(|(meeting, hit)| {
                    let mut row = meeting_row(&meeting)?;
                    row["match"] = to_value(&hit)?;
                    Ok(row)
                })
                .collect::<Result<Vec<_>>>()?;
            value["transcript_matches"] = Value::Array(rows);
            return ctx.emit_json(value);
        }
        matches
    } else {
        Vec::new()
    };
    ctx.emit(value, |out| {
        if hits.is_empty() && transcript.is_empty() {
            writeln!(out, "No meetings.")?;
        }
        for h in &hits {
            let tags = if h.tags.is_empty() {
                String::new()
            } else {
                format!("  [{}]", h.tags.join(", "))
            };
            let speakers = h
                .row
                .unnamed_voice_count
                .filter(|count| *count > 0)
                .map_or_else(String::new, |n| format!("  {n} speaker(s) need a name"));
            writeln!(
                out,
                "{}  {}  {}{tags}{speakers}",
                h.meeting_id,
                h.started_at.format("%Y-%m-%d %H:%M"),
                h.title.as_deref().unwrap_or("(untitled)"),
            )?;
        }
        if !transcript.is_empty() {
            writeln!(out, "In transcripts:")?;
            for (meeting, hit) in &transcript {
                // Non-finite times previously rendered as zero via JSON null.
                let start = if hit.start.is_finite() {
                    hit.start
                } else {
                    0.0
                };
                writeln!(
                    out,
                    "{}  {}  [{}] {}",
                    meeting.meeting_id,
                    meeting.title.as_deref().unwrap_or("(untitled)"),
                    format_hms(start),
                    hit.snippet
                )?;
            }
        }
        write_next_page(out, next.as_ref())
    })
}

pub(super) fn filters(ctx: &mut Ctx<'_>) -> Result<()> {
    let lib = ctx.library_existing(&ctx.config()?)?;
    let names = broscribe_core::detected_apps::names(ctx.data_dir());
    let (tags, apps) = match Index::open_readonly(lib.root()) {
        Ok(index) => (index.meeting_tags()?, index.meeting_apps()?),
        Err(Error::NotFound(_)) if !Index::path(lib.root()).exists() => (Vec::new(), Vec::new()),
        Err(e) => return Err(e),
    };
    ctx.emit_lazy(
        || {
            let tag_rows: Vec<_> = tags
                .iter()
                .map(|(tag, count)| json!({"tag": tag, "meetings": count}))
                .collect();
            let app_rows: Vec<_> = apps
                .iter()
                .map(|id| json!({"id": id, "name": names.get(id).unwrap_or(id)}))
                .collect();
            json!({"tags": tag_rows, "apps": app_rows})
        },
        |out| {
            writeln!(out, "Tags:")?;
            for (tag, count) in &tags {
                writeln!(out, "  {tag} ({count} meetings)")?;
            }
            writeln!(out, "Apps:")?;
            for id in &apps {
                writeln!(out, "  {} ({id})", names.get(id).unwrap_or(id))?;
            }
            Ok(())
        },
    )
}

fn library_transcript_hits(
    ctx: &mut Ctx<'_>,
    config: &broscribe_core::config::Config,
    lib: &broscribe_core::Library,
    index: &Index,
    query: &SearchQuery,
    metadata: &[MeetingHit],
    limit: usize,
) -> Result<Vec<(MeetingHit, SearchHit)>> {
    if query.text.is_none() || metadata.len() >= limit {
        return Ok(Vec::new());
    }
    let mut q = SearchQuery {
        limit: None,
        ..query.clone()
    };
    let exclude: std::collections::HashSet<_> =
        metadata.iter().map(|m| m.meeting_id.clone()).collect();
    if let Some(note) = prepare_utterance_query(ctx, config, lib, &mut q, None)? {
        ctx.note(format!("note: {note}"));
    }
    index.search_best_meeting_hits(&q, &exclude, limit - metadata.len())
}

fn assignment_str(a: Assignment) -> &'static str {
    match a {
        Assignment::Confirmed => "confirmed",
        Assignment::Auto => "auto",
        Assignment::Suggested => "suggested",
        Assignment::None => "none",
    }
}

/// How a speaker group came to be, for human output: `auto 0.93` or
/// `merged by you`.
pub(crate) fn group_origin(origin: &GroupOrigin) -> String {
    match origin {
        GroupOrigin::Auto { score } => format!("auto {score:.2}"),
        GroupOrigin::User => "merged by you".to_owned(),
    }
}

pub(super) fn show(ctx: &mut Ctx<'_>, meeting: &str) -> Result<()> {
    let config = ctx.config()?;
    let lib = ctx.library_existing(&config)?;
    let id = meeting_id(meeting)?;
    let (dir, m) = lib.find_meeting_without_words(&id)?;
    let people = lib.people_lookup_for_meeting(&m)?;
    let tags = m.effective_tags();
    let review_notes: Vec<_> = ops::visible_review_notes(&m, &people)
        .map(|(_, note)| note)
        .collect();
    ctx.emit_lazy(
        || {
            let speakers: Vec<Value> = m
                .speakers
                .iter()
                .map(|s| {
                    json!({
                        "id": s.id,
                        "name": speaker_label_as(&m, Some(s.id), &people, NameStyle::Json),
                        "person_id": s.person_id,
                        "assignment": s.assignment,
                        "revision": ops::speaker_revision(&m, s),
                        "score": s.voice_score(s.score),
                        "suggestion": s.suggestion.as_ref().map(|g| json!({
                            "person_id": g.person_id,
                            "name": people.display_name(&g.person_id),
                            "score": s.voice_score(Some(g.score)),
                        })),
                        "talk_s": s.talk_s,
                        "merged_into": ops::is_grouped_member(&m, s.id)
                            .then(|| ops::effective_speaker(&m, s.id)),
                        "review_dismissed": ops::review_dismissed(&m, s.id),
                        "live_promotion": s.live_promotion,
                        "live_suggestion_lines": s.live_suggestion_lines,
                        "identity_conflict": ops::visible_identity_conflict(&m, s),
                    })
                })
                .collect();
            let mut value = json!({
                "id": m.id,
                "title": m.title,
                "source": m.source,
                "import_kind": m.import_kind,
                "source_id": m.source_id,
                "app": m.app,
                "started_at": m.started_at,
                "duration_s": m.duration_s,
                "languages": m.languages,
                "language_effective": m.language_effective,
                "participants": m.participants,
                "tags": tags,
                "user_tags": m.tags,
                "tags_removed": m.tags_removed,
                "bookmarks": m.bookmarks,
                "notes": m.notes,
                "recording": m.recording,
                "speakers": speakers,
                "speaker_groups": m.speaker_groups,
                "not_same": m.not_same,
                "segments": m.segments.len(),
                "models": m.models,
                "processing": m.processing,
                "review_notes": review_notes,
                "live_attributions": m.live_attributions,
                "enrichment": enrichment_view(&m, &people),
                "path": dir,
            });
            if let Some(body) = &m.notes_body {
                value["notes_body"] = json!(body);
                value["notes_revision"] = json!(ops::notes_body_revision(&m));
            }
            value
        },
        |out| {
            writeln!(
                out,
                "{}  {}",
                m.id,
                m.title.as_deref().unwrap_or("(untitled)")
            )?;
            writeln!(out, "started:  {}", m.started_at.to_rfc3339())?;
            writeln!(out, "duration: {}", format_hms(m.duration_s))?;
            if !m.import_kind.is_meeting() {
                writeln!(out, "kind:     other audio")?;
            }
            if !m.languages.is_empty() {
                let langs: Vec<&str> = m.languages.iter().map(|l| l.lang.as_str()).collect();
                writeln!(out, "language: {}", langs.join(", "))?;
            }
            if let Some(note) = &m.language_effective {
                writeln!(out, "          {note}")?;
            }
            if !tags.is_empty() {
                writeln!(out, "tags:     {}", tags.join(", "))?;
            }
            if !m.tags.is_empty() {
                writeln!(out, "added tags: {}", m.tags.join(", "))?;
            }
            if !m.tags_removed.is_empty() {
                writeln!(out, "removed tags: {}", m.tags_removed.join(", "))?;
            }
            if let Some(e) = &m.enrichment
                && !e.tags.is_empty()
            {
                writeln!(out, "summary tags: {}", e.tags.join(", "))?;
            }
            if let Some(app) = &m.app {
                writeln!(out, "app:      {app}")?;
            }
            if let Some(r) = &m.recording {
                writeln!(out, "audio:    {} ({:?})", r.path.display(), r.state)?;
            }
            writeln!(out, "folder:   {}", dir.display())?;
            writeln!(out, "segments: {}", m.segments.len())?;
            if let Some(e) = &m.enrichment {
                let model = match (&e.model, e.model_reported) {
                    (Some(model), true) => model.clone(),
                    (Some(model), false) => format!("{model} (requested)"),
                    (None, _) => "provider default model".to_owned(),
                };
                use broscribe_core::summary_sources::{SourceState, SummarySources};
                let sources = SummarySources::resolve(&m);
                let stale = if sources.is_stale() { "  (stale)" } else { "" };
                writeln!(
                    out,
                    "summary:  {} · {model} · {}{stale}",
                    e.provider,
                    e.created_at.to_rfc3339()
                )?;
                if let Some(instructions) = &e.instructions {
                    writeln!(out, "summary instructions: {instructions}")?;
                }
                if !e.sources.is_empty() {
                    let decisions = e
                        .decisions
                        .iter()
                        .map(|d| ("decision", &d.id, sources.decision(d), false));
                    let actions = e
                        .actions
                        .iter()
                        .map(|a| ("action", &a.id, sources.action(a), a.is_user_edited()));
                    for (kind, id, state, edited) in decisions.chain(actions) {
                        let label = if edited { " (edited)" } else { "" };
                        let citation = match state {
                            SourceState::Current(ids) => format!("transcript segments {ids:?}"),
                            SourceState::Unavailable => "no source cited".to_owned(),
                            SourceState::Stale => "source out of date".to_owned(),
                        };
                        writeln!(out, "  {kind} {id}{label}: {citation}")?;
                    }
                }
            }
            if let Some(body) = &m.notes_body {
                writeln!(out, "notes:")?;
                for line in body.lines() {
                    writeln!(out, "  {line}")?;
                }
            }
            writeln!(out, "speakers:")?;
            for s in &m.speakers {
                let mut line = format!(
                    "  {}  {}  [{}]  talk {}",
                    s.id,
                    speaker_label(&m, Some(s.id), &people),
                    assignment_str(s.assignment),
                    format_hms(s.talk_s)
                );
                if let Some(g) = &s.suggestion {
                    let name = people
                        .display_name(&g.person_id)
                        .unwrap_or(g.person_id.as_str());
                    line.push_str(&format!("  suggestion: {name}"));
                    if let Some(score) = s.voice_score(Some(g.score)) {
                        line.push_str(&format!(" ({score:.2})"));
                    }
                }
                if let Some(n) = s
                    .live_suggestion_lines
                    .or_else(|| s.live_promotion.as_ref().map(|p| p.line_count))
                {
                    line.push_str(&format!(
                        "  named while recording on {n} {}",
                        if n == 1 { "line" } else { "lines" }
                    ));
                }
                if ops::is_grouped_member(&m, s.id) {
                    line.push_str(&format!(
                        "  merged into {}",
                        ops::effective_speaker(&m, s.id)
                    ));
                }
                if ops::review_dismissed(&m, s.id) {
                    line.push_str("  dismissed from review (can't tell)");
                }
                writeln!(out, "{line}")?;
            }
            for g in &m.speaker_groups {
                let members: Vec<String> = g.members.iter().map(ToString::to_string).collect();
                writeln!(
                    out,
                    "  {}: {} (+ {}, {})",
                    g.id,
                    g.kept,
                    members.join(", "),
                    group_origin(&g.origin)
                )?;
            }
            if !review_notes.is_empty() {
                writeln!(out, "needs review:")?;
                for n in &review_notes {
                    writeln!(out, "  {}", n.text)?;
                }
            }
            Ok(())
        },
    )
}

/// Attaches word-level and raw segment fields (`track`, `text_sha256`, `words`,
/// and `original_text`) shared by CLI `transcript --words` and MCP `get_transcript`.
pub(crate) fn attach_word_fields(
    target: &mut Value,
    s: &TranscriptSegment<'_>,
    raw: &broscribe_core::schema::Segment,
) {
    target["track"] = json!(raw.track);
    target["text_sha256"] = json!(ops::segment_fingerprint(raw).text_sha256);
    target["words"] = json!(raw.words);
    if let Some(orig) = s.original_text {
        target["original_text"] = json!(orig);
    }
}

pub(super) fn ask(ctx: &mut Ctx<'_>, id: &str, from: &str, to: &str) -> Result<()> {
    let question = String::from_utf8(ctx.input_bytes("question", 1026)?)
        .map_err(|_| Error::InvalidInput("Expected a UTF-8 question on stdin.".into()))?;
    let lib = ctx.library_existing(&ctx.config()?)?;
    let m = lib.load_meeting_without_words(&meeting_id(id)?)?;
    let answer = broscribe_core::questions::ask(&m, from, to, &question)?;
    let people = lib.people_lookup_for_meeting(&m)?;
    let segments = transcript::transcript(&m, &people, &TranscriptFilter::default());
    let quotes: Vec<_> = answer
        .quotes
        .iter()
        .filter_map(|q| {
            let s = segments.iter().find(|s| s.segment_id == q.segment_id)?;
            Some((s, q.context))
        })
        .collect();
    ctx.emit_lazy(
        || {
            json!({
                "meeting_id": m.id, "from": answer.from, "to": answer.to,
                "included": answer.included, "excluded": answer.excluded,
                "matches": answer.matches, "condensed": 0,
                "quotes": quotes.iter().map(|(s, context)| {
                    let mut v = segment_value(s, &m, &people, None);
                    v["track"] = json!(s.track);
                    v["context"] = json!(context);
                    v
                }).collect::<Vec<_>>(),
            })
        },
        |out| {
            writeln!(
                out,
                "{} complete segments searched, 0 condensed, {} excluded, {} matches.",
                answer.included, answer.excluded, answer.matches
            )?;
            if quotes.is_empty() {
                writeln!(out, "No matching evidence in this interval.")?;
            }
            for (s, context) in &quotes {
                let prefix = if *context { "Context " } else { "" };
                let mut label = s.label.clone();
                if let (Some(id), Some(name)) = (&s.person_id, &s.person_name)
                    && people
                        .iter()
                        .any(|p| &p.id != id && people.display_name(&p.id) == Some(name))
                {
                    label.push_str(&format!(" (profile {})", id.short_hex()));
                }
                writeln!(
                    out,
                    "{prefix}[{}–{} s, {}, #{}] {}  {}",
                    s.start, s.end, s.track, s.segment_id, label, s.text
                )?;
            }
            Ok(())
        },
    )
}

/// One transcript segment as `transcript --json` shows it: the core
/// projection's values raw (names as stored), with the provenance
/// ([`provenance`]) MCP `get_transcript` reports.
fn segment_value(
    s: &TranscriptSegment<'_>,
    meeting: &Meeting,
    people: &PeopleLookup,
    segments_by_id: Option<&std::collections::HashMap<u32, &broscribe_core::schema::Segment>>,
) -> Value {
    let mut v = json!({
        "id": s.segment_id,
        "timestamp": format_hms(s.start),
        "start": s.start,
        "end": s.end,
        "speaker": s.speaker,
        "speaker_name": s.json_speaker_label(meeting, people),
        "text": s.text,
    });
    if let Some(original) = s.original_speaker {
        v["original_speaker"] = json!(original);
    }
    if s.edited {
        v["edited"] = json!(true);
    }
    if let Some(raw) = segments_by_id.and_then(|map| map.get(&s.segment_id).copied()) {
        attach_word_fields(&mut v, s, raw);
    }
    provenance(s, &mut v);
    v
}

/// CLI and MCP keep the source text and mark missing translations as a
/// subset of stale rows so older clients still see the need for an update.
pub(crate) fn attach_translation(v: &mut Value, line: translation::Line<'_>) {
    match line {
        translation::Line::Current(text) => v["translation"] = json!(text),
        translation::Line::Stale | translation::Line::Missing => {
            v["translation_stale"] = json!(true);
            if line == translation::Line::Missing {
                v["translation_missing"] = json!(true);
            }
        }
        translation::Line::Blank => {}
    }
}

/// Shows `view`'s translation where it is current: the translated text
/// replaces the line's text in `shown`, and `values` (the JSON of the same
/// segments, in order) gain `translation`, or `translation_stale` for a line
/// edited, split or retimed since. Returns how many were stale.
pub(crate) fn apply_translation<'m>(
    view: &translation::View<'m>,
    shown: &mut [TranscriptSegment<'m>],
    values: Option<&mut Vec<Value>>,
) -> usize {
    let mut stale = 0;
    let mut values = values.map(|v| v.iter_mut());
    for s in shown.iter_mut() {
        let line = view.line(s.segment_id);
        if let Some(v) = values.as_mut().and_then(Iterator::next) {
            attach_translation(v, line);
        }
        if let translation::Line::Current(text) = line {
            s.text = text;
        }
        stale += usize::from(line.needs_translation());
    }
    stale
}

/// `transcript <meeting> [--speaker S|person|label] [--from] [--to]
/// [--offset N] [--limit N]`: the core transcript projection (order,
/// attribution, labels and filters are `broscribe_core::transcript`'s). JSON
/// lists segments (the IDs `transcript attribute` takes); text shows merged
/// lines with names written plain.
pub(super) fn transcript(ctx: &mut Ctx<'_>, a: TranscriptArgs) -> Result<()> {
    let config = ctx.config()?;
    let lib = ctx.library_existing(&config)?;
    let id = meeting_id(a.meeting.as_deref().unwrap_or_default())?;
    let need_words = a.words && ctx.json && !a.find_stdin;
    let m = if need_words {
        lib.load_meeting(&id)?
    } else {
        lib.load_meeting_without_words(&id)?
    };
    let people = lib.people_lookup_for_meeting(&m)?;
    let filter = TranscriptFilter {
        who: a
            .speaker
            .as_deref()
            .map(|s| transcript::resolve_who(&lib, &m, &people, s))
            .transpose()?,
        from_s: a.from.as_deref().map(parse_clock).transpose()?,
        to_s: a.to.as_deref().map(parse_clock).transpose()?,
    };
    let mut segments = transcript::transcript(&m, &people, &filter);
    if a.find_stdin {
        let query = ctx.input_text("transcript --find-stdin")?;
        let query = broscribe_core::names::fold_search_text(query.trim());
        let lines = transcript::merge_lines(&segments);
        let matches: Vec<_> = lines
            .iter()
            .filter(|line| transcript::line_matches(line, &query))
            .collect();
        return ctx.emit_lazy(
            || {
                json!({
                    "meeting_id": m.id,
                    "matches": matches.iter().map(|line| json!({
                        "segment_ids": line.segment_ids,
                        "start": line.start,
                        "end": line.end,
                        "speaker": line.speaker,
                        "speaker_name": line.json_speaker_label(&m, &people),
                        "overlapping_speech": line.overlapping_speech,
                        "text": line.text,
                    })).collect::<Vec<_>>(),
                })
            },
            |out| {
                for line in &matches {
                    writeln!(out, "{}", line.display(NameStyle::Plain))?;
                }
                Ok(())
            },
        );
    }
    let view = a
        .translation
        .as_deref()
        .map(|lang| translation::View::new(&m, lang))
        .transpose()?;
    let page = TranscriptPage::new(segments.len(), a.offset, a.limit);
    let shown = &mut segments[page.rows.clone()];
    if ctx.json {
        let segments_by_id: Option<
            std::collections::HashMap<u32, &broscribe_core::schema::Segment>,
        > = need_words.then(|| {
            let mut map = std::collections::HashMap::with_capacity(m.segments.len());
            for seg in &m.segments {
                map.entry(seg.id).or_insert(seg);
            }
            map
        });
        let segments: Vec<Value> = shown
            .iter()
            .map(|s| segment_value(s, &m, &people, segments_by_id.as_ref()))
            .collect();
        let mut value = json!({
            "meeting_id": m.id,
            "title": m.title,
            "started_at": m.started_at,
            "bookmarks": m.bookmarks,
            "notes": m.notes,
        });
        value["segments"] = Value::Array(segments);
        page.describe(&mut value);
        if let Some(view) = &view {
            let stale = apply_translation(view, shown, value["segments"].as_array_mut());
            value["translation"] = view.header(shown.iter().map(|s| s.segment_id));
            if stale > 0 {
                ctx.note(format!(
                    "note: {stale} line(s) changed since the translation and are shown in the original language"
                ));
            }
        }
        return ctx.emit_json(value);
    }
    if let Some(view) = &view {
        let stale = apply_translation(view, shown, None);
        if stale > 0 {
            ctx.note(format!(
                "note: {stale} line(s) changed since the translation and are shown in the original language"
            ));
        }
    }
    for line in transcript::merge_lines(shown) {
        writeln!(ctx.out, "{}", line.display(NameStyle::Plain))
            .map_err(|e| Error::io("writing output", e))?;
    }
    if let Some(next) = page.next_offset() {
        writeln!(ctx.out, "More: run again with --offset {next}")
            .map_err(|e| Error::io("writing output", e))?;
    }
    Ok(())
}

fn profile_text(value: Option<&str>) -> Option<String> {
    let text = NameStyle::Plain.apply(value?);
    (!text.is_empty()).then_some(text)
}

pub(super) fn people(ctx: &mut Ctx<'_>, query: Option<&str>) -> Result<()> {
    let config = ctx.config()?;
    let lib = ctx.library_existing(&config)?;
    let (people, backfill_pending) = Index::read_people(&lib, || ctx.check_request_cancelled())?;
    let fold = broscribe_core::names::fold_search_text;
    let query = fold(query.unwrap_or("").trim());
    let people = people
        .into_iter()
        .filter(|p| {
            std::iter::once(p.name.as_str())
                .chain(std::iter::once(p.id.as_str()))
                .chain(p.aliases.iter().chain(&p.emails).map(String::as_str))
                .chain(p.company.as_deref())
                .chain(p.role.as_deref())
                .any(|value| fold(value).contains(&query))
        })
        .collect::<Vec<_>>();
    let (rows, counts): (Vec<Value>, Vec<usize>) = crate::query::people_rows(&lib, &people)?
        .into_iter()
        .unzip();
    let mut result = json!({ "people": rows });
    if backfill_pending {
        result["backfill_pending"] = json!(true);
    }
    ctx.emit(result, |out| {
        if backfill_pending {
            writeln!(
                out,
                "The index needs updating. People results may be incomplete."
            )?;
        } else if people.is_empty() {
            writeln!(out, "No people yet.")?;
        }
        for (p, count) in people.iter().zip(&counts) {
            let me = if p.is_self { " (me)" } else { "" };
            let crm = match (
                profile_text(p.role.as_deref()),
                profile_text(p.company.as_deref()),
            ) {
                (Some(r), Some(c)) => format!("  [{r}, {c}]"),
                (Some(r), None) => format!("  [{r}]"),
                (None, Some(c)) => format!("  [{c}]"),
                (None, None) => String::new(),
            };
            let emails = if p.emails.is_empty() {
                String::new()
            } else {
                format!("  <{}>", p.emails.join(", "))
            };
            writeln!(
                out,
                "{}  {}{me}{crm}{emails}  {} meetings, talk {}, {count} voice samples",
                p.id,
                p.name,
                p.meetings,
                format_hms(p.talk_s)
            )?;
        }
        Ok(())
    })
}

/// Default and largest `--limit` of `speakers matches` and MCP
/// `speaker_voice_matches`.
const MATCHES_DEFAULT: usize = 3;
const MATCHES_MAX: usize = 10;

/// `speakers matches` / MCP `speaker_voice_matches`: the people closest to
/// one speaker's voice (design §6.4), as the app's "Name…" picker lists them.
#[derive(serde::Serialize)]
pub(crate) struct VoiceMatches {
    meeting_id: broscribe_core::MeetingId,
    speaker_id: SpeakerId,
    model: String,
    matches: Vec<VoiceMatchRow>,
}

#[derive(serde::Serialize)]
struct VoiceMatchRow {
    person_id: broscribe_core::PersonId,
    name: Option<String>,
    /// Raw similarity, not a probability.
    score: f32,
    likely: bool,
    current_suggestion: bool,
}

pub(crate) fn voice_matches(
    lib: &broscribe_core::Library,
    config: &broscribe_core::config::Config,
    meeting: &str,
    speaker: &str,
    limit: Option<usize>,
) -> Result<VoiceMatches> {
    let limit = limit.unwrap_or(MATCHES_DEFAULT);
    if !(1..=MATCHES_MAX).contains(&limit) {
        return Err(Error::InvalidInput(format!(
            "limit must be 1 to {MATCHES_MAX}, got {limit}"
        )));
    }
    let mid = meeting_id(meeting)?;
    let sid = speaker_id(speaker)?;
    let m = lib.load_meeting_without_words(&mid)?;
    let model = config.profile.speaker_embedding.clone();
    let people = ops::load_person_samples(lib, &model)?;
    let roster = m.roster_person_ids(config.calendar.invitees_for_suggestions());
    // A grouped member ranks as its kept speaker, without any member's
    // rejected people: the ranking equals resolution. Unknown speaker:
    // `not_found`.
    let matches = ops::voice_matches(
        &people,
        &m,
        sid,
        Some(&roster),
        config.thresholds(&model).as_ref(),
        &model,
        limit,
    )?;
    let names = lib.people_lookup_for_ids(matches.iter().map(|v| &v.person_id))?;
    let matches = matches
        .into_iter()
        .map(|v| VoiceMatchRow {
            name: names.display_name(&v.person_id).map(str::to_owned),
            person_id: v.person_id,
            score: v.score,
            likely: v.likely,
            current_suggestion: v.current_suggestion,
        })
        .collect();
    Ok(VoiceMatches {
        meeting_id: mid,
        speaker_id: sid,
        model,
        matches,
    })
}

pub(super) fn speaker_matches(
    ctx: &mut Ctx<'_>,
    lib: &broscribe_core::Library,
    config: &broscribe_core::config::Config,
    meeting: &str,
    speaker: &str,
    limit: Option<usize>,
) -> Result<()> {
    let out = voice_matches(lib, config, meeting, speaker, limit)?;
    ctx.emit_try_lazy(
        || to_value(&out),
        |w| {
            if out.matches.is_empty() {
                writeln!(
                    w,
                    "No voice matches for {} {}.",
                    out.meeting_id, out.speaker_id
                )?;
            }
            for v in &out.matches {
                let likely = if v.likely { "  likely" } else { "" };
                let current = if v.current_suggestion {
                    "  (current suggestion)"
                } else {
                    ""
                };
                writeln!(
                    w,
                    "{}  {}  voice {:.2}{likely}{current}",
                    v.person_id,
                    v.name.as_deref().unwrap_or("(unnamed)"),
                    v.score
                )?;
            }
            Ok(())
        },
    )
}

/// `speakers duplicates` / MCP `speaker_duplicates`: pairs of speakers shown
/// in one meeting that may be one over-split voice (design §6.4), as the
/// app's "Possible duplicates" lists them. Empty without a calibrated
/// `merge` threshold.
#[derive(serde::Serialize)]
pub(crate) struct Duplicates {
    meeting_id: broscribe_core::MeetingId,
    model: String,
    /// The calibrated thresholds bounding the suggestions: similarity at
    /// least `merge` and below `auto_merge` (merged automatically).
    merge: Option<f32>,
    auto_merge: Option<f32>,
    duplicates: Vec<DuplicateRow>,
}

#[derive(serde::Serialize)]
struct DuplicateRow {
    /// The speaker a merge keeps.
    a: SpeakerId,
    a_name: String,
    /// The speaker that sounds like `a`.
    b: SpeakerId,
    b_name: String,
    /// Similarity of the two voices (a group's: all its speakers).
    score: f32,
}

pub(crate) fn speaker_duplicates(
    lib: &broscribe_core::Library,
    config: &broscribe_core::config::Config,
    meeting: &str,
    style: NameStyle,
) -> Result<Duplicates> {
    let mid = meeting_id(meeting)?;
    let m = lib.load_meeting_without_words(&mid)?;
    let model = config.profile.speaker_embedding.clone();
    let thresholds = config.thresholds(&model);
    let proven = ops::caption_proven(lib, &m)?;
    let people = lib.people_lookup_for_meeting(&m)?;
    let duplicates = ops::duplicate_suggestions(&m, &model, thresholds.as_ref(), &proven)?
        .into_iter()
        .map(|d| DuplicateRow {
            a_name: speaker_label_as(&m, Some(d.a), &people, style),
            a: d.a,
            b_name: speaker_label_as(&m, Some(d.b), &people, style),
            b: d.b,
            score: d.score,
        })
        .collect();
    Ok(Duplicates {
        meeting_id: mid,
        merge: thresholds.and_then(|t| t.merge),
        auto_merge: thresholds.and_then(|t| t.auto_merge),
        model,
        duplicates,
    })
}

pub(super) fn duplicates(
    ctx: &mut Ctx<'_>,
    lib: &broscribe_core::Library,
    config: &broscribe_core::config::Config,
    meeting: &str,
) -> Result<()> {
    let style = if ctx.json {
        NameStyle::Json
    } else {
        NameStyle::Raw
    };
    let out = speaker_duplicates(lib, config, meeting, style)?;
    ctx.emit_try_lazy(
        || to_value(&out),
        |w| {
            if out.merge.is_none() {
                writeln!(
                    w,
                    "No duplicates suggested: {} has no calibrated merge threshold.",
                    out.model
                )?;
            } else if out.duplicates.is_empty() {
                writeln!(w, "No possible duplicates in {}.", out.meeting_id)?;
            }
            for d in &out.duplicates {
                writeln!(
                    w,
                    "{} ({}) sounds like {} ({})  {:.2}",
                    d.b, d.b_name, d.a, d.a_name, d.score
                )?;
            }
            Ok(())
        },
    )
}

/// `people show <person>`: [`ops::person_view`], the projection MCP
/// `get_person` returns too. Its meetings come from the index's person
/// relations, never a scan of every meeting; an index without them is
/// refused (`schema`: rebuild it).
pub(super) fn person(ctx: &mut Ctx<'_>, reference: &str) -> Result<()> {
    let config = ctx.config()?;
    let lib = ctx.library_existing(&config)?;
    let p = super::require_person(&lib, reference)?;
    let view = ops::person_view(&lib, &Index::open_unmigrated(lib.root())?, &p.id)?;
    ctx.emit_try_lazy(
        || to_value(&view),
        |out| {
            let p = &view.person;
            let me = if p.is_self { " (me)" } else { "" };
            writeln!(out, "{}  {}{me}", p.id, NameStyle::Plain.apply(&p.name))?;
            if !p.aliases.is_empty() {
                let aliases: Vec<String> = p
                    .aliases
                    .iter()
                    .map(|a| NameStyle::Plain.apply(a))
                    .collect();
                writeln!(out, "aliases: {}", aliases.join(", "))?;
            }
            if !p.emails.is_empty() {
                writeln!(out, "e-mails: {}", p.emails.join(", "))?;
            }
            if let Some(company) = profile_text(p.company.as_deref()) {
                writeln!(out, "company: {company}")?;
            }
            if let Some(role) = profile_text(p.role.as_deref()) {
                writeln!(out, "role: {role}")?;
            }
            writeln!(out, "voiceprints:")?;
            if view.voiceprints.is_empty() {
                writeln!(out, "  none")?;
            }
            for v in &view.voiceprints {
                let strength = match v.strength {
                    Strength::Confirmed => "confirmed",
                    Strength::Weak => "weak",
                };
                writeln!(out, "  {}: {} {} ({strength})", v.model, v.count, v.kind)?;
            }
            writeln!(out, "meetings:")?;
            if view.meetings.is_empty() {
                writeln!(out, "  none")?;
            }
            for m in &view.meetings {
                let mut line = format!(
                    "  {}  {}  {}",
                    m.meeting_id,
                    m.title.as_deref().unwrap_or("(untitled)"),
                    format_hms(m.talk_s)
                );
                if m.lines > 0 {
                    line.push_str(&format!("  {} corrected line(s)", m.lines));
                }
                if !m.live_review.is_empty() {
                    line.push_str(&format!(
                        "  {} live decision(s) to review",
                        m.live_review.len()
                    ));
                }
                writeln!(out, "{line}")?;
            }
            if !view.notes.trim().is_empty() {
                writeln!(out, "\n{}", view.notes.trim_end())?;
            }
            Ok(())
        },
    )
}

/// The accounts a directory command uses: the named one (its errors are the
/// command's), or every signed-in account (each one's errors are reported
/// beside the others' results, never aborting them). System calendars have no
/// people directory or photos: they are never asked, and naming them fails.
fn directory_accounts(
    service: &broscribe_integrations::Integrations,
    integration: Option<crate::cli::IntegrationArg>,
) -> Result<Vec<IntegrationId>> {
    match integration.map(IntegrationId::from) {
        Some(id) if id.is_native_calendar() => Err(Error::Unsupported(
            "native calendars have no people directory; name a directory account instead".into(),
        )),
        Some(id) => Ok(vec![id]),
        None => Ok(active_accounts(
            &service.statuses().map_err(super::integrations::core)?,
        )),
    }
}

fn active_accounts(statuses: &[broscribe_integrations::IntegrationStatus]) -> Vec<IntegrationId> {
    statuses
        .iter()
        .filter(|s| !s.integration.is_native_calendar())
        .filter(|s| {
            s.state.status == broscribe_integrations::AccountStatus::Active
                || !s.microsoft_accounts.is_empty()
        })
        .map(|s| s.integration)
        .collect()
}

/// A provider or Microsoft account a directory or photo read could not use, as
/// its `errors[]` entry: `{integration, code, message}`, and for a Microsoft
/// account also its `account`, `generation` and `account_label`. The failure is
/// the sanitized [`PublicError`], never raw provider text or a local path.
#[derive(Debug, serde::Serialize)]
struct AccountFailure {
    integration: IntegrationId,
    #[serde(flatten)]
    account: Option<FailedAccount>,
    #[serde(flatten)]
    error: PublicError,
}

/// The Microsoft account an [`AccountFailure`] belongs to, as the account list
/// read it.
#[derive(Debug, serde::Serialize)]
struct FailedAccount {
    account: AccountRef,
    generation: u64,
    account_label: Option<String>,
}

impl AccountFailure {
    fn provider(integration: IntegrationId, error: &IntegrationError) -> Self {
        Self {
            integration,
            account: None,
            error: error.public(),
        }
    }

    fn account(
        integration: IntegrationId,
        account: MicrosoftAccount,
        error: &IntegrationError,
    ) -> Self {
        Self {
            integration,
            account: Some(FailedAccount {
                account: account.account,
                generation: account.generation,
                account_label: account.identity.display_name,
            }),
            error: error.public(),
        }
    }
}

/// Human output of the failures: `integration[/account]: message` each.
fn write_account_errors(
    out: &mut dyn std::io::Write,
    errors: &[AccountFailure],
) -> std::io::Result<()> {
    for failure in errors {
        write!(out, "{}", failure.integration)?;
        if let Some(failed) = &failure.account {
            write!(out, "/{}", failed.account.account_id)?;
        }
        writeln!(out, ": {}", failure.error.message)?;
    }
    Ok(())
}

/// One directory match under its provider; a Microsoft account's match
/// carries its account and generation in `person.source`.
#[derive(Debug, serde::Serialize)]
struct DirectoryHit {
    integration: IntegrationId,
    person: DirectoryPerson,
}

/// `people lookup` output, `{results, errors}`: every account's matches
/// beside the failures of the accounts that could not be searched.
#[derive(Debug, serde::Serialize)]
struct DirectoryLookup {
    results: Vec<DirectoryHit>,
    errors: Vec<AccountFailure>,
}

impl DirectoryLookup {
    fn found(&mut self, integration: IntegrationId, people: Vec<DirectoryPerson>) {
        self.results
            .extend(people.into_iter().map(|person| DirectoryHit {
                integration,
                person,
            }));
    }

    /// `integration[/account]  name  email` per match, then the failures.
    fn write_human(&self, out: &mut dyn std::io::Write) -> std::io::Result<()> {
        for hit in &self.results {
            write!(out, "{}", hit.integration)?;
            if let Some(source) = &hit.person.source {
                write!(out, "/{}", source.account.account_id)?;
            }
            writeln!(
                out,
                "  {}  {}",
                hit.person.name.as_deref().unwrap_or(""),
                hit.person.email.as_deref().unwrap_or("")
            )?;
        }
        write_account_errors(out, &self.errors)
    }
}

/// Account-isolated directory result used by the CLI JSON boundary.
fn directory_lookup(
    service: &broscribe_integrations::Integrations,
    query: &str,
    integration: Option<crate::cli::IntegrationArg>,
    account: Option<&str>,
) -> Result<DirectoryLookup> {
    let query = query.trim();
    if query.is_empty() {
        return Err(Error::InvalidInput("directory query is empty".into()));
    }
    let account = account
        .map(super::integrations::qualified_account)
        .transpose()?;
    let mut lookup = DirectoryLookup {
        results: Vec::new(),
        errors: Vec::new(),
    };
    if let Some(account) = account {
        let id = IntegrationId::parse(account.integration.as_str())
            .map_err(super::integrations::core)?;
        if integration.is_some_and(|selected| IntegrationId::from(selected) != id) {
            return Err(Error::InvalidInput(
                "--integration and --account disagree".into(),
            ));
        }
        let result = service
            .account_directory(&account, query)
            .map_err(super::integrations::core)?;
        lookup.found(id, result.people);
        return Ok(lookup);
    }
    for id in directory_accounts(service, integration)? {
        if id == IntegrationId::MicrosoftGraph {
            match service.list_accounts(Some(id)) {
                Ok(accounts) => {
                    for account in accounts {
                        match service.account_directory(&account.account, query) {
                            Ok(result) => lookup.found(id, result.people),
                            Err(error) => lookup
                                .errors
                                .push(AccountFailure::account(id, account, &error)),
                        }
                    }
                }
                Err(error) => lookup.errors.push(AccountFailure::provider(id, &error)),
            }
        } else {
            match service.directory(id, query) {
                Ok(people) => lookup.found(id, people),
                Err(error) => lookup.errors.push(AccountFailure::provider(id, &error)),
            }
        }
    }
    Ok(lookup)
}

/// Explicit lookup never creates a local identity.
pub(super) fn lookup_people(
    ctx: &mut Ctx<'_>,
    query: &str,
    integration: Option<crate::cli::IntegrationArg>,
    account: Option<&str>,
) -> Result<()> {
    let service = super::integrations::service(ctx)?;
    let lookup = directory_lookup(&service, query, integration, account)?;
    ctx.emit_try_lazy(|| to_value(&lookup), |out| lookup.write_human(out))
}

/// A photo cached from `integration`'s directory.
#[derive(Debug, serde::Serialize)]
struct CachedPhoto {
    integration: IntegrationId,
    path: PathBuf,
}

/// `people photo` keeps the plural JSON fields for the single selected source.
#[derive(Debug, serde::Serialize)]
struct PersonPhotos {
    person_id: PersonId,
    photos: Vec<CachedPhoto>,
    errors: Vec<AccountFailure>,
}

impl PersonPhotos {
    fn new(
        person_id: PersonId,
        integration: IntegrationId,
        explicit: bool,
        cached: broscribe_integrations::Result<Option<PathBuf>>,
    ) -> Result<Self> {
        let mut output = Self {
            person_id,
            photos: Vec::new(),
            errors: Vec::new(),
        };
        match cached {
            Ok(Some(path)) => output.photos.push(CachedPhoto { integration, path }),
            Ok(None) => {}
            Err(error) if explicit => return Err(super::integrations::core(error)),
            Err(error) => output
                .errors
                .push(AccountFailure::provider(integration, &error)),
        }
        Ok(output)
    }

    /// Each cached photo's path, then the failures.
    fn write_human(&self, out: &mut dyn std::io::Write) -> std::io::Result<()> {
        for photo in &self.photos {
            writeln!(out, "{}", photo.path.display())?;
        }
        write_account_errors(out, &self.errors)
    }
}

pub(super) fn person_photo(
    ctx: &mut Ctx<'_>,
    reference: &str,
    account: Option<&str>,
) -> Result<()> {
    let config = ctx.config()?;
    let lib = ctx.library_existing(&config)?;
    let person = super::require_person(&lib, reference)?;
    let service = super::integrations::service(ctx)?;
    let account = account
        .map(super::integrations::qualified_account)
        .transpose()?;
    let id = if let Some(account) = &account {
        IntegrationId::parse(account.integration.as_str()).map_err(super::integrations::core)?
    } else {
        // A photo mutates local identity state: never choose a corporate account implicitly.
        IntegrationId::Google
    };
    let cached = cache_matching_photo(&service, &lib, &person, id, account.as_ref());
    let photos = PersonPhotos::new(person.id, id, account.is_some(), cached)?;
    ctx.emit_try_lazy(|| to_value(&photos), |out| photos.write_human(out))
}

/// Cache only exact local e-mail matches, never fuzzy display-name matches.
fn cache_matching_photo(
    service: &broscribe_integrations::Integrations,
    lib: &broscribe_core::Library,
    person: &broscribe_core::schema::Person,
    id: IntegrationId,
    account: Option<&AccountRef>,
) -> broscribe_integrations::Result<Option<PathBuf>> {
    let person_exists = |_: &str| lib.load_person(&person.id).is_ok();
    for email in &person.emails {
        let people = match account {
            Some(account) => service.account_directory_for_email(account, email)?.people,
            None => service.directory_for_email(id, email)?,
        };
        for remote in people {
            if !remote
                .email
                .as_deref()
                .is_some_and(|e| e.eq_ignore_ascii_case(email))
            {
                continue;
            }
            let photo = if let Some(source) = &remote.source {
                service.cache_account_photo(
                    &source.account,
                    source.generation,
                    person.id.as_str(),
                    &remote,
                    &person_exists,
                )?
            } else {
                service.cache_photo(id, person.id.as_str(), &remote, &person_exists)?
            };
            if let Some(path) = photo {
                return Ok(Some(path));
            }
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use broscribe_integrations::{AccountState, AccountStatus, IntegrationStatus};

    #[test]
    fn directory_json_preserves_success_and_qualifies_another_accounts_failure() {
        use broscribe_integrations::{Endpoints, Integrations, IntegrationsConfig, account_dir};
        use broscribe_platform::{
            SecretStore as _,
            fakes::{FakeBrowserLauncher, FakeSecretStore},
        };
        use std::{
            io::{Read as _, Write as _},
            net::TcpListener,
            sync::Arc,
            time::{Duration, Instant},
        };
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            for _ in 0..2 {
                let start = Instant::now();
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(error)
                            if error.kind() == std::io::ErrorKind::WouldBlock
                                && start.elapsed() < Duration::from_secs(5) =>
                        {
                            std::thread::sleep(Duration::from_millis(2));
                        }
                        Err(error) => panic!("synthetic directory server: {error}"),
                    }
                };
                // A stream accepted from a non-blocking listener inherits that mode
                // on some platforms (macOS): reads block, bounded by the timeout.
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut header = Vec::new();
                while !header.ends_with(b"\r\n\r\n") {
                    let mut byte = [0];
                    stream.read_exact(&mut byte).unwrap();
                    header.push(byte[0]);
                }
                let header = String::from_utf8(header).unwrap();
                assert!(
                    header.starts_with("GET /directory/users?"),
                    "Only directory reads, never authentication: {header}"
                );
                let body = r#"{"value":[{"id":"synthetic-person","displayName":"Synthetic Person","mail":"synthetic@example.invalid"}]}"#;
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            }
        });
        let temp = tempfile::tempdir().unwrap();
        let secrets = Arc::new(FakeSecretStore::default());
        let browser = Arc::new(FakeBrowserLauncher::default());
        let blocked = "11111111111111111111111111111111";
        let successful = "22222222222222222222222222222222";
        let dir = account_dir(temp.path(), IntegrationId::MicrosoftGraph);
        std::fs::create_dir_all(&dir).unwrap();
        let accounts = [blocked, successful].iter().map(|handle| {
            let key = format!("integration/microsoft-graph/accounts/{handle}/tokens/33333333333333333333333333333333");
            secrets.set(&key, r#"{"access_token":"synthetic-access","refresh_token":"synthetic-refresh","expires_at":4102444800,"scope":"User.Read Calendars.Read User.ReadBasic.All"}"#).unwrap();
            json!({"view":{
                "account":{"integration":"microsoft-graph","account_id":handle},
                "identity":{"authority_host":"127.0.0.1","resource_tenant_id":"synthetic-tenant","object_id":handle,
                    "client_id":"synthetic-client","verified_addresses":[]},
                "generation":5,"selection_generation":1,"status":"active",
                "access_error":if *handle == blocked {Some("conditional_access_blocked")} else {None},
                "granted_scopes":["User.Read","Calendars.Read","User.ReadBasic.All"],"selected_calendars":[],
                "calendar":"available","directory":"available","shared_calendars":"not_requested",
                "microsoft365_groups":"not_requested","target_results":[]
            },"secret_key":key,"authorized_scopes":["User.Read","Calendars.Read","User.ReadBasic.All"]})
        }).collect::<Vec<_>>();
        broscribe_core::fsutil::write_json_atomic(
            &dir.join("accounts.json"),
            &json!({
                "version":1,"accounts":accounts,"pending_secrets":[],"attempts":[],
                "legacy_quarantined":false,"legacy_checked":true
            }),
        )
        .unwrap();
        let config_text = "[integration.microsoft-graph]\nclient_id='synthetic-client'\n";
        std::fs::write(temp.path().join("config.toml"), config_text).unwrap();
        let config = IntegrationsConfig::parse(config_text).unwrap();
        let service = Integrations::new(
            temp.path(),
            config,
            secrets,
            browser.clone(),
            Arc::new(|_| {}),
        )
        .unwrap()
        .with_endpoints(
            IntegrationId::MicrosoftGraph,
            Endpoints {
                authorize: format!("{base}/authorize"),
                token: format!("{base}/token"),
                api: format!("{base}/api"),
                directory_api: format!("{base}/directory"),
                revoke: None,
            },
        );
        let blocked_error = IntegrationError::ConditionalAccessBlocked.public();
        for provider in [None, Some(crate::cli::IntegrationArg::MicrosoftGraph)] {
            let lookup = directory_lookup(&service, "Synthetic", provider, None).unwrap();
            // `people lookup --json` emits exactly this value.
            let output = to_value(&lookup).unwrap();
            assert_eq!(output.as_object().unwrap().len(), 2, "{output}");
            assert_eq!(output["results"].as_array().unwrap().len(), 1, "{output}");
            let hit = &output["results"][0];
            assert_eq!(hit.as_object().unwrap().len(), 2, "{output}");
            assert_eq!(hit["integration"], "microsoft-graph");
            assert_eq!(hit["person"]["remote_id"], "synthetic-person");
            assert_eq!(hit["person"]["name"], "Synthetic Person");
            assert_eq!(hit["person"]["email"], "synthetic@example.invalid");
            assert_eq!(
                hit["person"]["source"],
                json!({
                    "account": {"integration": "microsoft-graph", "account_id": successful},
                    "generation": 5,
                })
            );
            // The healthy account's result survives; the blocked account is
            // qualified by account, generation and label beside its finite error.
            assert_eq!(
                output["errors"],
                json!([{
                    "integration": "microsoft-graph",
                    "account": {"integration": "microsoft-graph", "account_id": blocked},
                    "generation": 5,
                    "account_label": null,
                    "code": "conditional_access_blocked",
                    "message": blocked_error.message,
                }])
            );
            let mut human = Vec::new();
            lookup.write_human(&mut human).unwrap();
            assert_eq!(
                String::from_utf8(human).unwrap(),
                format!(
                    "microsoft-graph/{successful}  Synthetic Person  synthetic@example.invalid\n\
                     microsoft-graph/{blocked}: {}\n",
                    blocked_error.message
                )
            );
        }
        let error = directory_lookup(
            &service,
            "Synthetic",
            None,
            Some(&format!("microsoft-graph/{blocked}")),
        )
        .unwrap_err();
        assert_eq!(error.code(), "conditional_access_blocked");
        assert!(browser.opened.lock().unwrap().is_empty());
        server.join().unwrap();
    }

    fn status(integration: IntegrationId, status: AccountStatus) -> IntegrationStatus {
        IntegrationStatus {
            integration,
            configured: true,
            state: AccountState {
                status,
                ..Default::default()
            },
            admin_controlled_scopes: Vec::new(),
            system_calendar: None,
            microsoft_accounts: Vec::new(),
            client_secret_stored: None,
        }
    }

    #[test]
    fn implicit_directory_uses_only_signed_in_accounts() {
        let ids = active_accounts(&[
            status(IntegrationId::SystemCalendar, AccountStatus::Active),
            status(IntegrationId::MicrosoftGraph, AccountStatus::ReauthRequired),
            status(IntegrationId::Google, AccountStatus::Active),
        ]);
        // An active native-calendar account is never a directory or photo source.
        assert_eq!(ids, [IntegrationId::Google]);
    }

    #[test]
    fn photo_output_reports_one_source_and_sanitizes_implicit_failures() {
        let person = PersonId::parse("p-0a1b2c").unwrap();
        let google = |result| {
            PersonPhotos::new(person.clone(), IntegrationId::Google, false, result).unwrap()
        };
        let path = PathBuf::from("/synthetic/photos/p-0a1b2c.jpg");
        let photos = google(Ok(Some(path.clone())));
        assert_eq!(
            to_value(&photos).unwrap(),
            json!({"person_id": "p-0a1b2c", "photos": [{"integration": "google", "path": path}], "errors": []})
        );
        let mut human = Vec::new();
        photos.write_human(&mut human).unwrap();
        assert_eq!(
            String::from_utf8(human).unwrap(),
            format!("{}\n", path.display())
        );
        assert_eq!(
            to_value(&google(Ok(None))).unwrap(),
            json!({"person_id": "p-0a1b2c", "photos": [], "errors": []})
        );

        let private = std::path::Path::new("/synthetic/private/state.json");
        let failure =
            || IntegrationError::Core(Error::io_at(private, std::io::Error::other("synthetic")));
        let photos = google(Err(failure()));
        let sanitized = failure().public();
        // `people photo --json` emits exactly this value.
        let output = to_value(&photos).unwrap();
        assert_eq!(
            output,
            json!({
                "person_id": "p-0a1b2c",
                "photos": [],
                "errors": [{
                    "integration": "google",
                    "code": sanitized.code,
                    "message": sanitized.message,
                }],
            })
        );
        assert!(
            !output.to_string().contains("/synthetic/private"),
            "{output}"
        );
        let mut human = Vec::new();
        photos.write_human(&mut human).unwrap();
        let human = String::from_utf8(human).unwrap();
        assert_eq!(human, format!("google: {}\n", sanitized.message));
        assert!(!human.contains("/synthetic/private"), "{human}");
        let transient = || IntegrationError::Transient("synthetic outage".into());
        assert_eq!(
            to_value(&google(Err(transient())).errors).unwrap(),
            json!([{
                "integration": "google",
                "code": "transient",
                "message": transient().public().message,
            }])
        );
        // An explicit account's failure is the command's failure.
        let error = PersonPhotos::new(
            person,
            IntegrationId::MicrosoftGraph,
            true,
            Err(transient()),
        )
        .unwrap_err();
        assert_eq!(error.code(), "transient");
    }
}
