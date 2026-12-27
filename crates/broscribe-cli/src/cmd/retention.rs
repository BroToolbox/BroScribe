//! `retention apply [--meeting <ID>]… [--dry-run [--policy <VALUE>]]`,
//! `retention policy <VALUE> [--dry-run | --yes]`, `retention keep <meeting>`,
//! `retention delete-now <meeting> (--dry-run | --yes)` and
//! `retention explain [<meeting>…]` (design §7.2).
//!
//! Every command renders the one per-meeting plan
//! (`broscribe_pipeline::retention`, design.md "Deletion and cleanup
//! invariants"): `explain`, a dry run, the `delete-now` preview and the
//! deletion itself. A removal that is not proven is pending, never refused
//! case by case: it is listed (`pending`) with its items, their plain
//! reasons and the one instruction, and `cleanup retry` (Activity's Try
//! again) runs it again. A recording moved into the library is the user's
//! only copy: the plan says so and, on an interactive terminal, `--yes`
//! asks once more before deleting it.

use std::io::{IsTerminal, Write};
use std::path::PathBuf;

use broscribe_core::cleanup::{self, Doubt, PendingEntry};
use broscribe_core::config::{Config, Retention};
use broscribe_core::lifecycle;
use broscribe_core::publication::TranscriptRevision;
use broscribe_core::queue::JobId;
use broscribe_core::retention::{self as core_retention, KeepReason, PreviewFailure, Verdict};
use broscribe_core::schema::{self, Handling, ProcessingStatus, Recording, RecordingState};
use broscribe_core::{Error, Library, MeetingId, Result, ops};
use broscribe_pipeline::retention::{
    self, Explained, Locations, RecordingOutcome, RetentionOptions, RetentionReport,
    apply_reloading,
};
use serde::Serialize;
use serde_json::{Value, json};

use super::meeting_id;
use crate::cli::{Command, RetentionCmd};
use crate::{Ctx, to_value};

pub(super) fn apply(
    ctx: &mut Ctx<'_>,
    meetings: &[String],
    dry_run: bool,
    policy: Option<Retention>,
    expect_policy: Option<Retention>,
    expect_preview: Option<&str>,
) -> Result<()> {
    if policy.is_some() && !dry_run {
        return Err(Error::InvalidInput(format!(
            "--policy requires --dry-run; use `{} retention policy <value>` to save a policy",
            ctx.cli_hint(None)
        )));
    }
    if let Some(proposed) = policy {
        return preview(ctx, proposed);
    }
    let mut ids = meetings
        .iter()
        .map(|id| meeting_id(id))
        .collect::<Result<Vec<_>>>()?;
    ids.sort_unstable();
    ids.dedup();
    let config = ctx.config()?;
    let lib = ctx.library_existing(&config)?;
    // Each deletion decides under the lock with the policy configured then:
    // the user may switch it during a long pass.
    // Every meeting is decided on its own: one that cannot be is reported
    // beside the others' outcomes (`unverified`, and the command fails),
    // never in place of them (R19A-8).
    let opts = RetentionOptions {
        dry_run,
        meetings: (!ids.is_empty()).then_some(ids),
        cache_dir: Some(ctx.paths.cache_dir.clone()),
        journal_root: Some(lifecycle::journal_root(ctx.data_dir())),
        now: None,
        ..RetentionOptions::default()
    };
    let probe = ctx.deps.process.as_ref();
    let (applied_policy, report, preview_token) = if dry_run {
        let preview = retention::confirmation(&lib, &config, probe, &opts)?;
        (config.retention, preview.label, Some(preview.token))
    } else if let Some(expected) = expect_preview {
        let (policy, report) = retention::apply_confirmed(
            &lib,
            ctx.data_dir(),
            expect_policy,
            expected,
            probe,
            &opts,
        )?;
        (policy, report, None)
    } else {
        let report = match expect_policy {
            Some(expected) => broscribe_pipeline::retention::apply_expected(
                &lib,
                &config,
                ctx.data_dir(),
                expected,
                probe,
                &opts,
            )?,
            None => apply_reloading(&lib, &config, ctx.data_dir(), probe, &opts)?,
        };
        (config.retention, report, None)
    };
    emit_apply_report(ctx, report, applied_policy, dry_run, preview_token)
}

/// Retention bound to the transcript revisions committed by the desktop edit.
pub(super) fn apply_publications(ctx: &mut Ctx<'_>) -> Result<()> {
    let revisions: Vec<TranscriptRevision> = ctx.input_json("retention apply-publications")?;
    let config = ctx.config()?;
    let lib = ctx.library_existing(&config)?;
    let report = retention::apply_publications(
        &lib,
        ctx.data_dir(),
        ctx.deps.process.as_ref(),
        &revisions,
        &ctx.paths.cache_dir,
    )?;
    emit_apply_report(ctx, report, config.retention, false, None)
}

fn emit_apply_report(
    ctx: &mut Ctx<'_>,
    report: RetentionReport,
    applied_policy: Retention,
    dry_run: bool,
    preview_token: Option<String>,
) -> Result<()> {
    let recordings = report.recording_count(RecordingOutcome::Removed);
    let total_bytes: u64 = report.deleted.iter().map(|d| d.bytes).sum();
    let mut value = to_value(&report)?;
    value["policy"] = applied_policy.cli_value().into();
    value["recordings"] = recordings.into();
    value["recordings_left_in_place"] =
        report.recording_count(RecordingOutcome::LeftInPlace).into();
    value["bytes"] = total_bytes.into();
    if let Some(token) = preview_token {
        value["recording_files"] = report.recording_files.into();
        value["preview_confirmation"] = token.into();
    }
    ctx.emit(value, |out| {
        let verb = if dry_run { "Would delete" } else { "Deleted" };
        writeln!(
            out,
            "{verb} {recordings} recording(s) ({total_bytes} bytes) of {} meetings checked.",
            report.checked
        )?;
        for d in report
            .deleted
            .iter()
            .filter(|d| d.recording_outcome == RecordingOutcome::Removed)
        {
            writeln!(
                out,
                "  {} ({}, {} bytes)",
                d.meeting_id,
                to_value(&d.reason)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_owned))
                    .unwrap_or_default(),
                d.bytes
            )?;
        }
        write_recordings_left_in_place(out, &report, dry_run)?;
        for deletion in &report.deleted {
            if !deletion.left_in_place.is_empty() {
                writeln!(
                    out,
                    "Left in place for {}:\n{}",
                    deletion.meeting_id,
                    cleanup::LeftItem::details(&deletion.left_in_place)
                )?;
            }
        }
        if !report.left_in_place.is_empty() {
            writeln!(
                out,
                "Left in place during leftover cleanup:\n{}",
                cleanup::LeftItem::details(&report.left_in_place)
            )?;
        }
        if report.kept_for_live_jobs > 0 {
            writeln!(
                out,
                "{} due recording(s) kept while jobs work on them.",
                report.kept_for_live_jobs
            )?;
        }
        let files = report.leftovers_removed;
        if !dry_run && files > 0 {
            writeln!(out, "Removed {files} leftover recording file(s).")?;
        }
        if let Some(interruption) = &report.interruption {
            writeln!(
                out,
                "{}",
                interruption.reason.message(
                    interruption.changed_target.as_deref(),
                    interruption.untouched_targets.iter().map(String::as_str),
                )
            )?;
            if let Some(target) = &interruption.changed_target {
                writeln!(out, "  Changed: {target}")?;
            }
            for target in &interruption.untouched_targets {
                writeln!(out, "  Not processed: {target}")?;
            }
        }
        write_pending(out, &report.pending, dry_run)
    })
}

fn write_recordings_left_in_place(
    out: &mut dyn Write,
    report: &RetentionReport,
    dry_run: bool,
) -> std::io::Result<()> {
    let kept = report.recording_count(RecordingOutcome::LeftInPlace);
    if kept > 0 {
        let (state, words) = if dry_run {
            (
                "would be left in place",
                core_retention::RETAINED_RECORDING_PREVIEW,
            )
        } else {
            ("left in place", core_retention::RETAINED_RECORDING_SAVED)
        };
        writeln!(out, "{kept} recording(s) {state}.")?;
        for recording in report
            .deleted
            .iter()
            .filter(|d| d.recording_outcome == RecordingOutcome::LeftInPlace)
        {
            let title = recording
                .title
                .as_deref()
                .unwrap_or(recording.meeting_id.as_str());
            writeln!(out, "{title} — {words}")?;
        }
    }
    Ok(())
}

/// Each pending removal: what it is for, its reasons in plain words, every
/// item with its reason, and the one instruction.
fn write_pending(
    out: &mut dyn Write,
    pending: &[PendingEntry],
    dry_run: bool,
) -> std::io::Result<()> {
    for entry in pending {
        let name = entry.title.as_deref().unwrap_or("untitled");
        let state = if dry_run {
            "would be pending"
        } else {
            "pending"
        };
        writeln!(
            out,
            "{} ({name}) {state}: {}",
            entry.target,
            entry.summary()
        )?;
        for item in entry.recovery_items() {
            writeln!(out, "  {} — {}", item.path.display(), item.reason.words())?;
        }
        writeln!(out, "  {}", entry.current_advice())?;
    }
    Ok(())
}

/// `retention apply --dry-run --policy <VALUE>`: what `proposed` would delete
/// if it were saved now, as counts and bytes only (no titles, paths or meeting
/// IDs; SET-01). Changes no library file or setting and creates no queue
/// folder. A failure keeps the error's machine code with a path-free
/// [`PreviewFailure`] cause as its message.
fn preview(ctx: &mut Ctx<'_>, proposed: Retention) -> Result<()> {
    let config = ctx.config().map_err(|e| preview_error(&e, true))?;
    let preview = preview_report(ctx, config, proposed)?;
    let report = &preview.label;
    let mut value = preview_counts(report, proposed);
    // Settings reads these reason counts. Reserve titles and recovery
    // instructions for the named policy and removal views.
    value["pending"] = report
        .pending
        .iter()
        .map(|entry| json!({"summary": entry.summary()}))
        .collect::<Vec<_>>()
        .into();
    value["preview_confirmation"] = preview.token.into();
    ctx.emit(value, |out| {
        write_preview_counts(out, report, proposed)?;
        let kept = report.recording_count(RecordingOutcome::LeftInPlace);
        if kept > 0 {
            writeln!(out, "{kept} recording(s) would be left in place.")?;
        }
        if !report.pending.is_empty() {
            writeln!(
                out,
                "Would wait for attention: {} removal(s).",
                report.pending.len()
            )?;
        }
        Ok(())
    })
}

fn preview_report(
    ctx: &Ctx<'_>,
    mut config: Config,
    proposed: Retention,
) -> Result<broscribe_core::confirmation::Preview<RetentionReport>> {
    let lib = ctx
        .library_existing(&config)
        .map_err(|e| preview_error(&e, false))?;
    config.retention = proposed;
    retention::confirmation(
        &lib,
        &config,
        ctx.deps.process.as_ref(),
        &RetentionOptions {
            dry_run: true,
            meetings: None,
            cache_dir: Some(ctx.paths.cache_dir.clone()),
            journal_root: Some(lifecycle::journal_root(ctx.data_dir())),
            ..RetentionOptions::default()
        },
    )
    .map_err(|e| preview_error(&e, false))
}

fn preview_counts(report: &RetentionReport, proposed: Retention) -> Value {
    let recordings = report.recording_count(RecordingOutcome::Removed);
    let bytes: u64 = report.deleted.iter().map(|d| d.bytes).sum();
    json!({
        "dry_run": true,
        "policy": proposed.cli_value(),
        "checked": report.checked,
        "recordings": recordings,
        "recording_files": report.recording_files,
        "recordings_left_in_place": report.recording_count(RecordingOutcome::LeftInPlace),
        "recordings_already_absent": report.recording_count(RecordingOutcome::AlreadyAbsent),
        "bytes": bytes,
        "kept_for_live_jobs": report.kept_for_live_jobs,
        "kept_for_live_jobs_bytes": report.kept_for_live_jobs_bytes,
        "due_dates_updated": report.due_dates_updated,
        "leftovers_removed": report.leftovers_removed,
        "enrollment_files_removed": report.enrollment_files_removed,
        "unreadable": report.unreadable,
        "unreadable_people": report.unreadable_people,
        "unreadable_jobs": report.unreadable_jobs,
    })
}

pub(super) fn preview_value(report: &RetentionReport, proposed: Retention) -> Value {
    let mut value = preview_counts(report, proposed);
    value["pending"] = report
        .pending
        .iter()
        .map(|entry| {
            json!({
                "heading": entry.heading(),
                "title": entry.title,
                "summary": entry.summary(),
                "advice": entry.current_advice(),
            })
        })
        .collect::<Vec<_>>()
        .into();
    value
}

fn write_preview_counts(
    out: &mut dyn std::io::Write,
    report: &RetentionReport,
    proposed: Retention,
) -> std::io::Result<()> {
    let name = proposed.cli_value();
    let recordings = report.recording_count(RecordingOutcome::Removed);
    let bytes: u64 = report.deleted.iter().map(|d| d.bytes).sum();
    writeln!(
        out,
        "Would delete {recordings} recording(s) ({bytes} bytes) of {} meetings checked (policy: {name}).",
        report.checked
    )?;
    if report.recording_files > recordings {
        writeln!(
            out,
            "Would also remove {} related file(s).",
            report.recording_files - recordings
        )?;
    }
    if report.kept_for_live_jobs > 0 {
        writeln!(
            out,
            "Would delete {} more recording(s) ({} bytes) once the jobs working on them finish.",
            report.kept_for_live_jobs, report.kept_for_live_jobs_bytes
        )?;
    }
    if report.enrollment_files_removed > 0 {
        writeln!(
            out,
            "Would delete {} kept voice reading(s).",
            report.enrollment_files_removed
        )?;
    }
    if report.unreadable > 0 {
        writeln!(
            out,
            "{} meeting(s) couldn't be read, so this count is incomplete.",
            report.unreadable
        )?;
    }
    Ok(())
}

fn write_preview(
    out: &mut dyn std::io::Write,
    report: &RetentionReport,
    proposed: Retention,
) -> std::io::Result<()> {
    write_preview_counts(out, report, proposed)?;
    write_recordings_left_in_place(out, report, true)?;
    for entry in &report.pending {
        writeln!(
            out,
            "Would wait for attention: {} — {} {}",
            entry.title.as_deref().unwrap_or("Untitled"),
            entry.summary(),
            entry.current_advice()
        )?;
    }
    Ok(())
}

/// Whether `command` can check a proposed policy. Its errors before the
/// command runs name no paths.
pub(crate) fn is_policy_preview(command: &Command) -> bool {
    matches!(
        command,
        Command::Retention {
            action: RetentionCmd::Policy { .. }
                | RetentionCmd::Apply {
                    policy: Some(_),
                    ..
                }
        }
    )
}

/// A failure of a proposed-policy check met before the command ran
/// (resolving the data folder, taking its admission lock): its machine code
/// with a path-free cause. A maintenance refusal names no path and keeps its
/// own message.
pub(crate) fn preview_admission_error(error: Error) -> Error {
    match error.code() {
        broscribe_core::maintenance::ERROR_CODE | broscribe_core::maintenance::BUSY_CODE => error,
        code => Error::Service {
            code,
            message: PreviewFailure::from_data_folder_code(code)
                .text()
                .to_owned(),
        },
    }
}

/// `error` with its machine code and a path-free cause as its message.
/// `settings`: it came from reading `config.toml`.
fn preview_error(error: &Error, settings: bool) -> Error {
    Error::Service {
        code: error.code(),
        message: PreviewFailure::from_code(error.code(), settings)
            .text()
            .to_owned(),
    }
}

/// The saved policy affects the configured library and the agent's open
/// library. Both must be the library the command has checked.
fn check_policy_library(ctx: &Ctx<'_>, config: &Config) -> Result<()> {
    let open = std::path::absolute(ctx.library_path(config).0)?;
    let configured = std::path::absolute(
        config
            .library
            .as_deref()
            .unwrap_or(&ctx.paths.default_library_dir),
    )?;
    if !broscribe_platform::same_path(&open, &configured) {
        return Err(Error::Service {
            code: "retention_library_mismatch",
            message: "Settings name a different library. Run the command on the configured library before changing retention.".into(),
        });
    }
    if let Some(status) = super::daemon::optional_call(ctx.data_dir(), broscribe_ipc::Call::Status)?
    {
        let matches = status["library"].as_str().is_some_and(|library| {
            !library.contains(char::REPLACEMENT_CHARACTER)
                && std::path::Path::new(library).is_absolute()
                && broscribe_platform::same_path(std::path::Path::new(library), &open)
        });
        if !matches {
            return Err(Error::Service {
                code: "retention_agent_library_mismatch",
                message: "The recording agent's library does not match Settings. Start the agent on the configured library before changing retention.".into(),
            });
        }
    }
    Ok(())
}

/// Previews stricter policies and saves only against the settings checked.
pub(super) fn policy(
    ctx: &mut Ctx<'_>,
    retention: Retention,
    dry_run: bool,
    yes: bool,
) -> Result<()> {
    let baseline = ctx.config().map_err(|e| preview_error(&e, true))?;
    let stricter = retention.may_delete_more_than(baseline.retention);
    let preview = if stricter || dry_run {
        check_policy_library(ctx, &baseline)?;
        // A meeting or person that cannot be checked is listed pending by
        // name; it never stops the rule from being saved.
        let report = preview_report(ctx, baseline.clone(), retention)?.label;
        let confirmation_required = stricter && !yes;
        if dry_run || confirmation_required {
            let mut value = preview_value(&report, retention);
            value["changed"] = false.into();
            value["confirmation_required"] = confirmation_required.into();
            value["revision"] = baseline.revision().into();
            value["retention"] = to_value(&baseline.retention)?;
            return ctx.emit(value, |out| {
                write_preview(out, &report, retention)?;
                if confirmation_required && !dry_run {
                    writeln!(
                        out,
                        "Policy unchanged. Use --yes to save this stricter policy."
                    )?;
                }
                Ok(())
            });
        }
        check_policy_library(ctx, &baseline)?;
        Some(report)
    } else {
        None
    };
    let (config, changed) = Config::update(ctx.data_dir(), |config| {
        if config.retention != baseline.retention
            || (stricter && config.library != baseline.library)
        {
            return Err(Error::Service {
                code: "retention_settings_changed",
                message: "The retention policy or its library changed during this command. Review the policy and try again.".into(),
            });
        }
        let changed = config.retention != retention;
        config.retention = retention;
        Ok(changed)
    })?;
    let name = config.retention.cli_value();
    let mut value = json!({
        "policy": name,
        "retention": config.retention,
        "changed": changed,
        "revision": config.revision(),
    });
    if let Some(report) = &preview {
        value["preview"] = preview_value(report, retention);
    }
    ctx.emit(value, |out| {
        if let Some(report) = &preview {
            write_preview(out, report, retention)?;
        }
        let description = match config.retention {
            Retention::KeepForever => "forever".to_owned(),
            Retention::DeleteImmediately {
                wait_until_named: false,
            } => "delete once processed".to_owned(),
            Retention::DeleteImmediately {
                wait_until_named: true,
            } => "delete once processed and named".to_owned(),
            Retention::DeleteAfterDays { days: 1 } => "delete after 1 day".to_owned(),
            Retention::DeleteAfterDays { days } => format!("delete after {days} days"),
        };
        writeln!(out, "Retention policy: {name} ({description})")?;
        if config.retention != Retention::KeepForever {
            writeln!(out, "{}", broscribe_core::ledger::older::SCOPE_WORDS)?;
        }
        Ok(())
    })
}

/// `retention explain [<meeting>…]`: every meeting's (or these meetings')
/// verdict with its reasons, the shown speakers a `wait_until_named`
/// recording waits for and the queue jobs holding it. Reads only.
pub(super) fn explain(ctx: &mut Ctx<'_>, meetings: &[String]) -> Result<()> {
    let ids = meetings
        .iter()
        .map(|m| meeting_id(m))
        .collect::<Result<Vec<_>>>()?;
    let config = ctx.config()?;
    let lib = ctx.library_existing(&config)?;
    let journal_root = lifecycle::journal_root(ctx.data_dir());
    let report = retention::explain(
        &lib,
        &config,
        ctx.deps.process.as_ref(),
        (!ids.is_empty()).then_some(ids.as_slice()),
        None,
        Locations {
            cache_dir: Some(&ctx.paths.cache_dir),
            journal_root: Some(&journal_root),
        },
    )?;
    ctx.emit(to_value(&report)?, |out| {
        if report.meetings.is_empty() {
            writeln!(out, "No meetings.")?;
        }
        for m in &report.meetings {
            let status = match &m.verdict {
                Explained::Decided(status) => status,
                // The plan refuses: no verdict, the refusal's advice.
                Explained::CannotInspect(refused) => {
                    writeln!(
                        out,
                        "{}  needs attention: {}",
                        m.meeting_id, refused.message
                    )?;
                    continue;
                }
            };
            let mut line = format!("{}  {}", m.meeting_id, verdict_str(status.verdict));
            if let Some(due) = status.due_at {
                line.push_str(&format!("  due {}", due.to_rfc3339()));
            }
            if !status.blocking_speakers.is_empty() {
                let speakers: Vec<String> = status
                    .blocking_speakers
                    .iter()
                    .map(|s| match s.dismissed_at {
                        Some(at) => format!(
                            "{} (can't tell, settles {})",
                            s.speaker_id,
                            (at + core_retention::DISMISS_GRACE).to_rfc3339()
                        ),
                        None => format!("{} (unnamed)", s.speaker_id),
                    })
                    .collect();
                line.push_str(&format!("  waiting for: {}", speakers.join(", ")));
            }
            if !m.live_jobs.is_empty() {
                let jobs: Vec<&str> = m.live_jobs.iter().map(JobId::as_str).collect();
                line.push_str(&format!("  jobs: {}", jobs.join(", ")));
            }
            writeln!(out, "{line}")?;
        }
        if report.unreadable > 0 {
            writeln!(out, "{} meeting(s) could not be read.", report.unreadable)?;
        }
        if report.unreadable_jobs > 0 {
            writeln!(
                out,
                "{} queue record(s) could not be read (they hold nothing back).",
                report.unreadable_jobs
            )?;
        }
        Ok(())
    })
}

/// `keep 2026-…`/`delete 2026-…`: the verdict as one phrase.
fn verdict_str(v: Verdict) -> String {
    let reason = |value: Result<Value>| {
        value
            .ok()
            .and_then(|v| v["reason"].as_str().map(str::to_owned))
            .unwrap_or_default()
    };
    match v {
        Verdict::Delete(_) => format!("due ({})", reason(to_value(&v))),
        Verdict::Keep(_) => format!("kept ({})", reason(to_value(&v))),
    }
}

/// `retention keep|stop-keeping <meeting>`: set the exception or return to
/// the library policy. Clearing the exception leaves deletion to the next
/// regular retention pass.
pub(super) fn set_keep(ctx: &mut Ctx<'_>, meeting: &str, keep: bool) -> Result<()> {
    let config = ctx.config()?;
    let lib = ctx.library_existing(&config)?;
    let id = meeting_id(meeting)?;
    let edit = ops::set_recording_keep(&lib, ctx.data_dir(), &id, keep, None)?;
    let value = json!({
        "meeting_id": id,
        "retention_override": edit.recording.retention_override,
        "recording_state": edit.recording.state,
        "due_dates_updated": usize::from(edit.due_date_changed),
    });
    ctx.emit(value, |out| {
        let result = if keep {
            "The recording is kept whatever the retention policy."
        } else {
            "The library retention policy applies again."
        };
        writeln!(out, "{id}: {result}")
    })
}

/// What `retention delete-now` would do now (the `--dry-run` output).
#[derive(Serialize)]
struct DeleteNowPlan {
    meeting_id: MeetingId,
    #[serde(skip_serializing_if = "Option::is_none")]
    meeting_title: Option<String>,
    meeting_started_at: chrono::DateTime<chrono::FixedOffset>,
    dry_run: bool,
    /// The verdict with the delete-now override applied, and its reasons,
    /// from the plan the deletion carries out; `cannot_inspect` with the
    /// pending reasons and the one instruction when its removal would be
    /// pending.
    #[serde(flatten)]
    status: Explained,
    /// The recording's recorded size.
    bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    delete_blocked: Option<&'static str>,
    /// Opaque identity checked under the library write lock by clients with a preview.
    recording_fence: String,
    #[serde(skip)]
    consent: RecordingConsent,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    left_in_place: Vec<cleanup::LeftItem>,
    #[serde(skip_serializing_if = "Option::is_none")]
    recording_outcome: Option<RecordingOutcome>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    audio_stays: bool,
    legacy_recording_kept: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    items_to_remove: Option<usize>,
    #[serde(skip)]
    paths_to_remove: Vec<PathBuf>,
    /// The recording was moved into the library on import: deleting it
    /// deletes the user's only copy.
    moved_original: bool,
    /// Queue jobs working on the meeting.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    live_jobs: Vec<JobId>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    transcription_failed: bool,
}

struct RecordingConsent {
    library: String,
    effect: &'static str,
    recording: String,
    request: String,
    removal: Option<String>,
}

impl RecordingConsent {
    fn token(&self) -> String {
        let Self {
            library,
            effect,
            recording,
            request,
            removal,
        } = self;
        match removal {
            Some(digest) => format!("{library}:{effect}:{recording}:{request}:{digest}"),
            None => format!("{library}:{effect}:{recording}:{request}"),
        }
    }
}

fn plan_delete_now(
    ctx: &Ctx<'_>,
    lib: &Library,
    config: &Config,
    id: &MeetingId,
) -> Result<DeleteNowPlan> {
    let m = lib.load_meeting(id)?;
    let Some(rec) = m.recording.as_ref() else {
        return Err(Error::NotFound(format!("{id} has no recording")));
    };
    let meeting_title = m.title.clone();
    let meeting_started_at = m.started_at;
    let recording = recording_fence(id, rec)?;
    let request = recording_request_fence(lib, id)?;
    let moved_original = rec.handling == Handling::Move && rec.state == RecordingState::Available;
    let bytes = rec.bytes;
    let failed = m.processing.status == ProcessingStatus::Failed;
    // The plan the deletion itself carries out, with the override applied.
    let journal_root = lifecycle::journal_root(ctx.data_dir());
    let (planned, removal) = retention::explain_delete_now(
        lib,
        config,
        ctx.deps.process.as_ref(),
        m,
        Locations {
            cache_dir: Some(&ctx.paths.cache_dir),
            journal_root: Some(&journal_root),
        },
    )?;
    let transcription_failed = failed && planned.live_jobs.is_empty();
    let effect = match &planned.verdict {
        Explained::Decided(status) => match status.verdict {
            Verdict::Delete(_) => "delete",
            Verdict::Keep(KeepReason::LiveJobs) => "wait_for_jobs",
            Verdict::Keep(KeepReason::NotProcessed) if transcription_failed => {
                "wait_for_transcription_retry"
            }
            Verdict::Keep(KeepReason::NotProcessed) => "wait_for_transcription",
            Verdict::Keep(_) => "keep",
        },
        Explained::CannotInspect(_) => "blocked",
    };
    let recording_outcome = removal.as_ref().map(|plan| plan.recording_outcome);
    let audio_stays = removal.as_ref().is_some_and(|plan| plan.audio_stays);
    let held_refusal = match &planned.verdict {
        Explained::CannotInspect(refusal) => refusal.pending.held_refusal(),
        Explained::Decided(_) => None,
    };
    let delete_blocked = match effect {
        "wait_for_transcription_retry" => Some(
            "Transcription failed for this recording, so it can’t be deleted now. Retry transcription, then delete it after it finishes.",
        ),
        "wait_for_jobs" | "wait_for_transcription" if !planned.live_jobs.is_empty() => {
            Some("BroScribe is still using this recording. Delete it after the job finishes.")
        }
        "wait_for_transcription" => Some(
            "This recording hasn’t been transcribed yet. Delete it after transcription finishes.",
        ),
        "blocked" => held_refusal,
        _ => None,
    };
    let consent = RecordingConsent {
        library: super::library_fingerprint(lib.root()),
        effect,
        recording,
        request,
        removal: removal
            .as_ref()
            .filter(|_| effect == "delete")
            .map(|plan| plan.digest.clone()),
    };
    let items_to_remove = removal.as_ref().map(|plan| plan.paths_to_remove.len());
    let (paths_to_remove, left_in_place, legacy_recording_kept) =
        removal.map_or_else(Default::default, |plan| {
            (
                plan.paths_to_remove,
                plan.left_in_place,
                plan.legacy_recording_kept,
            )
        });
    Ok(DeleteNowPlan {
        meeting_id: planned.meeting_id,
        meeting_title,
        meeting_started_at,
        dry_run: true,
        status: planned.verdict,
        bytes,
        delete_blocked,
        recording_fence: consent.token(),
        consent,
        items_to_remove,
        left_in_place,
        paths_to_remove,
        recording_outcome,
        audio_stays,
        legacy_recording_kept,
        moved_original: moved_original
            && !audio_stays
            && recording_outcome != Some(RecordingOutcome::AlreadyAbsent),
        transcription_failed,
        live_jobs: planned.live_jobs,
    })
}

impl DeleteNowPlan {
    /// The decided verdict; `None` when the removal would be pending.
    fn verdict(&self) -> Option<Verdict> {
        match &self.status {
            Explained::Decided(status) => Some(status.verdict),
            Explained::CannotInspect(_) => None,
        }
    }

    fn can_confirm(&self) -> bool {
        self.delete_blocked.is_none() && matches!(self.verdict(), Some(Verdict::Delete(_)))
    }

    fn unavailable_reply(&self) -> Option<(&'static str, &'static str)> {
        match self.verdict() {
            Some(Verdict::Keep(KeepReason::NotAvailable)) => {
                Some(("gone", "Already gone from the library."))
            }
            Some(Verdict::Keep(KeepReason::Reference)) => {
                Some(("kept", "Referenced recording kept."))
            }
            _ => None,
        }
    }
}

/// Record a blocked preview without replacing an admitted deletion. Keep a
/// confirmable preview so retention skips it while the confirmation is open.
fn recording_preview(
    ctx: &Ctx<'_>,
    lib: &Library,
    config: &Config,
    id: &MeetingId,
    check: impl FnOnce() -> Result<()>,
) -> Result<DeleteNowPlan> {
    lib.write_checked(check, |tx| {
        cleanup::fenced(lib.root(), || {
            let mut plan = plan_delete_now(ctx, lib, config, id)?;
            if plan.delete_blocked.is_none()
                && let Explained::CannotInspect(refusal) = &mut plan.status
            {
                let existing = cleanup::pending_entry(lib.root(), &refusal.pending.target)?;
                if !existing.is_some_and(|entry| {
                    entry.delete_now
                        || !entry.untouched
                        || entry.items.iter().any(|item| {
                            matches!(
                                item.reason,
                                Doubt::NotRemoved | Doubt::NotUpdated | Doubt::Waiting
                            )
                        })
                }) {
                    refusal.pending.preview_only = true;
                    refusal.pending = cleanup::put_pending(tx, &refusal.pending)?;
                }
            } else if plan.delete_blocked.is_none()
                && let Some(mut entry) =
                    cleanup::pending_entry(lib.root(), &cleanup::Target::Recording(id.clone()))?
                && entry.preview_only
                && entry.untouched
                && entry.check_profile(lib).is_ok()
            {
                if plan.can_confirm() {
                    entry.items.clear();
                    entry.advice = "Choose Try again to review and confirm the deletion.".into();
                    let ready = cleanup::put_pending(tx, &entry)?;
                    plan.consent.request = ready.retry_token();
                    plan.recording_fence = plan.consent.token();
                } else if plan.unavailable_reply().is_some() {
                    cleanup::dismiss(tx, &entry)?;
                }
            }
            Ok(plan)
        })
    })
}

pub(super) fn retry_recording_preview(
    ctx: &mut Ctx<'_>,
    lib: &Library,
    config: &Config,
    id: &MeetingId,
    check: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let plan = recording_preview(ctx, lib, config, id, check)?;
    let mut value = json!({ "target": cleanup::Target::Recording(id.clone()).key() });
    match &plan.status {
        _ if plan.can_confirm() || plan.delete_blocked.is_some() => {
            value["state"] = "confirm_recording".into();
            value["recording_preview"] = to_value(&plan)?;
            let cli = ctx.cli_hint(Some(config));
            ctx.emit(value, |out| {
                if let Some(words) = plan.delete_blocked {
                    return writeln!(out, "{words}");
                }
                writeln!(out, "Confirmation needed. Run {cli} retention delete-now {id} --dry-run and follow the confirmation instructions.")
            })
        }
        Explained::CannotInspect(refusal) => {
            value["state"] = "pending".into();
            value["pending"] = to_value(&refusal.pending)?;
            ctx.emit(value, |out| writeln!(out, "{}", refusal.pending.message()))
        }
        Explained::Decided(_) => {
            let (state, words) = plan.unavailable_reply().ok_or_else(|| {
                Error::InvalidInput(format!("The recording of {id} can't be deleted."))
            })?;
            value["state"] = state.into();
            ctx.emit(value, |out| writeln!(out, "{words}"))
        }
    }
}

/// `retention delete-now <meeting> --dry-run | --yes`: the plan, or the
/// deletion. The override is saved first; then the recording's removal
/// runs: `deleted` only when everything is gone, else `pending` with what
/// is left and the one instruction (Try again runs it again).
pub(super) fn delete_now(
    ctx: &mut Ctx<'_>,
    meeting: &str,
    dry_run: bool,
    record_refusal: bool,
    expected_recording: Option<&str>,
) -> Result<()> {
    let config = ctx.config()?;
    let lib = ctx.library_existing(&config)?;
    let id = meeting_id(meeting)?;
    let plan = if record_refusal {
        recording_preview(ctx, &lib, &config, &id, || Ok(()))?
    } else {
        plan_delete_now(ctx, &lib, &config, &id)?
    };
    if dry_run {
        return emit_plan(ctx, &config, &lib, &plan, false);
    }
    if let Some(words) = plan.delete_blocked {
        return Err(Error::InvalidInput(words.into()));
    }
    if let Err(error) = check_recording_fence(expected_recording, &plan.recording_fence) {
        if error.code() == broscribe_core::confirmation::CHANGED_CODE {
            return emit_plan(ctx, &config, &lib, &plan, true);
        }
        return Err(error);
    }
    let verdict = plan.verdict();
    match verdict {
        Some(Verdict::Keep(KeepReason::Reference)) => {
            return Err(Error::InvalidInput(format!(
                "the recording of {id} is a referenced original outside the library; \
                 BroScribe never deletes it"
            )));
        }
        Some(Verdict::Keep(KeepReason::NotAvailable)) => {
            return ctx.emit(
                json!({
                    "meeting_id": id,
                    "deleted": false,
                    "recording_state": recording_state(&lib, &id),
                }),
                |out| writeln!(out, "{id}: the recording is already deleted or missing."),
            );
        }
        _ => {}
    }
    if plan.moved_original {
        let warning = format!(
            "The recording of {id} was moved into the library: it is your only copy of that file."
        );
        if !ctx.json && std::io::stdin().is_terminal() {
            if !super::confirm_on_terminal(ctx, &format!("{warning}\nDelete it? [y/N]"))? {
                return Err(Error::InvalidInput("nothing was deleted".into()));
            }
        } else {
            ctx.note(format!("warning: {warning}"));
        }
    }
    let journal_root = lifecycle::journal_root(ctx.data_dir());
    let report = lib.write(|tx| {
        cleanup::fenced(lib.root(), || {
            let current = plan_delete_now(ctx, tx.library(), &config, &id)?;
            if let Some(words) = current.delete_blocked {
                return Err(Error::InvalidInput(words.into()));
            }
            check_recording_fence(Some(&plan.recording_fence), &current.recording_fence)?;
            let report = retention::apply_locked(
                tx,
                &config,
                ctx.data_dir(),
                ctx.deps.process.as_ref(),
                &RetentionOptions {
                    dry_run: false,
                    delete_now: true,
                    expected_removal: plan.consent.removal.clone(),
                    meetings: Some(vec![id.clone()]),
                    cache_dir: Some(ctx.paths.cache_dir.clone()),
                    journal_root: Some(journal_root),
                    ..RetentionOptions::default()
                },
            )?;
            let meeting = lib.load_meeting_without_segments(&id).ok();
            let recording_present = report.interruption.is_some()
                && meeting
                    .as_ref()
                    .is_some_and(|meeting| broscribe_core::ops::recording_available(&lib, meeting));
            Ok((report, meeting.and_then(|m| m.recording), recording_present))
        })
    });
    let (report, recording, recording_present) = match report {
        Err(error) if error.code() == broscribe_core::confirmation::CHANGED_CODE => {
            return emit_plan(
                ctx,
                &config,
                &lib,
                &plan_delete_now(ctx, &lib, &config, &id)?,
                true,
            );
        }
        other => other?,
    };
    let deletion = report.deleted.iter().find(|d| d.meeting_id == id);
    let state = recording.as_ref().map(|recording| recording.state);
    let deleted = deletion.is_some() && state == Some(RecordingState::Deleted);
    let kept_for_live_jobs = report.kept_for_live_jobs;
    let pending = report
        .pending
        .iter()
        .find(|e| e.target.meeting() == Some(&id));
    let legacy_primary = plan.legacy_recording_kept.as_ref().filter(|path| {
        deletion.is_some_and(|result| {
            result.left_in_place.iter().any(|item| {
                item.path.as_path() == path.as_path() && item.reason == cleanup::Left::LegacyAudio
            })
        })
    });
    let mut value = json!({
        "meeting_id": id,
        "retention_override": recording.and_then(|recording| recording.retention_override),
        "deleted": deleted,
        "recording_state": state,
        "legacy_recording_kept": legacy_primary,
        "kept_for_live_jobs": kept_for_live_jobs,
        "moved_original": plan.moved_original,
    });
    if let Some(deletion) = deletion {
        super::lifecycle::add_left_in_place(&mut value, &deletion.left_in_place)?;
    } else if !report.left_in_place.is_empty() {
        super::lifecycle::add_left_in_place(&mut value, &report.left_in_place)?;
    }
    if let Some(entry) = &pending {
        value["pending"] = to_value(entry)?;
        value["pending_summary"] = entry.summary().into();
        if let Some(wait) = entry.wait_message() {
            value["waiting"] = wait.into();
        }
        // The pass is scoped to this meeting. On a pending commit this count
        // is the number of files it removed before stopping.
        value["files_removed"] = report.leftovers_removed.into();
    }
    if let Some(stop) = &report.interruption {
        value["interruption"] = to_value(stop)?;
        value["recording_present"] = recording_present.into();
    }
    let left = value["left_in_place_details"].as_str().map(str::to_owned);
    ctx.emit(value, |out| {
        if let Some(details) = &left {
            writeln!(out, "Left in place:\n{details}")?;
        }
        if let Some(stop) = &report.interruption {
            writeln!(
                out,
                "{}",
                stop.reason.message(
                    stop.changed_target.as_deref(),
                    stop.untouched_targets.iter().map(String::as_str),
                )
            )?;
        }
        if deleted {
            writeln!(out, "Deleted the recording of {id}; the transcript stays.")?;
            if plan.moved_original {
                writeln!(
                    out,
                    "It was the only copy of the file moved into the library."
                )?;
            }
            return Ok(());
        }
        if let Some(entry) = &pending {
            writeln!(
                out,
                "{id}: the recording's deletion is pending: {}",
                entry.summary()
            )?;
            return write_pending(out, std::slice::from_ref(entry), false);
        }
        if let Some(deletion) = deletion
            && deletion.recording_outcome == RecordingOutcome::LeftInPlace
        {
            if legacy_primary.is_some() {
                return writeln!(out, "{}", cleanup::LEGACY_AUDIO_LEFT_MESSAGE);
            }
            return writeln!(out, "{}", core_retention::RETAINED_RECORDING_SAVED);
        }
        if recording_present {
            writeln!(out, "{id}: the recording is still present.")
        } else if report.interruption.is_some() {
            Ok(())
        } else {
            writeln!(out, "{id}: the recording was kept.")
        }
    })
}

fn emit_plan(
    ctx: &mut Ctx<'_>,
    config: &Config,
    lib: &Library,
    plan: &DeleteNowPlan,
    changed: bool,
) -> Result<()> {
    let mut value = to_value(plan)?;
    if changed {
        value["preview_changed"] = true.into();
    }
    let cli = ctx.cli_hint(Some(config));
    let library_fp = super::library_fingerprint(lib.root());
    ctx.emit(value, |out| {
        let id = &plan.meeting_id;
        if changed {
            writeln!(
                out,
                "The deletion plan changed. Review it before confirming again."
            )?;
        }
        if let Some(words) = plan.delete_blocked {
            return writeln!(out, "{words}\nNothing has been deleted yet.");
        }
        let Some(verdict) = plan.verdict() else {
            if let Explained::CannotInspect(pending) = &plan.status {
                writeln!(
                    out,
                    "The recording of {id} would wait for attention: {}",
                    pending.message
                )?;
                write_pending(out, std::slice::from_ref(&pending.pending), true)?;
            }
            return writeln!(out, "Nothing has been deleted yet.");
        };
        match verdict {
            Verdict::Delete(_) => {
                writeln!(out, "What goes:")?;
                if plan.paths_to_remove.is_empty() {
                    writeln!(out, "  No files or folders will be removed.")?;
                }
                for path in &plan.paths_to_remove {
                    writeln!(out, "  {}", path.display())?;
                }
                if plan.audio_stays {
                    if plan.legacy_recording_kept.is_some() {
                        writeln!(out, "  {}", cleanup::LEGACY_AUDIO_LEFT_MESSAGE)?;
                    } else {
                        writeln!(out, "What changes:")?;
                        writeln!(out, "  {}", core_retention::RETAINED_RECORDING_PREVIEW)?;
                    }
                }
                writeln!(out, "What stays:")?;
                writeln!(
                    out,
                    "  The transcript, speakers, and any AI results will stay."
                )?;
                for item in &plan.left_in_place {
                    writeln!(out, "  {} — {}", item.path.display(), item.reason.words())?;
                }
            }
            Verdict::Keep(KeepReason::Reference) => writeln!(
                out,
                "The recording of {id} is a referenced original outside the library: it is \
                 never deleted."
            )?,
            Verdict::Keep(KeepReason::Legacy) => writeln!(
                out,
                "{}",
                broscribe_core::cleanup::LEGACY_AUDIO_LEFT_MESSAGE
            )?,
            Verdict::Keep(KeepReason::NotAvailable) => {
                writeln!(out, "The recording of {id} is already deleted or missing.")?
            }
            Verdict::Keep(_) => writeln!(out, "{id}: {}", verdict_str(verdict))?,
        }
        if !matches!(verdict, Verdict::Delete(_)) && !plan.left_in_place.is_empty() {
            writeln!(
                out,
                "Left in place:\n{}",
                cleanup::LeftItem::details(&plan.left_in_place)
            )?;
        }
        if plan.moved_original {
            writeln!(
                out,
                "Warning: this recording was moved into the library; it is your only copy."
            )?;
        }
        writeln!(out, "Nothing has been deleted yet.")?;
        if plan.can_confirm() {
            let confirm = super::format_bound_removal_command(
                &cli,
                &library_fp,
                &[
                    "retention",
                    "delete-now",
                    id.as_str(),
                    "--yes",
                    "--expected-recording",
                    &plan.recording_fence,
                ],
            );
            writeln!(out, "Run this command to confirm the preview.\n  {confirm}")?;
        }
        Ok(())
    })
}

fn recording_fence(id: &MeetingId, recording: &Recording) -> Result<String> {
    let data = serde_json::to_vec(&(
        id,
        recording.state,
        recording.handling,
        &recording.path,
        &recording.sha256,
        recording.bytes,
        &recording.sources,
        recording.retention_override,
    ))
    .map_err(|_| Error::InvalidInput("couldn't identify the recording".into()))?;
    Ok(schema::sha256_hex(&data))
}

fn check_recording_fence(expected: Option<&str>, current: &str) -> Result<()> {
    if let Some(expected) = expected.filter(|expected| *expected != current) {
        let Some(((expected_library, expected), (current_library, current))) =
            expected.split_once(':').zip(current.split_once(':'))
        else {
            return Err(recording_confirmation_changed());
        };
        if expected_library != current_library {
            return Err(Error::InvalidInput(
                "This confirmation is for a different library or an older preview. Nothing was deleted. Open a new preview and try again.".into(),
            ));
        }
        if expected.starts_with("delete:")
            && current.starts_with("delete:")
            && expected.rsplit_once(':').map(|(prefix, _)| prefix)
                == current.rsplit_once(':').map(|(prefix, _)| prefix)
        {
            return Err(broscribe_core::confirmation::changed());
        }
        return Err(recording_confirmation_changed());
    }
    Ok(())
}

fn recording_confirmation_changed() -> Error {
    Error::InvalidInput(
        "The recording, its removal request, or the deletion plan changed after the preview. The request may have been dismissed. Nothing was deleted. Open a new preview and try again.".into(),
    )
}

fn recording_request_fence(lib: &Library, id: &MeetingId) -> Result<String> {
    Ok(
        cleanup::pending_entry(lib.root(), &cleanup::Target::Recording(id.clone()))?
            .map_or_else(String::new, |entry| entry.retry_token()),
    )
}

/// The recording's state as saved now; `null` when unreadable.
fn recording_state(lib: &Library, id: &MeetingId) -> Value {
    lib.load_meeting(id)
        .ok()
        .and_then(|m| m.recording)
        .and_then(|r| to_value(&r.state).ok())
        .unwrap_or(Value::Null)
}

/// Public CLI runs against an isolated synthetic data folder and library;
/// [`tests::run`] is shared with the other command modules' tests.
#[cfg(test)]
pub(super) mod tests {
    use std::ffi::OsString;
    use std::path::{Path, PathBuf};

    use broscribe_core::schema::{Meeting, ProcessingStatus, Recording, Source};
    use broscribe_platform::fakes::FakeProcessProbe;

    use super::*;
    use crate::Deps;

    /// The source check of `broscribe_core::cleanup` on `retention
    /// delete-now`'s admission: whose a job is and whether its folder keeps
    /// an only copy are asked of the cleanup rules, never decided here.
    #[test]
    fn delete_now_admission_asks_only_through_the_cleanup_rules() {
        let found = broscribe_core::cleanup::unchecked_inspections(
            "cmd/retention.rs",
            include_str!("retention.rs"),
            &["fn plan_delete_now("],
        );
        assert!(found.is_empty(), "{found:#?}");
    }

    fn deps(root: &Path) -> Deps {
        Deps {
            process: Box::new(FakeProcessProbe::new(1)),
            ..Deps::fake(root)
        }
    }

    /// `broscribe --json --library <root>/library <args>`: the exit code
    /// and the JSON written (the result, or the error envelope).
    pub(in crate::cmd) fn run(root: &Path, args: &[&str]) -> (i32, Value) {
        let mut argv: Vec<OsString> = vec!["broscribe".into(), "--json".into(), "--library".into()];
        argv.push(root.join("library").into());
        argv.extend(args.iter().map(OsString::from));
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = crate::run_isolated(argv, &deps(root), &mut out, &mut err);
        let value = serde_json::from_slice(&out)
            .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out)));
        (code, value)
    }

    /// `broscribe --library <root>/library <args>` in human mode: exit code,
    /// stdout and stderr as UTF-8 strings.
    fn run_text(root: &Path, args: &[&str]) -> (i32, String, String) {
        let mut argv: Vec<OsString> = vec!["broscribe".into(), "--library".into()];
        argv.push(root.join("library").into());
        argv.extend(args.iter().map(OsString::from));
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = crate::run_isolated(argv, &deps(root), &mut out, &mut err);
        (
            code,
            String::from_utf8_lossy(&out).into_owned(),
            String::from_utf8_lossy(&err).into_owned(),
        )
    }

    /// A synthetic meeting whose recording file exists in its folder
    /// (`Reference`: an absolute path outside the library).
    fn meeting(root: &Path, handling: Handling, status: ProcessingStatus) -> (MeetingId, PathBuf) {
        meeting_named(root, handling, status, None, None)
    }

    fn meeting_named(
        root: &Path,
        handling: Handling,
        status: ProcessingStatus,
        title: Option<&str>,
        started_at: Option<chrono::DateTime<chrono::FixedOffset>>,
    ) -> (MeetingId, PathBuf) {
        let lib = Library::open(root.join("library")).unwrap();
        let mut m = Meeting::new(
            lib.new_meeting_id().unwrap(),
            Source::Import,
            started_at.unwrap_or_else(schema::now),
        );
        m.processing.status = status;
        if let Some(title) = title {
            m.title = Some(title.to_owned());
        }
        let path = if handling == Handling::Reference {
            root.join("original.m4a")
        } else {
            PathBuf::from("audio.m4a")
        };
        m.recording = Some(Recording {
            state: RecordingState::Available,
            handling,
            path: path.clone(),
            original_path: None,
            sha256: schema::sha256_hex(b"synthetic"),
            source_sha256: None,
            sources: Vec::new(),
            bytes: 9,
            retention_override: None,
            delete_after: None,
        });
        lib.write(|tx| {
            tx.create_meeting_dir(&m)?;
            tx.save_meeting(&m)
        })
        .unwrap();
        let file = lib.meeting_dir(&m.id).unwrap().join(&path);
        std::fs::write(&file, b"synthetic").unwrap();
        if handling != Handling::Reference {
            // As the import that places it lists it.
            broscribe_core::ledger::Store::library(lib.root())
                .record(
                    &broscribe_core::ledger::Owner::Meeting(m.id.clone()),
                    &file,
                    broscribe_core::ledger::Kind::Recording,
                )
                .unwrap();
        }
        (m.id, file)
    }

    fn saved(root: &Path, id: &MeetingId) -> Recording {
        Library::open_existing(root.join("library"))
            .unwrap()
            .load_meeting(id)
            .unwrap()
            .recording
            .unwrap()
    }

    fn mark_older(lib: &Library, id: &MeetingId) {
        use broscribe_core::ledger::{Owner, Store};
        let store = Store::library(lib.root());
        let mut ledger = store.read(&Owner::Meeting(id.clone())).unwrap().unwrap();
        ledger
            .entries
            .iter_mut()
            .for_each(|entry| entry.legacy = Some(true));
        store.write(&ledger).unwrap();
    }

    #[test]
    fn r62_no_retention_older_subcommand_and_retention_never_removes_legacy_recording() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let (id, audio) = meeting(root, Handling::Copy, ProcessingStatus::Done);
        let lib = Library::open_existing(root.join("library")).unwrap();
        mark_older(&lib, &id);

        assert_eq!(
            run(root, &["retention", "policy", "processed", "--yes"]).0,
            0
        );
        // `broscribe retention older` no longer exists.
        for args in [
            &["retention", "older"][..],
            &["retention", "older", "--review"][..],
            &["retention", "older", "--apply", "--token", "synthetic"][..],
            &["retention", "older", "--not-now"][..],
        ] {
            assert_ne!(run(root, args).0, 0, "expected failure for {args:?}");
        }

        // Normal retention and delete-now never remove pre-upgrade legacy audio.
        let (code, applied) = run(root, &["retention", "apply"]);
        assert_eq!(code, 0, "{applied}");
        assert_eq!(applied["recordings"], 0, "{applied}");
        assert!(audio.is_file(), "retention must never delete legacy audio");

        let (code, deleted_now) = run(root, &["retention", "delete-now", id.as_str(), "--yes"]);
        assert_eq!(code, 0, "{deleted_now}");
        assert!(audio.is_file(), "delete-now must never delete legacy audio");
    }

    #[test]
    fn r62_older_recordings_notice_cli_lifecycle() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let (id, audio) = meeting(root, Handling::Copy, ProcessingStatus::Done);
        let lib = Library::open_existing(root.join("library")).unwrap();
        let notice_row = || {
            run(root, &["activity"]).1["items"]
                .as_array()
                .unwrap()
                .iter()
                .find(|item| item["id"] == "storage-older-recordings")
                .cloned()
        };

        // Never shown under Keep forever or when no older recordings exist.
        assert!(notice_row().is_none());
        assert_eq!(
            run(root, &["retention", "policy", "processed", "--yes"]).0,
            0
        );
        assert!(notice_row().is_none());

        mark_older(&lib, &id);
        let row = notice_row().expect("notice published when rule set and older recordings exist");
        assert_eq!(row["label"], "Older recordings");
        assert_eq!(
            row["progress"]["words"],
            "Your Storage rule applies to recordings made after you updated BroScribe. 1 older recording stays on your disk; delete it yourself if you no longer need it."
        );
        assert_eq!(row["actions"].as_array().unwrap().len(), 1);
        assert_eq!(row["actions"][0]["verb"], "cancel");
        assert_eq!(
            row["actions"][0]["command"],
            json!(["cleanup", "dismiss", "storage-older-recordings"])
        );

        // Hidden while Keep forever is active.
        assert_eq!(run(root, &["retention", "policy", "keep", "--yes"]).0, 0);
        assert!(notice_row().is_none());

        // Visible again when a deletion rule is active until dismissed.
        assert_eq!(
            run(root, &["retention", "policy", "processed", "--yes"]).0,
            0
        );
        assert!(notice_row().is_some());

        // Dismiss forever via CLI cleanup dismiss.
        let (code, dismissed) = run(root, &["cleanup", "dismiss", "storage-older-recordings"]);
        assert_eq!(code, 0, "{dismissed}");
        assert_eq!(dismissed["state"], "dismissed");
        assert!(notice_row().is_none());
        assert!(audio.is_file());

        // Stays dismissed forever across policy changes.
        assert_eq!(run(root, &["retention", "policy", "days:7", "--yes"]).0, 0);
        assert!(notice_row().is_none());

        // Only the profile-data-dir flag exists (nothing stored in the library root).
        let activity_dir = root.join("data").join("activity");
        assert!(
            std::fs::read_dir(&activity_dir)
                .unwrap()
                .filter_map(|e| e.ok())
                .any(|e| {
                    e.file_name()
                        .to_string_lossy()
                        .starts_with("cleanup-receipt-older-recordings-")
                }),
            "notice flag lives in profile data dir"
        );
        let lib_older_files: Vec<_> = std::fs::read_dir(lib.root())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".older-recordings-")
            })
            .collect();
        assert!(lib_older_files.is_empty(), "no flag file in library");
    }

    #[test]
    fn delete_now_dry_run_warns_about_a_moved_only_copy_and_yes_deletes_it() {
        let tmp = tempfile::tempdir().unwrap();
        let (id, file) = meeting(tmp.path(), Handling::Move, ProcessingStatus::Done);
        let (code, plan) = run(
            tmp.path(),
            &["retention", "delete-now", id.as_str(), "--dry-run"],
        );
        assert_eq!(code, 0, "{plan}");
        assert_eq!(plan["dry_run"], true);
        assert_eq!(plan["verdict"], "delete");
        assert_eq!(plan["reason"], "override");
        assert_eq!(plan["moved_original"], true);
        assert!(plan.get("only_copy_in_flight").is_none(), "{plan}");
        // A dry run writes nothing: no override, the file stays.
        assert_eq!(saved(tmp.path(), &id).retention_override, None);
        assert!(file.exists());

        let (code, done) = run(
            tmp.path(),
            &["retention", "delete-now", id.as_str(), "--yes"],
        );
        assert_eq!(code, 0, "{done}");
        assert_eq!(done["deleted"], true);
        assert_eq!(done["moved_original"], true);
        assert_eq!(done["recording_state"], "deleted");
        assert!(done.get("retention_error").is_none(), "{done}");
        assert!(!file.exists());
        let rec = saved(tmp.path(), &id);
        assert_eq!(
            rec.retention_override,
            Some(schema::RetentionOverride::DeleteNow)
        );
        assert_eq!(rec.state, RecordingState::Deleted);
    }

    #[test]
    fn r74_retention_apply_names_backup_left_during_leftover_cleanup() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let (id, primary) = meeting(root, Handling::Copy, ProcessingStatus::Done);
        let lib = Library::open_existing(root.join("library")).unwrap();
        let mut record = lib.load_meeting(&id).unwrap();
        record.recording.as_mut().unwrap().state = RecordingState::Deleted;
        lib.write(|tx| tx.save_meeting(&record)).unwrap();
        let backup = primary.with_file_name("backup.wav");
        std::fs::write(&backup, b"synthetic backup").unwrap();

        let (code, preview) = run(root, &["retention", "apply", "--dry-run"]);
        assert_eq!(code, 0, "{preview}");
        let token = preview["preview_confirmation"].as_str().unwrap();
        let (code, words, err) = run_text(root, &["retention", "apply", "--expect-preview", token]);
        assert_eq!(code, 0, "{err}");
        assert!(!primary.exists());
        assert_eq!(std::fs::read(&backup).unwrap(), b"synthetic backup");
        let backup = broscribe_platform::plain_verbatim(&backup.canonicalize().unwrap());
        assert!(words.contains(backup.to_str().unwrap()), "{words}");
    }

    #[test]
    fn r74_delete_now_reports_pending_write_failure_and_keeps_recording() {
        let chflags = Path::new("/usr/bin/chflags");
        if !chflags.is_file() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let (id, audio) = meeting(root, Handling::Copy, ProcessingStatus::Done);
        let lib = Library::open_existing(root.join("library")).unwrap();
        lib.write(|tx| broscribe_core::index::Index::rebuild(tx))
            .unwrap();
        assert!(
            broscribe_core::index::Index::health(lib.root())
                .unwrap()
                .is_current()
        );
        let pending = root.join("library").join(cleanup::PENDING_FILE);
        std::fs::write(&pending, b"[]").unwrap();
        let set_flag = |flag| {
            assert!(
                std::process::Command::new(chflags)
                    .arg(flag)
                    .arg(&pending)
                    .status()
                    .unwrap()
                    .success()
            );
        };
        set_flag("uchg");
        let args = ["retention", "delete-now", id.as_str(), "--yes"];
        let (code, result) = run(root, &args);
        let (text_code, words, err) = run_text(root, &args);
        set_flag("nouchg");

        assert_eq!(code, 0, "{result}");
        assert_eq!(text_code, 0, "{err}");
        assert_eq!(result["deleted"], false);
        assert_eq!(result["recording_state"], "available");
        assert_eq!(result["recording_present"], true);
        assert_eq!(saved(root, &id).state, RecordingState::Available);
        assert_eq!(std::fs::read(&audio).unwrap(), b"synthetic");
        assert_eq!(result["interruption"]["reason"], "pending_write_failed");
        assert!(words.contains("still present"), "{words}");
        assert!(words.contains("removal request"), "{words}");
        assert!(
            broscribe_core::index::Index::health(&root.join("library"))
                .unwrap()
                .is_current()
        );
    }

    #[test]
    fn r60_delete_recording_checks_each_staged_audio_file() {
        check_staged_audio_removal(true);
    }

    #[test]
    fn r60_delete_meeting_checks_each_staged_audio_file() {
        check_staged_audio_removal(false);
    }

    #[test]
    fn r61_delete_recording_distinguishes_primary_from_older_staging() {
        use broscribe_core::ledger::{Kind, Owner, Store};
        use broscribe_core::queue::{JobState, Queue};

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let (id, primary) = meeting(root, Handling::Copy, ProcessingStatus::Done);
        let library = root.join("library").canonicalize().unwrap();
        let lib = Library::open_existing(broscribe_platform::plain_verbatim(&library)).unwrap();
        let queue = Queue::open(lib.root()).unwrap();
        let job = lib
            .write(|tx| queue.enqueue(tx, "import", id.as_str(), json!({})))
            .unwrap();
        let dir = queue.job_dir(&job);
        let lease = queue
            .claim(&lib, &job, &FakeProcessProbe::new(4242))
            .unwrap()
            .unwrap();
        lease.commit(&lib, JobState::Done, |_, _| Ok(())).unwrap();
        lease.release(&lib).unwrap();
        let record = dir.join("job.json");
        let mut raw: Value = broscribe_core::fsutil::read_json(&record).unwrap();
        raw.as_object_mut().unwrap().remove("owned_staging");
        broscribe_core::fsutil::write_json_atomic(&record, &raw).unwrap();
        Store::library(lib.root())
            .record(&Owner::Meeting(id.clone()), &dir, Kind::Job)
            .unwrap();
        let staged = dir.join("audio.wav");
        std::fs::write(&staged, b"synthetic old staging").unwrap();

        let args = ["retention", "delete-now", id.as_str()];
        let (code, preview) = run(root, &[args.as_slice(), &["--dry-run"]].concat());
        assert_eq!(code, 0, "{preview}");
        assert_ne!(preview["audio_stays"], true);
        assert_eq!(preview.get("legacy_recording_kept"), Some(&Value::Null));
        assert_eq!(
            preview["left_in_place"],
            json!([{ "path": staged, "reason": "legacy_staged_audio" }])
        );
        let (code, result) = run(
            root,
            &[
                args.as_slice(),
                &[
                    "--yes",
                    "--expected-recording",
                    preview["recording_fence"].as_str().unwrap(),
                ],
            ]
            .concat(),
        );
        assert_eq!(code, 0, "{result}");
        assert_eq!(result["deleted"], true, "{result}");
        assert_eq!(result.get("legacy_recording_kept"), Some(&Value::Null));
        assert_eq!(result["left_in_place"], preview["left_in_place"]);
        assert!(!primary.exists() && staged.is_file());
    }

    fn check_staged_audio_removal(recording_only: bool) {
        use broscribe_core::ledger::{Kind, Owner, Store};
        use broscribe_core::queue::{JobState, Queue};

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let (id, primary) = meeting(root, Handling::Copy, ProcessingStatus::Done);
        let library = root.join("library").canonicalize().unwrap();
        let lib = Library::open_existing(broscribe_platform::plain_verbatim(&library)).unwrap();
        let queue = Queue::open(lib.root()).unwrap();
        let hash = saved(root, &id).sha256;
        let job = lib
            .write(|tx| queue.enqueue(tx, "import", &hash, json!({ "sha256": hash })))
            .unwrap();
        let dir = queue.job_dir(&job);
        Store::library(lib.root())
            .record(&Owner::Meeting(id.clone()), &dir, Kind::Job)
            .unwrap();
        let lease = queue
            .claim(&lib, &job, &FakeProcessProbe::new(4242))
            .unwrap()
            .unwrap();
        lease.commit(&lib, JobState::Done, |_, _| Ok(())).unwrap();
        lease.release(&lib).unwrap();

        let owned = dir.join("audio.owned.wav");
        let restored = dir.join("audio.restored.wav");
        let changed = dir.join("audio.changed.wav");
        let scratch = dir.join(".tmpKILLED");
        std::fs::create_dir(&scratch).unwrap();
        std::fs::write(scratch.join("audio.m4a"), b"synthetic interrupted encode").unwrap();
        for path in [&owned, &restored, &changed] {
            std::fs::write(path, b"synthetic staged audio").unwrap();
        }
        lib.write(|tx| {
            queue.record_owned_file(tx, &job, &owned)?;
            queue.record_owned_file(tx, &job, &changed)
        })
        .unwrap();
        std::fs::write(&changed, b"synthetic replacement audio").unwrap();
        let expected = [
            json!({ "path": restored, "reason": "unlisted" }),
            json!({ "path": changed, "reason": "changed" }),
            json!({ "path": scratch, "reason": "unlisted" }),
        ];
        let mut args = if recording_only {
            vec!["retention", "delete-now", id.as_str()]
        } else {
            vec!["delete", id.as_str()]
        };
        args.push("--dry-run");
        let (code, preview) = run(root, &args);
        assert_eq!(code, 0, "{preview}");
        for item in &expected {
            assert!(
                preview["left_in_place"]
                    .as_array()
                    .is_some_and(|items| items.contains(item)),
                "{preview}"
            );
        }
        assert!(owned.is_file(), "preview removed staged audio");
        args.pop();
        let (flag, field) = if recording_only {
            ("--expected-recording", "recording_fence")
        } else {
            ("--expect-preview", "preview_confirmation")
        };
        args.extend(["--yes", flag, preview[field].as_str().unwrap()]);
        let (code, result) = run(root, &args);
        assert_eq!(code, 0, "{result}");
        if recording_only {
            assert_eq!(result["deleted"], true, "{result}");
        } else {
            assert_eq!(result["state"], "deleted", "{result}");
            assert!(queue.get(&job).is_err(), "deleted meeting still has a job");
        }
        assert!(!primary.exists());
        assert!(!owned.exists());
        assert_eq!(std::fs::read(&restored).unwrap(), b"synthetic staged audio");
        assert_eq!(
            std::fs::read(&changed).unwrap(),
            b"synthetic replacement audio"
        );
        for item in &expected {
            assert!(
                result["left_in_place"]
                    .as_array()
                    .is_some_and(|items| items.contains(item)),
                "{result}"
            );
        }
    }

    /// Astra C r39: an enrichment job that never wrote hints and lists no
    /// files must not lose a restored `hints.json` to Delete meeting; a hints
    /// file the job did write (and still holds) goes with it.
    #[test]
    fn r62_delete_meeting_keeps_unlisted_job_metadata() {
        use broscribe_core::ledger::{Kind, Owner, Store};
        use broscribe_core::queue::{ENRICH_KIND, JobState, Queue};

        for job_wrote_hints in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path();
            let (id, _) = meeting(root, Handling::Copy, ProcessingStatus::Done);
            let library = root.join("library").canonicalize().unwrap();
            let lib = Library::open_existing(broscribe_platform::plain_verbatim(&library)).unwrap();
            let queue = Queue::open(lib.root()).unwrap();
            let job = lib
                .write(|tx| queue.enqueue(tx, ENRICH_KIND, id.as_str(), json!({})))
                .unwrap();
            let dir = queue.job_dir(&job);
            Store::library(lib.root())
                .record(&Owner::Meeting(id.clone()), &dir, Kind::Job)
                .unwrap();
            let lease = queue
                .claim(&lib, &job, &FakeProcessProbe::new(4242))
                .unwrap()
                .unwrap();
            let contents = b"[{\"name\": \"Invented Person\"}]\n";
            if job_wrote_hints {
                lease.write_metadata("hints.json", contents).unwrap();
            }
            lease.commit(&lib, JobState::Done, |_, _| Ok(())).unwrap();
            lease.release(&lib).unwrap();
            let hints = dir.join("hints.json");
            let another = dir.join("another.json");
            if !job_wrote_hints {
                assert!(queue.get(&job).unwrap().owned_files.is_empty());
                std::fs::write(&hints, contents).unwrap();
            }
            std::fs::write(&another, contents).unwrap();

            let (code, preview) = run(root, &["delete", id.as_str(), "--dry-run"]);
            assert_eq!(code, 0, "{preview}");
            let token = preview["preview_confirmation"].as_str().unwrap().to_owned();
            let args = ["delete", id.as_str(), "--yes", "--expect-preview", &token];
            let (code, result) = run(root, &args);
            assert_eq!(code, 0, "{result}");
            assert_eq!(result["state"], "deleted", "{result}");
            let left = result["left_in_place"].as_array().unwrap();
            assert!(left.contains(&json!({ "path": another, "reason": "unlisted" })));
            assert_eq!(std::fs::read(&another).unwrap(), contents);
            let hints_left = json!({ "path": hints, "reason": "unlisted" });
            if job_wrote_hints {
                assert!(!hints.exists(), "{result}");
                assert!(!left.contains(&hints_left), "{result}");
            } else {
                assert_eq!(std::fs::read(&hints).unwrap(), contents, "{result}");
                assert!(left.contains(&hints_left), "{result}");
                let previewed = preview["left_in_place"].as_array().unwrap();
                assert!(previewed.contains(&hints_left), "{preview}");
            }
        }
    }

    #[test]
    fn delete_now_refuses_when_the_confirmed_recording_changed() {
        let tmp = tempfile::tempdir().unwrap();
        let (id, file) = meeting(tmp.path(), Handling::Copy, ProcessingStatus::Done);
        let (code, plan) = run(
            tmp.path(),
            &["retention", "delete-now", id.as_str(), "--dry-run"],
        );
        assert_eq!(code, 0, "{plan}");
        let token = plan["recording_fence"].as_str().unwrap();
        let lib = Library::open_existing(tmp.path().join("library")).unwrap();
        lib.write(|tx| {
            let mut meeting = tx.library().load_meeting(&id)?;
            meeting.recording.as_mut().unwrap().handling = Handling::Move;
            tx.save_meeting(&meeting)
        })
        .unwrap();

        let (code, error) = run(
            tmp.path(),
            &[
                "retention",
                "delete-now",
                id.as_str(),
                "--yes",
                "--expected-recording",
                token,
            ],
        );
        assert_ne!(code, 0, "{error}");
        assert!(error.to_string().contains("Nothing was deleted"));
        assert_eq!(saved(tmp.path(), &id).retention_override, None);
        assert!(file.exists());
    }

    #[test]
    fn delete_now_refuses_a_referenced_original_and_waits_for_processing() {
        let tmp = tempfile::tempdir().unwrap();
        let (reference, original) =
            meeting(tmp.path(), Handling::Reference, ProcessingStatus::Done);
        let (code, plan) = run(
            tmp.path(),
            &["retention", "delete-now", reference.as_str(), "--dry-run"],
        );
        assert_eq!(code, 0, "{plan}");
        assert_eq!(
            (&plan["verdict"], &plan["reason"]),
            (&json!("keep"), &json!("reference"))
        );
        let (code, refused) = run(
            tmp.path(),
            &["retention", "delete-now", reference.as_str(), "--yes"],
        );
        assert_ne!(code, 0);
        assert_eq!(refused["error"]["code"], "invalid_input");
        assert!(original.exists());
        assert_eq!(saved(tmp.path(), &reference).retention_override, None);

        // Unfinished transcription is refused without saving a pending request.
        let (pending, file) = meeting(tmp.path(), Handling::Copy, ProcessingStatus::Queued);
        let (code, refused) = run(
            tmp.path(),
            &["retention", "delete-now", pending.as_str(), "--yes"],
        );
        assert_ne!(code, 0, "{refused}");
        assert_eq!(refused["error"]["code"], "invalid_input");
        assert!(file.exists());
        assert!(
            !tmp.path()
                .join("library")
                .join(cleanup::PENDING_FILE)
                .exists()
        );
        assert_eq!(saved(tmp.path(), &pending).retention_override, None);
        let (code, explained) = run(tmp.path(), &["retention", "explain", pending.as_str()]);
        assert_eq!(code, 0, "{explained}");
        let rows = explained["meetings"].as_array().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["meeting_id"], pending.as_str());
        assert_eq!(rows[0]["verdict"], "keep");
        assert_eq!(rows[0]["reason"], "not_processed");
    }

    #[test]
    fn scoped_apply_deletes_only_the_requested_meeting() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let (edited, edited_audio) = meeting(root, Handling::Copy, ProcessingStatus::Done);
        let (other, other_audio) = meeting(root, Handling::Copy, ProcessingStatus::Done);
        let participant = person_with_reading(root, None);
        std::fs::write(
            participant.join(broscribe_core::paths::VOICEPRINTS_JSON),
            ENROLLMENT_VOICEPRINTS,
        )
        .unwrap();
        let reading = participant.join("enrollment/reading.wav");
        assert_eq!(
            run(root, &["retention", "policy", "processed", "--yes"]).0,
            0
        );

        let (code, _) = run(root, &["retention", "apply", "--meeting", "invalid"]);
        assert_ne!(code, 0);
        assert!(edited_audio.is_file() && other_audio.is_file() && reading.is_file());

        let args = [
            "retention",
            "apply",
            "--meeting",
            edited.as_str(),
            "--meeting",
            edited.as_str(),
        ];
        let (code, report) = run(root, &args);
        assert_eq!(code, 0, "{report}");
        assert_eq!(report["checked"], 1);
        assert_eq!(report["recordings"], 1);
        assert_eq!(report["deleted"][0]["meeting_id"], edited.as_str());
        assert_eq!(report["enrollment_files_removed"], 0);
        assert_eq!(saved(root, &edited).state, RecordingState::Deleted);
        assert!(!edited_audio.exists());
        assert_eq!(saved(root, &other).state, RecordingState::Available);
        assert_eq!(std::fs::read(other_audio).unwrap(), b"synthetic");
        assert!(reading.is_file());

        // The separate, explicit library-wide operation still sees the due files.
        let (code, report) = run(root, &["retention", "apply", "--dry-run"]);
        assert_eq!(code, 0, "{report}");
        assert_eq!(report["deleted"][0]["meeting_id"], other.as_str());
        assert_eq!(report["enrollment_files_removed"], 1);
        assert!(reading.is_file());
    }

    #[test]
    fn settings_speaker_recheck_applies_retention_to_changed_meetings() {
        use broscribe_core::SpeakerId;
        use broscribe_core::schema::{Assignment, Centroid, Person, Speaker, Suggestion};

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let (edited, edited_audio) = meeting(root, Handling::Copy, ProcessingStatus::Done);
        let (other, other_audio) = meeting(root, Handling::Copy, ProcessingStatus::Done);
        let lib = Library::open_existing(root.join("library")).unwrap();
        let model = Config::default().profile.speaker_embedding;
        let person = Person::new(lib.new_person_id(), "Rae Fiction");
        lib.write(|tx| {
            tx.save_person(&person)?;
            let mut meeting = tx.load_meeting(&edited)?;
            let mut speaker = Speaker::new(SpeakerId::new(1).unwrap(), "mic");
            speaker.centroid = Some(Centroid::new(&model, &[1.0, 0.0], 1));
            speaker.assignment = Assignment::Suggested;
            speaker.suggestion = Some(Suggestion {
                person_id: person.id,
                score: 0.8,
            });
            meeting.speakers.push(speaker);
            tx.save_meeting(&meeting)?;
            broscribe_core::index::Index::rebuild(tx).map(|_| ())
        })
        .unwrap();
        assert_eq!(
            run(root, &["retention", "policy", "processed", "--yes"]).0,
            0
        );

        let (code, preview) = run(root, &["identity", "re-resolve", "--dry-run"]);
        assert_eq!(code, 0, "{preview}");
        assert_eq!(preview["after_save"]["retention"]["recordings"], 1);
        let (code, result) = run(root, &["identity", "re-resolve"]);
        assert_eq!(code, 0, "{result}");
        assert_eq!(result["total"]["cleared"], 1, "{result}");
        let (_, retention) = run(root, &["retention", "explain", edited.as_str()]);
        assert!(!edited_audio.exists(), "{retention}");
        assert_eq!(saved(root, &other).state, RecordingState::Available);
        assert_eq!(std::fs::read(other_audio).unwrap(), b"synthetic");
    }

    #[test]
    fn line_attribution_runs_retention_only_on_an_actual_change() {
        use broscribe_core::schema::{Segment, UtterancePerson};

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let (edited, edited_audio) = meeting(root, Handling::Copy, ProcessingStatus::Done);
        let (other, other_audio) = meeting(root, Handling::Copy, ProcessingStatus::Done);
        let lib = Library::open_existing(root.join("library")).unwrap();
        let segment = Segment {
            original_text: None,
            id: 1,
            track: "mic".into(),
            speaker: None,
            start: 0.0,
            end: 1.0,
            text: "Synthetic caption".into(),
            words: Vec::new(),
            speech_overlap: Vec::new(),
        };
        lib.write(|tx| {
            let mut meeting = tx.load_meeting(&edited)?;
            meeting.duration_s = 1.0;
            meeting.segments = vec![segment.clone()];
            tx.save_meeting(&meeting)
        })
        .unwrap();
        assert_eq!(
            run(root, &["retention", "policy", "processed", "--yes"]).0,
            0
        );
        let clear = [
            "transcript",
            "attribute",
            edited.as_str(),
            "--segment",
            "1",
            "--clear",
        ];
        let (code, result) = run(root, &clear);
        assert_eq!(code, 0, "{result}");
        assert!(edited_audio.is_file() && other_audio.is_file());

        lib.write(|tx| {
            let mut meeting = tx.load_meeting(&edited)?;
            meeting.utterance_people.push(UtterancePerson {
                track: segment.track.clone(),
                start: segment.start,
                end: segment.end,
                text_sha256: schema::sha256_hex(segment.text.as_bytes()),
                person_id: lib.new_person_id(),
                at: schema::now(),
                live_decision: None,
            });
            tx.save_meeting(&meeting)
        })
        .unwrap();
        let (code, result) = run(root, &clear);
        assert_eq!(code, 0, "{result}");
        assert!(
            lib.load_meeting(&edited)
                .unwrap()
                .utterance_people
                .is_empty()
        );
        assert!(!edited_audio.exists());
        assert_eq!(saved(root, &other).state, RecordingState::Available);
        assert_eq!(std::fs::read(other_audio).unwrap(), b"synthetic");
    }

    #[test]
    fn apply_with_an_expected_policy_refuses_a_different_current_rule() {
        let tmp = tempfile::tempdir().unwrap();
        let (_, file) = meeting_named(
            tmp.path(),
            Handling::Copy,
            ProcessingStatus::Done,
            None,
            None,
        );
        let (code, result) = run(tmp.path(), &["retention", "policy", "processed", "--yes"]);
        assert_eq!(code, 0, "{result}");
        // The policy write can schedule retention but does not remove this file.
        assert!(file.exists());
        let (code, result) = run(
            tmp.path(),
            &["retention", "apply", "--expect-policy", "days:30"],
        );
        assert_ne!(code, 0);
        assert_eq!(result["error"]["code"], "retention_policy_changed");
        assert!(file.exists());
        let (code, result) = run(
            tmp.path(),
            &["retention", "apply", "--expect-policy", "processed"],
        );
        assert_eq!(code, 0, "{result}");
        assert_eq!(result["recordings"], 1);
        assert!(!file.exists());
    }

    #[test]
    fn apply_dry_run_with_policy_reports_counts_and_bytes_only_without_mutating() {
        let tmp = tempfile::tempdir().unwrap();
        let secret_title = "Confidential Synthetic Quarterly Review";
        let old = schema::now() - chrono::TimeDelta::days(45);
        let recent = schema::now() - chrono::TimeDelta::days(2);
        let (old_id, old_file) = meeting_named(
            tmp.path(),
            Handling::Copy,
            ProcessingStatus::Done,
            Some(secret_title),
            Some(old),
        );
        let (recent_id, recent_file) = meeting_named(
            tmp.path(),
            Handling::Copy,
            ProcessingStatus::Done,
            Some("Recent Synthetic Standup"),
            Some(recent),
        );
        // Remove any `.queue` created by `Library::open` during test setup so
        // we can prove `--dry-run` does not recreate it.
        let _ = std::fs::remove_dir_all(tmp.path().join("library/.queue"));

        // Saved policy stays KeepForever; simulating `processed` reports both
        // recordings and their bytes without printing titles, paths or ids.
        let (code, dry) = run(
            tmp.path(),
            &["retention", "apply", "--dry-run", "--policy", "processed"],
        );
        assert_eq!(code, 0, "{dry}");
        assert_eq!(dry["dry_run"], true);
        assert_eq!(dry["policy"], "processed");
        assert_eq!(dry["checked"], 2);
        assert_eq!(dry["recordings"], 2);
        assert_eq!(dry["bytes"], 18);
        assert_eq!(dry["kept_for_live_jobs"], 0);
        assert_eq!(dry["kept_for_live_jobs_bytes"], 0);
        assert_eq!(dry["enrollment_files_removed"], 0);
        assert_eq!(dry["unreadable"], 0);
        assert!(dry.get("deleted").is_none(), "counts and bytes only: {dry}");
        let json_str = dry.to_string();
        assert!(!json_str.contains(secret_title), "{json_str}");
        assert!(!json_str.contains("audio.m4a"), "{json_str}");
        assert!(!json_str.contains(old_id.as_str()), "{json_str}");

        // Simulating `days:30` catches only the 45-day-old meeting.
        let (code, dry_days) = run(
            tmp.path(),
            &["retention", "apply", "--dry-run", "--policy", "days:30"],
        );
        assert_eq!(code, 0, "{dry_days}");
        assert_eq!(dry_days["policy"], "days:30");
        assert_eq!(dry_days["recordings"], 1);
        assert_eq!(dry_days["bytes"], 9);

        // Simulating `keep` affects zero recordings.
        let (code, dry_keep) = run(
            tmp.path(),
            &["retention", "apply", "--dry-run", "--policy", "keep"],
        );
        assert_eq!(code, 0, "{dry_keep}");
        assert_eq!(dry_keep["recordings"], 0);
        assert_eq!(dry_keep["bytes"], 0);

        // Human output also contains only counts and bytes (no titles/paths).
        let (code, out, err) = run_text(
            tmp.path(),
            &["retention", "apply", "--dry-run", "--policy", "processed"],
        );
        assert_eq!(code, 0, "stderr: {err}");
        assert!(out.contains("2 recording(s)"), "{out}");
        assert!(out.contains("18 bytes"), "{out}");
        assert!(!out.contains(secret_title), "{out}");
        assert!(!out.contains("audio.m4a"), "{out}");
        assert!(!out.contains(old_id.as_str()), "{out}");

        // Non-destructive proof: files, meeting states and config stay untouched.
        assert!(old_file.exists());
        assert!(recent_file.exists());
        assert_eq!(saved(tmp.path(), &old_id).state, RecordingState::Available);
        assert_eq!(
            saved(tmp.path(), &recent_id).state,
            RecordingState::Available
        );
        assert_eq!(
            Config::load(&tmp.path().join("data")).unwrap().retention,
            Retention::KeepForever
        );
        assert!(
            !tmp.path().join("library/.queue").exists(),
            "dry-run must not create .queue"
        );
        // Every CLI run, a dry run included, takes the data folder's mode
        // lease (admission) first, which creates `maintenance.lock` there.
        assert!(
            tmp.path()
                .join("data")
                .join(broscribe_core::maintenance::LOCK_FILE)
                .is_file()
        );

        // `--policy` without `--dry-run` is rejected.
        let (code, refused) = run(tmp.path(), &["retention", "apply", "--policy", "processed"]);
        assert_eq!(code, 2, "{refused}");
        assert_eq!(refused["error"]["code"], "invalid_input");
        assert!(old_file.exists());
        assert!(recent_file.exists());

        // Invalid policy values are rejected.
        for bad in ["days:0", "days:-1", "days:abc", "forever"] {
            let (code, err) = run(
                tmp.path(),
                &["retention", "apply", "--dry-run", "--policy", bad],
            );
            assert_eq!(code, 2, "{bad}: {err}");
            assert_eq!(err["error"]["code"], "invalid_input");
        }
    }

    /// A meeting `retention apply --dry-run --policy` sees as processed, with
    /// one shown speaker: named as a synthetic person, or not.
    fn meeting_with_speaker(root: &Path, named: bool) -> MeetingId {
        use broscribe_core::schema::{Assignment, Speaker};
        use broscribe_core::{PersonId, SpeakerId};

        let (id, _) = meeting(root, Handling::Copy, ProcessingStatus::Done);
        let lib = Library::open_existing(root.join("library")).unwrap();
        let mut m = lib.load_meeting(&id).unwrap();
        let mut speaker = Speaker::new(SpeakerId::new(1).unwrap(), "mic");
        if named {
            speaker.person_id = Some(PersonId::parse("p-a1a1a1").unwrap());
            speaker.assignment = Assignment::Confirmed;
        }
        m.speakers.push(speaker);
        lib.write(|tx| tx.save_meeting(&m)).unwrap();
        id
    }

    /// A synthetic person with a kept voice reading; `voiceprints`: the
    /// `voiceprints.json` to write next to it, if any.
    fn person_with_reading(root: &Path, voiceprints: Option<&str>) -> PathBuf {
        use broscribe_core::PersonId;
        use broscribe_core::schema::Person;

        let lib = Library::open(root.join("library")).unwrap();
        let id = PersonId::parse("p-c3c3c3").unwrap();
        lib.write(|tx| tx.save_person(&Person::new(id.clone(), "Synthetic Reader")))
            .unwrap();
        let dir = lib.person_dir(&id);
        std::fs::create_dir_all(dir.join("enrollment")).unwrap();
        std::fs::write(dir.join("enrollment/reading.wav"), b"synthetic").unwrap();
        if let Some(text) = voiceprints {
            std::fs::write(dir.join(broscribe_core::paths::VOICEPRINTS_JSON), text).unwrap();
        }
        dir
    }

    /// Valid `voiceprints.json` for [`person_with_reading`]'s person, with
    /// its enrollment voiceprint: the kept reading is then due under
    /// `processed`.
    const ENROLLMENT_VOICEPRINTS: &str = r#"{"schema_version":1,"person_id":"p-c3c3c3","embeddings":[{"id":"vp-synthetic","model":"synthetic-model","dim":1,"vector_b64":"AACAPw==","source":{"kind":"enrollment","start":0.0,"end":1.0},"strength":"confirmed","created_at":"2026-11-01T10:00:00+00:00"}]}"#;

    #[test]
    fn apply_dry_run_with_policy_tells_named_and_unnamed_meetings_apart() {
        let tmp = tempfile::tempdir().unwrap();
        let named = meeting_with_speaker(tmp.path(), true);
        let unnamed = meeting_with_speaker(tmp.path(), false);

        // `processed-and-named` waits for the unnamed speaker; `processed`
        // does not.
        let (code, and_named) = run(
            tmp.path(),
            &[
                "retention",
                "apply",
                "--dry-run",
                "--policy",
                "processed-and-named",
            ],
        );
        assert_eq!(code, 0, "{and_named}");
        assert_eq!(and_named["policy"], "processed-and-named");
        assert_eq!(and_named["checked"], 2);
        assert_eq!(and_named["recordings"], 1);
        assert_eq!(and_named["bytes"], 9);
        let (code, processed) = run(
            tmp.path(),
            &["retention", "apply", "--dry-run", "--policy", "processed"],
        );
        assert_eq!(code, 0, "{processed}");
        assert_eq!(processed["recordings"], 2);
        assert_eq!(processed["bytes"], 18);

        // Which one it is stays out of the answer, and nothing changed.
        assert!(!and_named.to_string().contains(named.as_str()));
        assert!(!and_named.to_string().contains(unnamed.as_str()));
        assert_eq!(saved(tmp.path(), &named).state, RecordingState::Available);
        assert_eq!(saved(tmp.path(), &unnamed).state, RecordingState::Available);
    }

    #[test]
    fn proposed_policy_counts_changed_recordings_without_naming_them() {
        let tmp = tempfile::tempdir().unwrap();
        let title = "Synthetic private meeting";
        let (named, first) = meeting_named(
            tmp.path(),
            Handling::Copy,
            ProcessingStatus::Done,
            Some(title),
            None,
        );
        let (unnamed, second) = meeting(tmp.path(), Handling::Copy, ProcessingStatus::Done);
        for path in [first, second] {
            std::fs::write(path, b"changed after import").unwrap();
        }
        let args = ["retention", "apply", "--dry-run", "--policy", "processed"];
        let (code, value) = run(tmp.path(), &args);
        assert_eq!(code, 0, "{value}");
        assert_eq!(value["recordings_left_in_place"], 2, "{value}");
        let (code, text, err) = run_text(tmp.path(), &args);
        assert_eq!(code, 0, "{err}");
        assert!(
            text.contains("2 recording(s) would be left in place"),
            "{text}"
        );
        for private in [title, named.as_str(), unnamed.as_str()] {
            assert!(!value.to_string().contains(private), "{value}");
            assert!(!text.contains(private), "{text}");
        }
    }

    #[test]
    fn apply_dry_run_with_policy_counts_the_kept_voice_reading() {
        let tmp = tempfile::tempdir().unwrap();
        let dry = |policy: &str| {
            let (code, value) = run(
                tmp.path(),
                &["retention", "apply", "--dry-run", "--policy", policy],
            );
            assert_eq!(code, 0, "{value}");
            value
        };

        // Without voiceprints `processed` keeps the reading.
        let dir = person_with_reading(tmp.path(), None);
        assert_eq!(dry("processed")["enrollment_files_removed"], 0);

        // Once its voiceprints exist, both immediate policies delete it, with
        // no meeting recording at all.
        std::fs::write(
            dir.join(broscribe_core::paths::VOICEPRINTS_JSON),
            ENROLLMENT_VOICEPRINTS,
        )
        .unwrap();
        for policy in ["processed", "processed-and-named"] {
            let value = dry(policy);
            assert_eq!(value["recordings"], 0, "{policy}: {value}");
            assert_eq!(value["bytes"], 0, "{policy}: {value}");
            assert_eq!(value["enrollment_files_removed"], 1, "{policy}: {value}");
        }
        assert_eq!(dry("keep")["enrollment_files_removed"], 0);
        assert!(dir.join("enrollment/reading.wav").is_file());
    }

    #[test]
    fn apply_dry_run_with_policy_reports_unreadable_meetings_and_path_free_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let (broken, _) = meeting(tmp.path(), Handling::Copy, ProcessingStatus::Done);
        meeting(tmp.path(), Handling::Copy, ProcessingStatus::Done);
        let lib = Library::open_existing(tmp.path().join("library")).unwrap();
        let broken_dir = lib.meeting_dir(&broken).unwrap();
        std::fs::write(
            broken_dir.join(broscribe_core::paths::MEETING_JSON),
            b"{ not json",
        )
        .unwrap();

        // The unreadable meeting waits for attention while the healthy meeting
        // proceeds independently (its one-time kept-list scan already completed).
        let (code, dry) = run(
            tmp.path(),
            &["retention", "apply", "--dry-run", "--policy", "processed"],
        );
        assert_eq!(code, 0, "{dry}");
        assert_eq!(dry["unreadable"], 0);
        assert_eq!(dry["recordings"], 1);
        assert_eq!(dry["pending"].as_array().unwrap().len(), 1, "{dry}");
        assert_eq!(
            dry["pending"][0]["summary"], "1 item needs a readable meeting record.",
            "{dry}"
        );
        let (code, text, err) = run_text(
            tmp.path(),
            &["retention", "apply", "--dry-run", "--policy", "processed"],
        );
        assert_eq!(code, 0, "stderr: {err}");
        assert!(text.contains("Would wait for attention"), "{text}");

        // A damaged voiceprints file leaves that person's readings waiting
        // for attention: the check still works, naming no path or person ID.
        let person = person_with_reading(tmp.path(), Some("{ not json"));
        let (code, failed) = run(
            tmp.path(),
            &["retention", "apply", "--dry-run", "--policy", "processed"],
        );
        assert_eq!(code, 0, "{failed}");
        assert_eq!(failed["pending"].as_array().unwrap().len(), 2, "{failed}");
        let whole = failed.to_string();
        for private in [
            tmp.path().to_string_lossy().as_ref(),
            "p-c3c3c3",
            "Synthetic Reader",
            "voiceprints",
            person.to_string_lossy().as_ref(),
        ] {
            assert!(!whole.contains(private), "{private} in {whole}");
        }
        let (code, text, err) = run_text(
            tmp.path(),
            &["retention", "apply", "--dry-run", "--policy", "processed"],
        );
        assert_eq!(code, 0, "{err}");
        assert!(!text.contains("p-c3c3c3"), "{text}");
        assert!(!text.contains("Synthetic Reader"), "{text}");
        assert!(text.contains("2 removal(s)"), "{text}");
        assert!(
            !text.contains(tmp.path().to_string_lossy().as_ref()),
            "{text}"
        );

        let (code, named) = run(
            tmp.path(),
            &["retention", "policy", "processed", "--dry-run"],
        );
        assert_eq!(code, 0, "{named}");
        assert!(
            named["pending"]
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| entry["title"] == "Synthetic Reader"),
            "{named}"
        );

        // A missing library folder says so, still path-free.
        let other = tempfile::tempdir().unwrap();
        let (code, missing) = run(
            other.path(),
            &["retention", "apply", "--dry-run", "--policy", "processed"],
        );
        assert_eq!(code, 1, "{missing}");
        assert_eq!(missing["error"]["message"], "Library folder wasn't found");
        assert!(
            !missing
                .to_string()
                .contains(other.path().to_string_lossy().as_ref())
        );
    }

    #[test]
    fn apply_dry_run_with_policy_counts_an_unreadable_profile_holding_a_reading() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = person_with_reading(tmp.path(), Some(ENROLLMENT_VOICEPRINTS));
        let dry = |policy: &str| {
            let (code, value) = run(
                tmp.path(),
                &["retention", "apply", "--dry-run", "--policy", policy],
            );
            assert_eq!(code, 0, "{value}");
            value
        };
        let readable = dry("processed");
        assert_eq!(readable["enrollment_files_removed"], 1);
        assert_eq!(readable["unreadable_people"], 0);

        // Damaged `person.md`, valid voiceprints and the reading beside it:
        // whether the reading goes is unknown, so it is counted as
        // unreadable rather than as nothing to delete.
        std::fs::write(
            dir.join(broscribe_core::paths::PERSON_MD),
            b"\xff\xfe not a profile",
        )
        .unwrap();
        for policy in ["processed", "processed-and-named", "days:1"] {
            let value = dry(policy);
            assert_eq!(value["unreadable_people"], 1, "{policy}: {value}");
            assert_eq!(value["enrollment_files_removed"], 0, "{policy}: {value}");
            assert_eq!(value["unreadable"], 0, "{policy}: {value}");
            assert!(!value.to_string().contains("p-c3c3c3"), "{value}");
        }
        let (code, text, err) = run_text(
            tmp.path(),
            &["retention", "apply", "--dry-run", "--policy", "processed"],
        );
        assert_eq!(code, 0, "stderr: {err}");
        assert!(text.contains("Would wait for attention"), "{text}");
        assert!(
            !text.contains("p-c3c3c3") && !err.contains("p-c3c3c3"),
            "{text}{err}"
        );

        // A real run leaves the reading alone and reports the same count.
        Config::update(&tmp.path().join("data"), |config| {
            config.retention = Retention::parse_cli("processed")?;
            Ok(())
        })
        .unwrap();
        let (code, applied) = run(tmp.path(), &["retention", "apply"]);
        assert_eq!(code, 0, "{applied}");
        assert_eq!(applied["unreadable_people"], 1);
        assert_eq!(applied["enrollment_files_removed"], 0);
        assert!(dir.join("enrollment/reading.wav").is_file());

        // A damaged profile without a reading leaves nothing unknown.
        std::fs::remove_file(dir.join("enrollment/reading.wav")).unwrap();
        assert_eq!(dry("processed")["unreadable_people"], 0);
    }

    /// A person folder whose `person.md` is missing, or is a directory,
    /// beside a kept reading and valid voiceprints is counted like a damaged
    /// one: the check never reports nothing to delete, and a real run
    /// leaves the reading alone and says so.
    #[test]
    fn apply_counts_a_reading_whose_profile_is_missing_or_a_directory() {
        for what in ["missing", "directory"] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = person_with_reading(tmp.path(), Some(ENROLLMENT_VOICEPRINTS));
            let profile = dir.join(broscribe_core::paths::PERSON_MD);
            std::fs::remove_file(&profile).unwrap();
            if what == "directory" {
                std::fs::create_dir(&profile).unwrap();
            }
            for policy in ["processed", "processed-and-named", "days:1"] {
                let (code, value) = run(
                    tmp.path(),
                    &["retention", "apply", "--dry-run", "--policy", policy],
                );
                assert_eq!(code, 0, "{what} {policy}: {value}");
                assert_eq!(value["unreadable_people"], 1, "{what} {policy}: {value}");
                assert_eq!(
                    value["enrollment_files_removed"], 0,
                    "{what} {policy}: {value}"
                );
                assert!(!value.to_string().contains("p-c3c3c3"), "{value}");
            }

            Config::update(&tmp.path().join("data"), |config| {
                config.retention = Retention::parse_cli("processed")?;
                Ok(())
            })
            .unwrap();
            let (code, applied) = run(tmp.path(), &["retention", "apply"]);
            assert_eq!(code, 0, "{what}: {applied}");
            assert_eq!(applied["unreadable_people"], 1, "{what}: {applied}");
            assert_eq!(applied["enrollment_files_removed"], 0, "{what}: {applied}");
            assert!(dir.join("enrollment/reading.wav").is_file(), "{what}");
            // The person's readings wait for attention, with the one
            // instruction and the item to move (the terminal's details).
            let (code, text, err) = run_text(tmp.path(), &["retention", "apply"]);
            assert_eq!(code, 0, "{what} stderr: {err}");
            assert!(text.contains(" pending: 1 item "), "{what}: {text}");
            assert!(text.contains(broscribe_core::cleanup::ADVICE), "{text}");
            let (code, text, err) = run_text(tmp.path(), &["retention", "apply", "--dry-run"]);
            assert_eq!(code, 0, "{what} stderr: {err}");
            assert!(text.contains("would be pending"), "{text}");
            assert!(dir.join("enrollment/reading.wav").is_file(), "{what}");
        }
    }

    #[test]
    fn apply_dry_run_with_policy_failing_before_it_runs_names_no_path() {
        let tmp = tempfile::tempdir().unwrap();
        // The data folder is a regular file: admission to it fails before
        // the command runs.
        std::fs::write(tmp.path().join("data"), b"synthetic").unwrap();
        let (code, failed) = run(
            tmp.path(),
            &["retention", "apply", "--dry-run", "--policy", "processed"],
        );
        assert_eq!(code, 1, "{failed}");
        assert_eq!(failed["error"]["code"], "io");
        assert_eq!(
            failed["error"]["message"],
            "BroScribe's data folder is unreadable"
        );
        let whole = failed.to_string();
        for private in [
            tmp.path().to_string_lossy().as_ref(),
            broscribe_core::maintenance::LOCK_FILE,
        ] {
            assert!(!whole.contains(private), "{private} in {whole}");
        }
        let (code, _, err) = run_text(
            tmp.path(),
            &["retention", "apply", "--dry-run", "--policy", "processed"],
        );
        assert_eq!(code, 1);
        assert!(
            err.contains("BroScribe's data folder is unreadable"),
            "{err}"
        );
        assert!(
            !err.contains(tmp.path().to_string_lossy().as_ref()),
            "{err}"
        );

        // Other commands keep their own message.
        let (code, other) = run(tmp.path(), &["retention", "apply", "--dry-run"]);
        assert_eq!(code, 1, "{other}");
        assert_eq!(other["error"]["code"], "io");
        assert_ne!(
            other["error"]["message"],
            "BroScribe's data folder is unreadable"
        );
    }

    #[test]
    fn stricter_policy_requires_yes_even_after_a_read_only_preview() {
        let tmp = tempfile::tempdir().unwrap();
        let (id, audio) = meeting(tmp.path(), Handling::Copy, ProcessingStatus::Done);
        let data = tmp.path().join("data");
        let original = Config::load(&data).unwrap();
        for args in [
            &["retention", "policy", "processed"][..],
            &["retention", "policy", "processed", "--dry-run"][..],
        ] {
            let (code, plan) = run(tmp.path(), args);
            assert_eq!(code, 0, "{plan}");
            assert_eq!(plan["recordings"], 1, "{plan}");
            assert_eq!(plan["changed"], false, "{plan}");
            assert_eq!(plan["confirmation_required"], true, "{plan}");
            assert_eq!(Config::load(&data).unwrap().revision(), original.revision());
            assert_eq!(Config::load(&data).unwrap().retention, original.retention);
            assert_eq!(run(tmp.path(), &["retention", "apply"]).0, 0);
            assert!(audio.is_file());
            assert_eq!(saved(tmp.path(), &id).state, RecordingState::Available);
        }
        let (code, value) = run(tmp.path(), &["retention", "policy", "processed", "--yes"]);
        assert_eq!(code, 0, "{value}");
        assert_eq!(value["changed"], true);
        assert_eq!(value["preview"]["recordings"], 1);
        assert!(audio.is_file(), "saving a policy does not run it");
        assert_eq!(run(tmp.path(), &["retention", "apply"]).0, 0);
        assert!(!audio.exists());
    }

    #[test]
    fn stricter_policy_refuses_another_library_and_lists_unreadable_meetings_by_name() {
        let tmp = tempfile::tempdir().unwrap();
        let (id, audio) = meeting(tmp.path(), Handling::Copy, ProcessingStatus::Done);
        let data = tmp.path().join("data");
        let save = |library| {
            Config::update(&data, |config| {
                config.library = library;
                Ok(())
            })
            .unwrap()
        };
        save(Some(tmp.path().join("another-library")));
        let args = &["retention", "policy", "processed", "--yes"];
        let (_, refused) = run(tmp.path(), args);
        assert_eq!(
            refused["error"]["code"], "retention_library_mismatch",
            "{refused}"
        );
        save(None);
        let lib = Library::open_existing(tmp.path().join("library")).unwrap();
        std::fs::write(
            lib.meeting_dir(&id)
                .unwrap()
                .join(broscribe_core::paths::MEETING_JSON),
            "damaged",
        )
        .unwrap();
        // One meeting that cannot be checked no longer blocks a stricter
        // rule (Fable r20): the preview lists it with the one instruction,
        // and the rule is saved; saving deletes nothing.
        let (code, saved) = run(tmp.path(), args);
        assert_eq!(code, 0, "{saved}");
        assert_eq!(saved["changed"], true, "{saved}");
        assert_eq!(
            saved["preview"]["pending"][0]["summary"],
            "1 item needs a readable meeting record."
        );
        assert_eq!(
            saved["preview"]["pending"][0]["advice"],
            "Restore the listed meeting records from a backup or make them readable, then choose Try again."
        );
        assert!(!saved.to_string().contains(id.as_str()), "{saved}");
        assert_ne!(
            Config::load(&data).unwrap().retention,
            Retention::KeepForever
        );
        assert!(audio.is_file());
    }

    #[test]
    fn retention_policy_command_saves_every_variant_and_rejects_invalid_values() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        Library::open(tmp.path().join("library")).unwrap();

        let cases = [
            (
                "processed",
                Retention::DeleteImmediately {
                    wait_until_named: false,
                },
                "delete once processed",
            ),
            (
                "processed-and-named",
                Retention::DeleteImmediately {
                    wait_until_named: true,
                },
                "delete once processed and named",
            ),
            ("days:1", Retention::DeleteAfterDays { days: 1 }, "1 day"),
            (
                "days:30",
                Retention::DeleteAfterDays { days: 30 },
                "30 days",
            ),
            (
                "days:3650",
                Retention::DeleteAfterDays { days: 3650 },
                "3650 days",
            ),
            ("keep", Retention::KeepForever, "forever"),
        ];

        for (arg, expected, phrase) in cases {
            let (code, out) = run(tmp.path(), &["retention", "policy", arg, "--yes"]);
            assert_eq!(code, 0, "{arg}: {out}");
            assert_eq!(out["policy"], arg);
            assert_eq!(out["changed"], true);
            assert!(out["revision"].as_u64().is_some());
            assert_eq!(Config::load(&data_dir).unwrap().retention, expected);

            // Setting the same value again succeeds with changed=false.
            let (code, repeat) = run(tmp.path(), &["retention", "policy", arg]);
            assert_eq!(code, 0, "{repeat}");
            assert_eq!(repeat["changed"], false);

            // Human output mentions the policy name and description.
            let (code, text, err) = run_text(tmp.path(), &["retention", "policy", arg]);
            assert_eq!(code, 0, "stderr: {err}");
            assert!(text.contains(arg), "{text}");
            assert!(text.contains(phrase), "{text}");
        }

        // Invalid policy values fail and leave config unchanged.
        for bad in ["days:0", "days:3651", "days:-7", "days:ten", "never", ""] {
            let (code, err) = run(tmp.path(), &["retention", "policy", bad]);
            assert_eq!(code, 2, "{bad}: {err}");
            assert_eq!(err["error"]["code"], "invalid_input");
        }
        assert_eq!(
            Config::load(&data_dir).unwrap().retention,
            Retention::KeepForever
        );
    }
}
