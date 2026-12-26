//! `export <meeting> [--include …] [--format md|txt|json|srt] [--no-timestamps]
//! [--translation tag] [--out <file>|-]` and filtered batch
//! `export --out-dir <dir> [--query …] [--person …] [--tag …] [--topic …]
//! [--since …] [--until …] [--dry-run | --expect-preview <token>]` (design §11):
//! the transcript and generated content of one meeting or a frozen filtered
//! batch, names filled in and stale sections marked.
//!
//! Single-meeting export writes to stdout without `--out` (or with `-`) or to a
//! file outside the library and profile data folder (mode 0600 on Unix).
//! Filtered batch export validates `--out-dir` outside both roots via
//! `CheckedExportDir`, re-verifies the directory identity on every write, writes
//! unique no-clobber files (`<YYYY-MM-DD-slug-id>.<ext>`, mode 0600 on Unix and
//! destination folder permissions on Windows), keeps Saved Notes off by default,
//! and reports per-meeting outcomes, partial results and cooperative cancellation.

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use broscribe_core::cleanup::CheckedExportDir;
use broscribe_core::confirmation;
use broscribe_core::export::{
    ExportFormat, ExportSection, batch_export_filename, exports_translation,
};
use broscribe_core::index::Index;
use broscribe_core::library::MeetingLookup;
use broscribe_core::schema::Meeting;
use broscribe_core::{Error, Library, MeetingId, Result};
use chrono::{DateTime, FixedOffset};
use serde_json::{Value, json};

use super::meeting_id;
use crate::Ctx;
use crate::cli::ExportArgs;
use crate::query::{
    SearchFilters, export_doc_with_notes_options, export_loaded_doc_with_notes_options,
    search_query,
};

/// Exit code of a batch export stopped by Ctrl-C / SIGTERM after reporting
/// what it finished.
const INTERRUPTED_EXIT: i32 = 130;

const EXPORT_STOP_NOTICE: &str =
    "Stopping before the next meeting export; press Ctrl-C again to quit now.";

pub(super) use broscribe_core::export::outside_profile_parent;

pub(super) fn export_path_text(path: &Path) -> Result<&str> {
    path.to_str().ok_or_else(|| {
        Error::InvalidInput("Choose an export destination with a valid UTF-8 path.".into())
    })
}

/// MCP file writers share the same destination policy and pin the canonical
/// parent directory handle before any rendering or decoding runs.
pub(super) fn mcp_export_destination(
    data_dir: &Path,
    library: &Path,
    path: &Path,
    extension: &str,
) -> Result<(CheckedExportDir, OsString)> {
    let destination_error = || {
        Error::InvalidInput(format!(
            "Choose a new .{extension} file outside the library and data folder. Hidden files and stdout are unavailable."
        ))
    };
    let name = path
        .file_name()
        .filter(|name| {
            let bytes = name.as_encoded_bytes();
            !bytes.starts_with(b".") && !bytes.contains(&b':')
        })
        .ok_or_else(destination_error)?
        .to_os_string();
    if !path
        .extension()
        .and_then(|value| value.to_str())
        .is_some_and(|value| value.eq_ignore_ascii_case(extension))
    {
        return Err(destination_error());
    }
    let parent = outside_profile_parent(data_dir, library, path)?.ok_or_else(destination_error)?;
    Ok((CheckedExportDir::open(parent)?, name))
}

pub(super) fn run(ctx: &mut Ctx<'_>, a: ExportArgs) -> Result<()> {
    if let Some(out_dir) = a.out_dir.clone() {
        return run_batch(ctx, a, out_dir);
    }
    run_single(ctx, a)
}

fn run_single(ctx: &mut Ctx<'_>, a: ExportArgs) -> Result<()> {
    let meeting = a
        .meeting
        .as_deref()
        .ok_or_else(|| Error::InvalidInput("Give a meeting ID or --out-dir.".into()))?;
    let id = meeting_id(meeting)?;
    let config = ctx.config()?;
    let lib = ctx.library_existing(&config)?;
    let format = ExportFormat::from(a.format);
    let destination = if ctx.request_library.is_some() {
        let path = a.out.as_deref().ok_or_else(|| {
            Error::InvalidInput("Choose a destination file for the export.".into())
        })?;
        let (checked_dir, name) =
            mcp_export_destination(ctx.data_dir(), lib.root(), path, format.extension())?;
        let path_text = export_path_text(path)?.to_owned();
        Some((checked_dir, name, path_text))
    } else if let Some(path) = a.out.as_deref().filter(|p| p.as_os_str() != "-") {
        let path_text = export_path_text(path)?.to_owned();
        let invalid = || {
            Error::InvalidInput(
                "Choose an existing folder outside the BroScribe library and data folder.".into(),
            )
        };
        let parent =
            outside_profile_parent(ctx.data_dir(), lib.root(), path)?.ok_or_else(invalid)?;
        let name = path.file_name().ok_or_else(invalid)?.to_os_string();
        let checked_dir = CheckedExportDir::open(parent)?;
        Some((checked_dir, name, path_text))
    } else {
        None
    };
    let doc = export_doc_with_notes_options(
        &lib,
        &id,
        &a.include,
        format,
        !a.no_timestamps,
        a.include_saved_notes,
        a.include_timed_notes,
        a.translation.as_deref(),
        a.saved_notes_revision.as_deref(),
    )?;
    for s in &doc.omitted {
        ctx.note(format!("note: {id} has no {s}; left out"));
    }
    match destination {
        Some((checked_dir, name, path_text)) => {
            if ctx.request_library.is_some() || ctx.request_cancel.is_some() {
                ctx.check_request_cancelled()?;
                checked_dir.write_new_private_file(&name, doc.content.as_bytes())?;
            } else {
                checked_dir.write_private_file(&name, doc.content.as_bytes())?;
            }
            ctx.emit(
                json!({ "path": path_text, "sections": doc.sections, "omitted": doc.omitted }),
                |out| writeln!(out, "Exported {id} to {path_text}"),
            )
        }
        None => ctx.emit(
            json!({ "content": doc.content, "sections": doc.sections, "omitted": doc.omitted }),
            |out| {
                write!(out, "{}", doc.content)?;
                if !doc.content.ends_with('\n') {
                    writeln!(out)?;
                }
                Ok(())
            },
        ),
    }
}

#[derive(Clone, Debug, serde::Serialize)]
struct PlannedExport {
    meeting_id: MeetingId,
    title: Option<String>,
    started_at: DateTime<FixedOffset>,
    filename: String,
    exists: bool,
}

#[derive(Debug, Default)]
struct BatchExport {
    exported: Vec<Value>,
    failed: Vec<Value>,
    not_started: Vec<MeetingId>,
}

impl BatchExport {
    fn interrupted(&self) -> bool {
        !self.not_started.is_empty()
    }

    fn status(&self) -> &'static str {
        if self.interrupted() {
            "interrupted"
        } else if self.failed.is_empty() {
            "complete"
        } else if self.exported.is_empty() {
            "failed"
        } else {
            "partial"
        }
    }
}

fn export_batch_each(
    planned: &[PlannedExport],
    cancelled: &AtomicBool,
    mut export_one: impl FnMut(&PlannedExport) -> Result<Value>,
) -> BatchExport {
    let mut batch = BatchExport::default();
    for (i, item) in planned.iter().enumerate() {
        if cancelled.load(Ordering::SeqCst) {
            batch
                .not_started
                .extend(planned[i..].iter().map(|entry| entry.meeting_id.clone()));
            break;
        }
        match export_one(item) {
            Ok(row) => batch.exported.push(row),
            // Only an explicit pre-write cancellation check marks this meeting
            // unstarted; a real write or sync failure is always recorded under
            // `failed`, after which the loop stops before the next meeting.
            Err(error) if error.code() == "cancelled" => {
                batch
                    .not_started
                    .extend(planned[i..].iter().map(|entry| entry.meeting_id.clone()));
                break;
            }
            Err(error) => batch.failed.push(json!({
                "meeting_id": item.meeting_id,
                "filename": item.filename,
                "code": error.code(),
                "message": error.to_string(),
            })),
        }
    }
    batch
}

fn validate_batch_options(a: &ExportArgs, format: ExportFormat) -> Result<Vec<ExportSection>> {
    if a.limit == Some(0) {
        return Err(Error::InvalidInput("--limit must be at least 1".into()));
    }
    let sections = a
        .include
        .iter()
        .map(|s| ExportSection::parse(s.trim()))
        .collect::<Result<Vec<_>>>()?;
    if format == ExportFormat::Srt && sections.iter().any(|s| *s != ExportSection::Transcript) {
        return Err(Error::InvalidInput(
            "an .srt export holds the transcript only (include: transcript)".into(),
        ));
    }
    if a.translation.is_some() {
        if !exports_translation(format) {
            return Err(Error::InvalidInput(
                "a translation is exported as md or srt only".into(),
            ));
        }
        if !sections.is_empty() && !sections.contains(&ExportSection::Transcript) {
            return Err(Error::InvalidInput(
                "a translation applies to the transcript, which this export does not include"
                    .into(),
            ));
        }
    }
    Ok(sections)
}

fn load_batch_meeting(
    lib: &Library,
    lookup: Option<&MeetingLookup<'_>>,
    id: &MeetingId,
    format: ExportFormat,
) -> Result<Meeting> {
    if let Some(lookup) = lookup {
        let found = if format == ExportFormat::Srt {
            lookup.load(id)
        } else {
            lookup.find_without_words(id).map(|(_, meeting)| meeting)
        };
        match found {
            Ok(meeting) => return Ok(meeting),
            Err(Error::NotFound(_)) => {}
            Err(error) => return Err(error),
        }
    }
    if format == ExportFormat::Srt {
        lib.load_meeting(id)
    } else {
        lib.load_meeting_without_words(id)
    }
}

fn run_batch(ctx: &mut Ctx<'_>, a: ExportArgs, out_dir: PathBuf) -> Result<()> {
    if ctx.request_library.is_some() {
        return Err(Error::InvalidInput(
            "Batch export is available on the command line only.".into(),
        ));
    }
    let _ = export_path_text(&out_dir)?;
    let format = ExportFormat::from(a.format);
    let parsed_sections = validate_batch_options(&a, format)?;
    let include_saved_notes =
        a.include_saved_notes && parsed_sections.contains(&ExportSection::Notes);

    let config = ctx.config()?;
    let lib = ctx.library_existing(&config)?;
    let dest = CheckedExportDir::open_outside(ctx.data_dir(), lib.root(), &out_dir)?;
    let out_dir_text = export_path_text(dest.path())?.to_owned();

    let now = ctx.deps.clock.now();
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
            limit: a.limit,
        },
        now,
    )?;
    q.meeting_order = a.order.map(Into::into).unwrap_or_default();
    ctx.try_review_index_upgrade(&lib)?;
    let index = Index::open_unmigrated(lib.root())?.with_review_config(&config);
    let hits = index.search_meetings(&q)?;

    let mut seen = HashSet::new();
    let mut planned = Vec::with_capacity(hits.len());
    for hit in hits {
        if !seen.insert(hit.meeting_id.clone()) {
            continue;
        }
        let filename = batch_export_filename(
            &hit.started_at,
            hit.title.as_deref(),
            &hit.meeting_id,
            format,
        );
        let exists = dest.entry_exists(OsStr::new(&filename))?;
        planned.push(PlannedExport {
            meeting_id: hit.meeting_id,
            title: hit.title,
            started_at: hit.started_at,
            filename,
            exists,
        });
    }
    let existing_conflicts = planned.iter().filter(|entry| entry.exists).count();
    let new_files = planned.len() - existing_conflicts;

    let preview_report = json!({
        "dry_run": true,
        "out_dir": out_dir_text,
        "format": format,
        "include_saved_notes": include_saved_notes,
        "meetings": planned.len(),
        "new_files": new_files,
        "existing_conflicts": existing_conflicts,
        "planned": planned,
    });
    let preview = super::maintenance_preview(
        &lib,
        "batch-export",
        preview_report,
        &(
            dest.path(),
            dest.identity(),
            format,
            &a.include,
            a.no_timestamps,
            include_saved_notes,
            &a.translation,
            &planned,
        ),
    )?;

    if a.dry_run {
        let value = super::preview_value(preview);
        return ctx.emit(value, |out| {
            if planned.is_empty() {
                return writeln!(out, "No matching meetings to export.");
            }
            if existing_conflicts > 0 {
                writeln!(
                    out,
                    "{} matching meeting(s): {new_files} new file(s) to create in {out_dir_text}, {existing_conflicts} existing file(s) would not be overwritten.",
                    planned.len()
                )?;
            } else {
                writeln!(
                    out,
                    "{} matching meeting(s): {new_files} new file(s) to create in {out_dir_text}.",
                    planned.len()
                )?;
            }
            for item in &planned {
                let mark = if item.exists { "  (exists)" } else { "" };
                writeln!(out, "{}  {}{mark}", item.meeting_id, item.filename)?;
            }
            writeln!(
                out,
                "Run with --dry-run --json to get the preview_confirmation token for --expect-preview."
            )?;
            Ok(())
        });
    }

    if let Some(expected) = &a.expect_preview {
        confirmation::admit(Some(expected.as_str()), || Ok(preview))?;
    }

    let cancelled = Arc::new(AtomicBool::new(false));
    if !planned.is_empty() {
        super::enrich::watch_interrupts(
            cancelled.clone(),
            EXPORT_STOP_NOTICE,
            ctx.background_notes(),
        );
    }

    let lookup = (!planned.is_empty())
        .then(|| lib.meeting_lookup().ok())
        .flatten();
    let batch = export_batch_each(&planned, &cancelled, |item| {
        let meeting = load_batch_meeting(&lib, lookup.as_ref(), &item.meeting_id, format)?;
        let doc = export_loaded_doc_with_notes_options(
            &lib,
            meeting,
            &a.include,
            format,
            !a.no_timestamps,
            include_saved_notes,
            None,
            a.translation.as_deref(),
            None,
        )?;
        if cancelled.load(Ordering::SeqCst) {
            return Err(Error::Service {
                code: "cancelled",
                message: "The export was cancelled before writing this file.".into(),
            });
        }
        dest.write_new_private_file(OsStr::new(&item.filename), doc.content.as_bytes())?;
        let path = dest.path().join(&item.filename);
        let path_text = export_path_text(&path)?;
        Ok(json!({
            "meeting_id": item.meeting_id,
            "filename": item.filename,
            "path": path_text,
            "sections": doc.sections,
            "omitted": doc.omitted,
        }))
    });

    let status = batch.status();
    let value = json!({
        "status": status,
        "out_dir": out_dir_text,
        "format": format,
        "include_saved_notes": include_saved_notes,
        "exported": batch.exported,
        "failed": batch.failed,
        "not_started": batch.not_started,
    });
    ctx.emit(value, |out| {
        if planned.is_empty() {
            return writeln!(out, "No matching meetings to export.");
        }
        for row in &batch.exported {
            writeln!(
                out,
                "Exported {} to {}",
                row["meeting_id"].as_str().unwrap_or_default(),
                row["path"].as_str().unwrap_or_default(),
            )?;
        }
        for row in &batch.failed {
            writeln!(
                out,
                "Failed {} ({}): [{}] {}",
                row["meeting_id"].as_str().unwrap_or_default(),
                row["filename"].as_str().unwrap_or_default(),
                row["code"].as_str().unwrap_or_default(),
                row["message"].as_str().unwrap_or_default(),
            )?;
        }
        if !batch.not_started.is_empty() {
            let ids: Vec<String> = batch.not_started.iter().map(ToString::to_string).collect();
            writeln!(
                out,
                "Not started (interrupted): {} meeting(s): {}",
                ids.len(),
                ids.join(", ")
            )?;
        }
        Ok(())
    })?;
    if batch.interrupted() {
        ctx.exit_code = Some(INTERRUPTED_EXIT);
    } else if !batch.failed.is_empty() {
        ctx.exit_code = Some(1);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn planned(ids: &[&str]) -> Vec<PlannedExport> {
        let now = broscribe_core::schema::now();
        ids.iter()
            .map(|id| PlannedExport {
                meeting_id: MeetingId::parse(id).unwrap(),
                title: Some("Synthetic".into()),
                started_at: now,
                filename: format!("2026-11-13-synthetic-{id}.md"),
                exists: false,
            })
            .collect()
    }

    #[test]
    fn f27_batch_export_reports_partial_results_and_cooperative_cancellation() {
        let items = planned(&["m-0000a1", "m-0000a2", "m-0000a3"]);
        let cancelled = AtomicBool::new(false);

        // Partial failure: one AlreadyExists failure leaves the rest exported.
        let partial = export_batch_each(&items, &cancelled, |item| {
            if item.meeting_id.as_str() == "m-0000a2" {
                Err(Error::AlreadyExists(item.filename.clone()))
            } else {
                Ok(json!({ "meeting_id": item.meeting_id, "filename": item.filename }))
            }
        });
        assert_eq!(partial.status(), "partial");
        assert_eq!(partial.exported.len(), 2);
        assert_eq!(partial.failed.len(), 1);
        assert_eq!(partial.failed[0]["code"], "already_exists");
        assert!(partial.not_started.is_empty());

        // Cooperative cancellation after the first meeting leaves the rest not_started.
        let interrupted = export_batch_each(&items, &cancelled, |item| {
            if item.meeting_id.as_str() == "m-0000a1" {
                cancelled.store(true, Ordering::SeqCst);
                Ok(json!({ "meeting_id": item.meeting_id, "filename": item.filename }))
            } else {
                unreachable!("must stop before next meeting after cancellation")
            }
        });
        assert_eq!(interrupted.status(), "interrupted");
        assert_eq!(interrupted.exported.len(), 1);
        assert!(interrupted.failed.is_empty());
        let not_started: Vec<&str> = interrupted
            .not_started
            .iter()
            .map(MeetingId::as_str)
            .collect();
        assert_eq!(not_started, ["m-0000a2", "m-0000a3"]);

        // An I/O error occurring on the same meeting as a stop signal MUST be
        // recorded under `failed` with its real error (never masked as `not_started`),
        // and remaining meetings stop as `not_started` (interrupted / exit 130).
        cancelled.store(false, Ordering::SeqCst);
        let io_plus_cancel =
            export_batch_each(&items, &cancelled, |item| match item.meeting_id.as_str() {
                "m-0000a1" => {
                    Ok(json!({ "meeting_id": item.meeting_id, "filename": item.filename }))
                }
                "m-0000a2" => {
                    cancelled.store(true, Ordering::SeqCst);
                    Err(Error::io(
                        "writing export",
                        std::io::Error::new(std::io::ErrorKind::StorageFull, "disk full"),
                    ))
                }
                _ => unreachable!("must stop before meeting 3 after stop flag"),
            });
        assert_eq!(io_plus_cancel.status(), "interrupted");
        assert!(io_plus_cancel.interrupted());
        assert_eq!(io_plus_cancel.exported.len(), 1);
        assert_eq!(io_plus_cancel.failed.len(), 1);
        assert_eq!(io_plus_cancel.failed[0]["meeting_id"], "m-0000a2");
        assert_eq!(io_plus_cancel.failed[0]["code"], "io");
        assert!(
            io_plus_cancel.failed[0]["message"]
                .as_str()
                .unwrap()
                .contains("disk full")
        );
        let remaining: Vec<&str> = io_plus_cancel
            .not_started
            .iter()
            .map(MeetingId::as_str)
            .collect();
        assert_eq!(remaining, ["m-0000a3"]);

        // Same I/O error + stop signal on the final meeting records the failure
        // with empty `not_started` (`partial`, exit 1 rather than 130).
        cancelled.store(false, Ordering::SeqCst);
        let last_two = &items[..2];
        let final_io_plus_cancel = export_batch_each(last_two, &cancelled, |item| {
            match item.meeting_id.as_str() {
                "m-0000a1" => {
                    Ok(json!({ "meeting_id": item.meeting_id, "filename": item.filename }))
                }
                _ => {
                    cancelled.store(true, Ordering::SeqCst);
                    Err(Error::io(
                        "syncing export folder",
                        std::io::Error::other("sync error"),
                    ))
                }
            }
        });
        assert_eq!(final_io_plus_cancel.status(), "partial");
        assert!(!final_io_plus_cancel.interrupted());
        assert_eq!(final_io_plus_cancel.exported.len(), 1);
        assert_eq!(final_io_plus_cancel.failed.len(), 1);
        assert_eq!(final_io_plus_cancel.failed[0]["meeting_id"], "m-0000a2");
        assert!(final_io_plus_cancel.not_started.is_empty());
    }

    #[cfg(debug_assertions)]
    #[test]
    fn batch_export_reuses_single_meeting_lookup_and_falls_back_on_moved_folder() {
        use broscribe_core::config::Config;
        use broscribe_core::library::{
            reset_read_counters, scan_meeting_folders_count, transcript_reads,
        };
        use broscribe_core::ops;
        use broscribe_core::schema::{Segment, Source, Word, now};
        use clap::Parser;

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let deps = crate::Deps::fake(root);
        let paths =
            broscribe_platform::paths::resolve_paths_from(deps.paths.as_ref(), |_| None).unwrap();
        Config::default().save(&paths.data_dir).unwrap();
        let lib = Library::open(&paths.default_library_dir).unwrap();

        let ids = [
            MeetingId::parse("m-0000b1").unwrap(),
            MeetingId::parse("m-0000b2").unwrap(),
            MeetingId::parse("m-0000b3").unwrap(),
        ];
        ops::with_index(&lib, |tx, index| {
            for id in &ids {
                let mut m = Meeting::new(id.clone(), Source::Import, now());
                m.title = Some(format!("Synthetic {id}"));
                m.segments.push(Segment {
                    id: 1,
                    track: "t0".into(),
                    speaker: None,
                    start: 0.0,
                    end: 1.5,
                    text: "Synthetic exported speech.".into(),
                    original_text: None,
                    words: vec![Word {
                        text: "Synthetic".into(),
                        start: 0.0,
                        end: 0.5,
                    }],
                    speech_overlap: Vec::new(),
                });
                tx.create_meeting_dir(&m)?;
                tx.save_meeting(&m)?;
                index.upsert_meeting(tx, &m)?;
            }
            Ok(())
        })
        .unwrap();

        let run_export = |dir: &Path, fmt: &str| {
            std::fs::create_dir_all(dir).unwrap();
            let cli = crate::cli::Cli::try_parse_from([
                "broscribe",
                "export",
                "--out-dir",
                dir.to_str().unwrap(),
                "--format",
                fmt,
            ])
            .unwrap();
            let crate::cli::Command::Export(args) = cli.command else {
                unreachable!()
            };
            let mut out = Vec::new();
            let mut err = Vec::new();
            Ctx::scoped(
                &deps,
                true,
                None,
                paths.clone(),
                None,
                &mut out,
                &mut err,
                |ctx| run(ctx, args),
            )
            .unwrap();
            serde_json::from_slice::<Value>(&out).unwrap()
        };

        // 1. Markdown batch export performs a single folder scan and skips word timestamps.
        let md_dir = root.join("export-md");
        reset_read_counters();
        let md_res = run_export(&md_dir, "md");
        assert_eq!(md_res["status"], "complete", "{md_res}");
        assert_eq!(md_res["exported"].as_array().unwrap().len(), 3, "{md_res}");
        assert_eq!(
            scan_meeting_folders_count(),
            1,
            "batch md export should scan library folders once, not once per meeting"
        );
        assert_eq!(
            transcript_reads().1,
            0,
            "md batch export should keep word-free loading"
        );

        // 2. SRT batch export also performs a single folder scan and keeps word timestamps.
        let srt_dir = root.join("export-srt");
        reset_read_counters();
        let srt_res = run_export(&srt_dir, "srt");
        assert_eq!(srt_res["status"], "complete", "{srt_res}");
        assert_eq!(
            srt_res["exported"].as_array().unwrap().len(),
            3,
            "{srt_res}"
        );
        assert_eq!(
            scan_meeting_folders_count(),
            1,
            "batch srt export should scan library folders once, not once per meeting"
        );
        assert_eq!(
            transcript_reads().1,
            3,
            "srt batch export should load word timestamps"
        );

        // 3. Moved folder after lookup creation falls back to per-ID resolution.
        let lookup = lib.meeting_lookup().unwrap();
        let moved_id = &ids[0];
        let old_dir = lib.meeting_dir(moved_id).unwrap();
        let new_dir = old_dir
            .parent()
            .unwrap()
            .join(format!("renamed-{}", moved_id.short_hex()));
        std::fs::rename(&old_dir, &new_dir).unwrap();
        let loaded =
            load_batch_meeting(&lib, Some(&lookup), moved_id, ExportFormat::Markdown).unwrap();
        assert_eq!(loaded.id, *moved_id);

        // 4. Corrupt meeting returns its real error immediately without extra fallback scan.
        let bad_id = &ids[1];
        let bad_dir = lib.meeting_dir(bad_id).unwrap();
        std::fs::write(
            bad_dir.join(broscribe_core::paths::MEETING_JSON),
            b"{corrupt-meeting",
        )
        .unwrap();
        reset_read_counters();
        let err =
            load_batch_meeting(&lib, Some(&lookup), bad_id, ExportFormat::Markdown).unwrap_err();
        assert_ne!(err.code(), "not_found");
        assert_eq!(scan_meeting_folders_count(), 0);
    }
}
