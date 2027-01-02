//! An explicit local request, separate from transcript and model search.
//! No query echo or screen content in error messages.

use crate::Ctx;
use crate::cli::VisualCmd;
use broscribe_core::{
    Error, MeetingId, Result,
    ledger::visual::{
        self, ScreenCopy, ScreenDestination as Destination, ScreenIndex, ScreenReference,
    },
    render::format_hms,
    schema,
};
use serde::Deserialize;
use serde_json::json;

pub(super) fn run(ctx: &mut Ctx<'_>, action: VisualCmd) -> Result<()> {
    if ctx.request_cancel.is_some() {
        return Err(Error::Unsupported(
            "Screen text is available only in the terminal.".into(),
        ));
    }
    match action {
        VisualCmd::Search {
            query_stdin: true,
            limit,
        } => search(ctx, limit as usize),
        VisualCmd::Draft {
            spec_stdin: true,
            confirm,
        } => draft(ctx, confirm),
        VisualCmd::Copies { meeting } => copies(ctx, &meeting),
        _ => Err(Error::InvalidInput(
            "Read screen requests from stdin.".into(),
        )),
    }
}

fn search(ctx: &mut Ctx<'_>, limit: usize) -> Result<()> {
    let query = String::from_utf8(ctx.input_bytes("screen search query", 4096)?)
        .map_err(|_| Error::InvalidInput("Expected a UTF-8 phrase on stdin.".into()))?;
    if !query.chars().any(char::is_alphanumeric) {
        return Err(Error::InvalidInput(
            "Include a letter or number in the search.".into(),
        ));
    }
    let lib = ctx.library_existing(&ctx.config()?)?;
    let mut rows = lib.write(|tx| {
        let hits = ScreenIndex::rebuild(tx)?.search(tx, &query, limit + 1)?;
        let mut rows = Vec::new();
        for hit in hits {
            let source = hit.reference()?;
            if let Some(row) = hit.with_excerpt(tx, |meeting, cue, end| {
                let value = json!({
                    "origin": "screen", "source": source, "meeting_id": meeting, "excerpt_id": cue.id,
                    "revision": cue.revision, "app": cue.app.as_str(), "area": cue.area,
                    "kind": cue.kind, "method": cue.method, "text": cue.text,
                    "first_ms": cue.first_ms, "last_ms": cue.last_ms, "expires_at": end,
                });
                let line = format!(
                    "{}  {}  {}  {}",
                    meeting,
                    format_hms(cue.first_ms as f64 / 1000.0),
                    cue.app.as_str(),
                    cue.text
                );
                (end, value, line)
            })? {
                rows.push(row);
            }
        }
        Ok(rows)
    })?;
    let now = schema::now();
    rows.retain(|(end, ..)| *end > now);
    let more = rows.len() > limit;
    rows.truncate(limit);
    ctx.emit_lazy(
        || json!({"results": rows.iter().map(|(_, value, _)| value).collect::<Vec<_>>(), "has_more": more}),
        |out| {
            if rows.is_empty() {
                return writeln!(out, "No matching saved screen text.");
            }
            writeln!(out, "Seen on screen")?;
            for (_, _, line) in &rows {
                writeln!(out, "{line}")?;
            }
            if more {
                writeln!(out, "Showing the first {limit} matches. Narrow your search to see others.")?;
            }
            Ok(())
        },
    )
}

fn label(destination: Destination) -> &'static str {
    match destination {
        Destination::Note => "Note",
        Destination::Task => "Task",
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Draft {
    source: ScreenReference,
    destination: Destination,
    // Omission starts a new draft. Reject null rather than silently
    // repopulating a cleared edit with the original screen text.
    #[serde(default, deserialize_with = "edited_text")]
    text: Option<String>,
}

fn edited_text<'de, D: serde::Deserializer<'de>>(input: D) -> Result<Option<String>, D::Error> {
    String::deserialize(input).map(Some)
}

fn draft(ctx: &mut Ctx<'_>, confirm: bool) -> Result<()> {
    let bytes = ctx.input_bytes("screen draft", 32 * 1024)?;
    let spec: Draft = serde_json::from_slice(&bytes).map_err(|_| {
        Error::InvalidInput(
            "Expected a screen source, a note or task destination and optional text.".into(),
        )
    })?;
    let lib = ctx.library_existing(&ctx.config()?)?;
    let kind = label(spec.destination);
    if confirm {
        let copy = ScreenCopy {
            source: spec.source,
            destination: spec.destination,
            text: spec.text.ok_or_else(|| {
                Error::InvalidInput("Include the reviewed text to keep a local copy.".into())
            })?,
        };
        let meeting = lib.write(|tx| visual::save_screen_copy(tx, copy))?;
        return ctx.emit_lazy(
            || json!({"saved": true, "origin": "screen", "meeting_id": meeting, "destination": spec.destination}),
            |out| writeln!(out, "{kind} saved locally with {meeting}. It stays after the excerpt expires."),
        );
    }
    if let Some(text) = &spec.text {
        visual::validate_screen_edit(text)?;
    }
    let (meeting, app, first_ms, end, text) = lib
        .write(|tx| {
            spec.source.with_excerpt(tx, |meeting, cue, end| {
                (
                    meeting.clone(),
                    cue.app.as_str().to_owned(),
                    cue.first_ms,
                    end,
                    spec.text.unwrap_or_else(|| cue.text.clone()),
                )
            })
        })?
        .filter(|(_, _, _, end, _)| *end > schema::now())
        .ok_or_else(|| Error::NotFound("The saved screen excerpt is unavailable.".into()))?;

    ctx.emit_lazy(
        || {
            json!({
                "saved": false, "origin": "screen", "meeting_id": meeting,
                "app": app, "first_ms": first_ms, "expires_at": end,
                "draft": {"source": spec.source, "destination": spec.destination, "text": text},
            })
        },
        |out| {
            writeln!(out, "{kind} draft for {meeting} (not saved)")?;
            writeln!(
                out,
                "Seen on screen in {app} at {}. Source expires {end}.",
                format_hms(first_ms as f64 / 1000.0)
            )?;
            writeln!(
                out,
                "A confirmed copy stays with this meeting after the excerpt expires."
            )?;
            writeln!(out, "{text}")
        },
    )
}

fn copies(ctx: &mut Ctx<'_>, meeting: &MeetingId) -> Result<()> {
    let lib = ctx.library_existing(&ctx.config()?)?;
    let saved = lib.write(|tx| visual::screen_copies(tx, meeting))?;
    ctx.emit_lazy(
        || json!({"origin": "screen", "meeting_id": meeting, "copies": saved.items, "unavailable": saved.unavailable}),
        |out| {
            writeln!(out, "Local screen copies for {meeting}")?;
            if saved.items.is_empty() && saved.unavailable == 0 {
                writeln!(out, "No saved copies.")?;
            }
            for item in &saved.items {
                writeln!(out, "{}  {}", label(item.destination), item.text)?;
            }
            if saved.unavailable > 0 {
                writeln!(out, "Unavailable copies: {}", saved.unavailable)?;
            }
            Ok(())
        },
    )
}
