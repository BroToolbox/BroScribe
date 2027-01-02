//! An explicit local request, separate from transcript and model search.
//! No query echo or screen content in error messages.

use crate::Ctx;
use crate::cli::VisualCmd;
use broscribe_core::{Error, Result, ledger::visual::ScreenIndex, render::format_hms, schema};
use serde_json::json;

pub(super) fn run(ctx: &mut Ctx<'_>, action: VisualCmd) -> Result<()> {
    let VisualCmd::Search { query_stdin, limit } = action;
    if !query_stdin || ctx.request_cancel.is_some() {
        return Err(Error::Unsupported(
            "Use visual search --query-stdin in the terminal.".into(),
        ));
    }
    let query = String::from_utf8(ctx.input_bytes("screen search query", 4096)?)
        .map_err(|_| Error::InvalidInput("Expected a UTF-8 phrase on stdin.".into()))?;
    if !query.chars().any(char::is_alphanumeric) {
        return Err(Error::InvalidInput(
            "Include a letter or number in the search.".into(),
        ));
    }
    let lib = ctx.library_existing(&ctx.config()?)?;
    let limit = limit as usize;
    let mut rows = lib.write(|tx| {
        let hits = ScreenIndex::rebuild(tx)?.search(tx, &query, limit + 1)?;
        let mut rows = Vec::new();
        for hit in hits {
            if let Some(row) = hit.with_excerpt(tx, |meeting, cue, end| {
                let value = json!({
                    "origin": "screen", "meeting_id": meeting, "excerpt_id": cue.id,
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
