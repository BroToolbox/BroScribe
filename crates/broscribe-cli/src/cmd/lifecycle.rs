//! Meeting lifecycle writes: `title`, `date` and `delete` (design §7.1, §11).
//! All run the shared core service under the library lock; none has a path
//! that puts a title or a name in argv.

use std::path::Path;

use broscribe_core::cleanup::Doubt;
use broscribe_core::config::MeetingDeleteActions;
use broscribe_core::lifecycle::{self, DeleteOptions};
use broscribe_core::{Library, MeetingId, Result, ops};
use broscribe_ipc::Call;
use serde_json::{Value, json};

use super::meeting_id;
use crate::args::parse_start;
use crate::query::checked_title;
use crate::{Ctx, to_value};

/// Renames `id` (the shared session-aware service: a meeting still fed by a
/// recording session also updates that session's title sidecar). The running
/// agent is then asked to re-read that sidecar (`record.title_refresh`, no
/// second edit), so the recording panel shows the latest title; that is best
/// effort and reported as `agent_notified`.
fn set_title(
    lib: &Library,
    data_dir: &Path,
    id: &MeetingId,
    title: &str,
    history: bool,
    check: impl FnOnce() -> Result<()>,
) -> Result<Value> {
    let (outcome, titles) = lifecycle::set_meeting_title_with_history_checked(
        lib,
        &lifecycle::journal_root(data_dir),
        id,
        title,
        check,
    )?;
    let mut value = to_value(&outcome)?;
    if history {
        value["history"] = to_value(&titles)?;
    }
    if let Some(session_id) = &outcome.session_id {
        let notified = super::daemon::optional_call(
            data_dir,
            Call::RecordTitleRefresh {
                session_id: session_id.clone(),
            },
        );
        value["agent_notified"] = json!(matches!(notified, Ok(Some(_))));
    }
    Ok(value)
}

/// MCP request admission is checked after the lock is held. Only the app
/// requests an undo receipt.
pub(crate) fn set_title_checked(
    lib: &Library,
    data_dir: &Path,
    id: &MeetingId,
    title: &str,
    check: impl FnOnce() -> Result<()>,
) -> Result<Value> {
    set_title(lib, data_dir, id, title, false, check)
}

pub(super) fn title(
    ctx: &mut Ctx<'_>,
    meeting: &str,
    title: Option<String>,
    stdin: bool,
    history: bool,
) -> Result<()> {
    let id = meeting_id(meeting)?;
    let title = match (title, stdin) {
        (_, true) => ctx.input_title("title")?,
        (Some(title), false) => checked_title(&title)?,
        (None, false) => {
            return Err(broscribe_core::Error::InvalidInput(
                "give a title or --stdin".into(),
            ));
        }
    };
    let config = ctx.config()?;
    let lib = ctx.library_existing(&config)?;
    let value = set_title(&lib, ctx.data_dir(), &id, &title, history, || {
        ctx.check_request_cancelled()
    })?;
    ctx.emit(value, |out| writeln!(out, "{id}: renamed"))
}

/// `date <id> <date>`, for an imported meeting ([`ops::set_meeting_start`]).
pub(super) fn date(ctx: &mut Ctx<'_>, meeting: &str, date: &str) -> Result<()> {
    let id = meeting_id(meeting)?;
    let start = parse_start(date)?;
    let config = ctx.config()?;
    let lib = ctx.library_existing(&config)?;
    let out = ops::with_index(&lib, |tx, index| {
        ops::set_meeting_start(tx, index, ctx.data_dir(), &id, &start.into())
    })?;
    super::write::note_followups(ctx, "Meeting date", &out.followup_warnings);
    ctx.emit(to_value(&out)?, |w| {
        writeln!(w, "{id}: started {}", out.started_at.to_rfc3339())?;
        if out.recording_kept {
            writeln!(
                w,
                "the recording is kept: the new date made it due for deletion"
            )?;
        } else if let Some(at) = out.delete_after {
            writeln!(w, "the recording will be deleted after {}", at.to_rfc3339())?;
        }
        Ok(())
    })
}

/// `delete <id> --dry-run | --yes`: the plan, or the deletion, as the core
/// service reports it. Learned voice samples leave with the meeting, so a
/// deletion that touched people kicks the agent's speaker recheck.
pub(super) fn delete(
    ctx: &mut Ctx<'_>,
    meeting: &str,
    dry_run: bool,
    record_refusal: bool,
    manual_actions: Option<MeetingDeleteActions>,
    expected: Option<&str>,
    expected_library: Option<&str>,
) -> Result<()> {
    let id = meeting_id(meeting)?;
    let config = ctx.config()?;
    let lib = ctx.library_existing(&config)?;
    let opts = DeleteOptions {
        journal_root: lifecycle::journal_root(ctx.data_dir()),
        cache_dir: Some(ctx.paths.cache_dir.clone()),
    };
    let probe = ctx.deps.process.as_ref();
    let mut changed = false;
    let check_library = || super::check_expected_library(lib.root(), expected_library);
    check_library()?;
    let preference = config.actions.on_meeting_delete;
    let mut report = if record_refusal {
        lifecycle::remember_delete_refusal_checked(&lib, probe, &opts, &id, check_library)?
    } else if dry_run {
        lifecycle::delete_plan(&lib, probe, &opts, &id)?
    } else {
        match lifecycle::delete_meeting_with_actions(
            &lib,
            probe,
            &opts,
            &id,
            expected,
            lifecycle::DeleteActionChoice {
                preference,
                choice: manual_actions,
            },
            check_library,
        ) {
            Err(error)
                if expected.is_some()
                    && error.code() == broscribe_core::confirmation::CHANGED_CODE =>
            {
                check_library()?;
                changed = true;
                lifecycle::delete_plan(&lib, probe, &opts, &id)?
            }
            other => other?,
        }
    };
    if report.dry_run {
        report.apply_action_preference(preference)?;
    }
    let mut value = to_value(&report)?;
    if changed {
        value["preview_changed"] = true.into();
    }
    if let Some(entry) = &report.pending {
        describe_delete_pending(&mut value, &lib, &opts, entry);
        if !report.left_in_place.is_empty() {
            let extra = broscribe_core::cleanup::LeftItem::details(&report.left_in_place);
            let combined = match value["pending_details"].as_str() {
                Some(existing) if !existing.is_empty() => format!("{existing}\n{extra}"),
                _ => extra,
            };
            value["pending_details"] = combined.into();
        }
    }
    if !dry_run && report.people_affected > 0 && report.state == lifecycle::DeleteState::Deleted {
        value["agent_notified"] = json!(super::kick_recheck(ctx));
    }
    add_left_in_place(&mut value, &report.left_in_place)?;
    let text = value.clone();
    let cli = ctx.cli_hint(Some(&config));
    let library_fp = super::library_fingerprint(lib.root());
    ctx.emit(value, |out| {
        super::write_value(out, &text, 0)?;
        if report.state == lifecycle::DeleteState::Deleted && report.legacy_recording_kept.is_some()
        {
            writeln!(
                out,
                "{}",
                broscribe_core::cleanup::LEGACY_AUDIO_LEFT_MESSAGE
            )?;
        }
        if dry_run && report.deletion_started {
            writeln!(out, "The meeting isn’t fully deleted.")?;
        }
        if text["dismiss_foreign"].is_array() {
            let target = format!("meeting:{id}");
            let dismiss = super::format_bound_removal_command(
                &cli,
                &library_fp,
                &["cleanup", "dismiss", &target, "--from-other-profile"],
            );
            writeln!(
                out,
                "Dismiss the request for meeting:{id} with {dismiss}. Nothing will be deleted."
            )?;
        } else if let Some(token) = &report.preview_confirmation {
            let confirm = confirmation_command(out, &cli, &library_fp, &report, token)?;
            writeln!(out, "Review this plan before confirming with {confirm}.")?;
        }
        Ok(())
    })
}

pub(super) fn confirmation_command(
    out: &mut dyn std::io::Write,
    cli: &str,
    library_fp: &str,
    report: &lifecycle::DeleteReport,
    token: &str,
) -> std::io::Result<String> {
    let mut args = vec![
        "delete",
        report.meeting_id.as_str(),
        "--yes",
        "--expect-preview",
        token,
    ];
    if report.manual_actions > 0 {
        match report.manual_actions_disposition {
            MeetingDeleteActions::Ask => {
                writeln!(
                    out,
                    "The command below keeps the manual actions. Use --manual-actions delete instead to delete them."
                )?;
                args.extend(["--manual-actions", "keep"]);
            }
            MeetingDeleteActions::Delete | MeetingDeleteActions::Keep => writeln!(
                out,
                "Of the linked manual actions, {} will be deleted and {} will be kept without the meeting.",
                report.manual_actions_to_delete, report.manual_actions_to_keep
            )?,
        }
    }
    Ok(super::format_bound_removal_command(cli, library_fp, &args))
}

pub(super) fn add_left_in_place(
    value: &mut serde_json::Value,
    items: &[broscribe_core::cleanup::LeftItem],
) -> Result<()> {
    if !items.is_empty() {
        value["left_in_place"] = to_value(&items)?;
        value["left_in_place_details"] = broscribe_core::cleanup::LeftItem::details(items).into();
    }
    Ok(())
}

/// Pending meeting details are shared by Delete meeting and its cleanup retry.
pub(super) fn describe_delete_pending(
    value: &mut serde_json::Value,
    lib: &broscribe_core::Library,
    opts: &DeleteOptions,
    entry: &broscribe_core::cleanup::PendingEntry,
) {
    value["pending_summary"] = entry.summary().into();
    value["pending_details"] = entry.details_for_profile(lib).into();
    if entry.can_dismiss_foreign(lib)
        && broscribe_core::cleanup::pending_entry(lib.root(), &entry.target)
            .is_ok_and(|current| current.as_ref() == Some(entry))
    {
        value["dismiss_foreign"] = json!(entry.dismiss_args());
        value["dismiss_legacy"] = json!(entry.check_profile(lib).is_ok());
    }
    if entry.ledger_repair_meeting_in(lib.root()).is_some() && entry.check_profile(lib).is_ok() {
        value["show_folder"] = true.into();
    }
    if entry.check_profile(lib).is_ok()
        && let Some(duplicate) = entry
            .items
            .iter()
            .filter(|item| item.reason == Doubt::DuplicateMeeting)
            .nth(1)
    {
        value["show_folder"] = true.into();
        value["duplicate_folder"] = json!(duplicate.path);
    }
    if entry.check_profile(lib).is_ok()
        && let Some(wait) = entry.wait_message()
    {
        value["pending_wait"] = json!(wait);
        let recording = entry
            .items
            .iter()
            .find(|item| item.reason == Doubt::RecordingInUse);
        value["pending_recording"] = json!(recording.is_some());
        if let Some(session) = recording.and_then(|item| {
            let session = item.path.file_name()?.to_str()?;
            let journal = lifecycle::session_dir(&opts.journal_root, session).ok()?;
            (journal == item.path).then_some(session)
        }) {
            value["pending_recording_session"] = json!(session);
        }
    }
}
