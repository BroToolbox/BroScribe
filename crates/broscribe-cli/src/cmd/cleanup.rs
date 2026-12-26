//! `cleanup list` and `cleanup retry <target>`: the removals that wait for
//! attention (design.md "Deletion and cleanup invariants"). Each pending
//! entry names its target, its items with one plain reason each and the one
//! instruction; `retry` runs the same operation again — a meeting's
//! deletion, a recording's retention, a discard, a forget or the removal of
//! kept readings — using its committed result to say how it ended.

use std::io::Write;

use broscribe_core::cleanup::{self, PENDING, PendingEntry, Target};
use broscribe_core::lifecycle::{
    self, CaptureOwnership, DeleteOptions, DeleteState, DiscardConsent,
};
use broscribe_core::{Error, Result};
use broscribe_pipeline::retention::{self, Locations, RetryOutcome};
use serde_json::json;

use crate::{Ctx, to_value};

pub(super) fn list(ctx: &mut Ctx<'_>) -> Result<()> {
    let config = ctx.config()?;
    let lib = ctx.library_existing(&config)?;
    lifecycle::register_legacy_removals(
        &lib,
        ctx.deps.process.as_ref(),
        &DeleteOptions {
            journal_root: lifecycle::journal_root(ctx.data_dir()),
            cache_dir: Some(ctx.paths.cache_dir.clone()),
        },
    )?;
    let pending: Vec<_> = cleanup::pending_entries(lib.root())?
        .into_iter()
        .map(|entry| {
            let mut entry = entry.for_profile(&lib);
            lifecycle::check_legacy_holders(ctx.deps.process.as_ref(), &mut entry);
            let owns = entry.check_profile(&lib).is_ok();
            (entry, owns)
        })
        .collect();
    let cli = ctx.cli_hint(Some(&config));
    let library_fp = super::library_fingerprint(lib.root());
    ctx.emit(
        json!({ "pending": pending.iter().map(|(entry, owns)| {
            let mut value = to_value(entry)?;
            value["can_retry"] = json!(owns);
            value["can_dismiss_foreign"] = json!(entry.can_dismiss_foreign(&lib));
            if *owns && entry.can_dismiss() {
                value["can_dismiss"] = json!(true);
            }
            Ok(value)
        }).collect::<Result<Vec<_>>>()? }),
        |out| {
            if pending.is_empty() {
                writeln!(out, "Nothing is waiting for attention.")?;
            }
            for (entry, owns) in &pending {
                let target = entry.target.key();
                if *owns {
                    write_entry(out, entry)?;
                    if entry.needs_discard_confirmation() {
                        let cmd = super::format_bound_removal_command(
                            &cli,
                            &library_fp,
                            &["cleanup", "retry", &target],
                        );
                        writeln!(out, "Review files with {cmd}.")?;
                    }
                    if entry.can_keep_discard() {
                        let cmd = super::format_bound_removal_command(
                            &cli,
                            &library_fp,
                            &["cleanup", "dismiss", &target],
                        );
                        writeln!(out, "Keep recording with {cmd}.")?;
                    } else if entry.can_dismiss() {
                        let cmd = super::format_bound_removal_command(
                            &cli,
                            &library_fp,
                            &["cleanup", "dismiss", &target],
                        );
                        writeln!(out, "Dismiss with {cmd}.")?;
                    }
                }
                if entry.can_dismiss_foreign(&lib) {
                    if !*owns {
                        writeln!(
                            out,
                            "{} — {} ({}): {}",
                            entry.target,
                            entry.heading(),
                            entry.title.as_deref().unwrap_or("untitled"),
                            entry.other_profile_message(),
                        )?;
                    }
                    let cmd = super::format_bound_removal_command(
                        &cli,
                        &library_fp,
                        &["cleanup", "dismiss", &target, "--from-other-profile"],
                    );
                    writeln!(
                        out,
                        "{} — Dismiss with {cmd}. Nothing will be deleted.",
                        entry.target
                    )?;
                    if let Some(consequence) = dismissal_consequence(entry) {
                        writeln!(out, "{consequence}")?;
                    }
                }
            }
            Ok(())
        },
    )
}

fn write_entry(out: &mut dyn Write, entry: &PendingEntry) -> std::io::Result<()> {
    writeln!(
        out,
        "{} — {} ({}): {}",
        entry.target,
        entry.heading(),
        entry.title.as_deref().unwrap_or("untitled"),
        entry.message()
    )?;
    for item in entry.recovery_items() {
        writeln!(out, "  {} — {}", item.path.display(), item.reason.words())?;
    }
    Ok(())
}

fn dismissal_consequence(entry: &PendingEntry) -> Option<&'static str> {
    if entry.untouched && matches!(entry.target, Target::Session(_)) {
        Some("The recording will be kept so BroScribe can transcribe it and save it as a meeting.")
    } else {
        entry.dismissal_consequence()
    }
}

fn not_pending() -> Error {
    Error::Service {
        code: "cleanup_not_pending",
        message: "That cleanup entry is no longer pending. Check the current list.".into(),
    }
}

pub(super) fn dismiss(
    ctx: &mut Ctx<'_>,
    target: &str,
    expected: Option<&str>,
    expected_library: Option<&str>,
    foreign: bool,
) -> Result<()> {
    if target == broscribe_core::activity::SCHEDULED_STORAGE_ROW && !foreign {
        let lib = ctx.library_existing(&ctx.config()?)?;
        super::check_expected_library(lib.root(), expected_library)?;
        broscribe_core::activity::CleanupReceipt::dismiss_scheduled(&lib, expected)?;
        return ctx.emit(json!({ "target": target, "state": "dismissed" }), |out| {
            writeln!(out, "Storage rule receipt dismissed.")
        });
    }
    if target == broscribe_core::ledger::older::ROW && !foreign {
        let lib = ctx.library_existing(&ctx.config()?)?;
        super::check_expected_library(lib.root(), expected_library)?;
        broscribe_core::ledger::older::dismiss_notice(&lib)?;
        return ctx.emit(json!({ "target": target, "state": "dismissed" }), |out| {
            writeln!(out, "Older recordings notice dismissed.")
        });
    }
    let target = Target::parse(target)?;
    let config = ctx.config()?;
    let lib = ctx.library_existing(&config)?;
    let (storage_rule, consequence, details, keep) = lib.write_checked(
        || super::check_expected_library(lib.root(), expected_library),
        |tx| {
            super::check_expected_library(tx.root(), expected_library)?;
            let entry = cleanup::pending_entry(tx.root(), &target)?
                .filter(|entry| expected.is_none_or(|token| entry.retry_token() == token))
                .ok_or_else(not_pending)?;
            if foreign {
                cleanup::dismiss_foreign(tx, &entry)?;
            } else {
                cleanup::dismiss(tx, &entry)?;
            }
            let keep = !foreign && entry.clone().for_profile(&lib).can_keep_discard();
            let kept_unlisted =
                !foreign && !entry.untouched && matches!(entry.target, Target::Recording(_));
            let consequence = if keep {
                Some("BroScribe can transcribe and save this recording as a meeting.")
            } else if kept_unlisted {
                Some("The listed files stay in place.")
            } else {
                foreign.then(|| dismissal_consequence(&entry)).flatten()
            };
            let details = consequence
                .filter(|_| !entry.untouched)
                .map(|consequence| format!("{consequence}\n{}", entry.details_for_profile(&lib)));
            Ok((
                matches!(entry.target, Target::Recording(_))
                    && !kept_unlisted
                    && !entry.delete_now
                    && !entry.preview_only,
                consequence,
                details,
                keep,
            ))
        },
    )?;
    if keep && let Err(error) = super::kick_agent(ctx) {
        ctx.note(format!(
            "note: the agent could not refresh Recording controls: {error}"
        ));
    }
    ctx.emit(
        json!({ "target": target.key(), "state": "dismissed", "storage_rule": storage_rule,
            "consequence": consequence, "details": details }),
        |out| {
            writeln!(out, "Removal request dismissed. Nothing was deleted.")?;
            if let Some(details) = &details {
                writeln!(out, "{details}")?;
            } else if let Some(consequence) = consequence {
                writeln!(out, "{consequence}")?;
            }
            if storage_rule {
                writeln!(
                    out,
                    "Your Storage rule may create another request for this recording."
                )?;
            }
            Ok(())
        },
    )
}

/// Runs the operation of `target` again and reports how it ended.
pub(super) fn retry(
    ctx: &mut Ctx<'_>,
    target: &str,
    expected: Option<&str>,
    expected_library: Option<&str>,
    confirm_discard: Option<&str>,
) -> Result<()> {
    let target = Target::parse(target)?;
    if confirm_discard.is_some() && !matches!(target, Target::Session(_)) {
        return Err(broscribe_core::confirmation::changed());
    }
    let config = ctx.config()?;
    let lib = ctx.library_existing(&config)?;
    super::check_expected_library(lib.root(), expected_library)?;
    let cli = ctx.cli_hint(Some(&config));
    let library_fp = super::library_fingerprint(lib.root());
    let entry = cleanup::pending_entry(lib.root(), &target)?
        .filter(|entry| expected.is_none_or(|token| entry.retry_token() == token))
        .ok_or_else(not_pending)?;
    entry.check_profile(&lib)?;
    let check = || {
        super::check_expected_library(lib.root(), expected_library)?;
        if cleanup::pending_entry(lib.root(), &target)?.as_ref() == Some(&entry) {
            Ok(())
        } else {
            Err(not_pending())
        }
    };
    if entry.preview_only {
        match &target {
            Target::Recording(id) if entry.untouched => {
                return super::retention::retry_recording_preview(ctx, &lib, &config, id, check);
            }
            Target::Meeting(_) => {}
            _ => return Err(Error::InvalidInput("Invalid deletion preview.".into())),
        }
    }
    let probe = ctx.deps.process.as_ref();
    let opts = DeleteOptions {
        journal_root: lifecycle::journal_root(ctx.data_dir()),
        cache_dir: Some(ctx.paths.cache_dir.clone()),
    };
    let mut forget = None;
    let mut left_in_place = Vec::new();
    let outcome = match &target {
        Target::Meeting(id) => {
            let retry = if entry.preview_only || entry.is_meeting_preview() {
                None
            } else {
                match lifecycle::delete_meeting_checked(&lib, probe, &opts, id, check) {
                    // Activity needs a fresh choice if linked items changed before removal.
                    Err(error)
                        if entry.untouched
                            && error.code() == broscribe_core::confirmation::CHANGED_CODE =>
                    {
                        None
                    }
                    result => Some(result?),
                }
            };
            let Some(report) = retry else {
                let mut report = lifecycle::recheck_delete_preview(&lib, probe, &opts, id, check)?;
                report.apply_action_preference(config.actions.on_meeting_delete)?;
                let mut value = to_value(&report)?;
                super::lifecycle::add_left_in_place(&mut value, &report.left_in_place)?;
                if let Some(pending) = &report.pending {
                    super::lifecycle::describe_delete_pending(&mut value, &lib, &opts, pending);
                }
                return ctx.emit(
                    json!({"target": target.key(), "state": "confirm_meeting", "meeting_preview": value}),
                    |out| {
                        if let Some(token) = &report.preview_confirmation {
                            let confirm = super::lifecycle::confirmation_command(
                                out, &cli, &library_fp, &report, token,
                            )?;
                            writeln!(out, "Review with {cli} delete {id} --dry-run. Confirm the plan with {confirm}.")
                        } else {
                            writeln!(out, "{target}: {}", value["pending_summary"].as_str().unwrap_or("Still pending."))
                        }
                    },
                );
            };
            match report.state {
                DeleteState::Deleted => {
                    if report.people_affected > 0 {
                        super::kick_recheck(ctx);
                    }
                    RetryOutcome::DeletedWithItems(report.left_in_place)
                }
                _ => {
                    left_in_place = report.left_in_place;
                    RetryOutcome::Pending(report.pending.unwrap_or(entry))
                }
            }
        }
        Target::Session(session) => {
            let report = lifecycle::discard_session_checked(
                &lib,
                probe,
                &opts,
                session,
                CaptureOwnership::Agent { live: false },
                confirm_discard.map_or(DiscardConsent::Review, DiscardConsent::Confirm),
                check,
            )?;
            if let Some(preview) = report.preview {
                return ctx.emit(
                    json!({ "target": target.key(), "discard_preview": to_value(&preview)? }),
                    |out| {
                        writeln!(out, "Review the files to discard:")?;
                        for file in &preview.files {
                            writeln!(out, "  {}", file.display())?;
                        }
                        let target_key = target.key();
                        let confirm = super::format_bound_removal_command(
                            &cli,
                            &library_fp,
                            &[
                                "cleanup",
                                "retry",
                                &target_key,
                                "--confirm-discard",
                                &preview.token,
                            ],
                        );
                        let keep = super::format_bound_removal_command(
                            &cli,
                            &library_fp,
                            &["cleanup", "dismiss", &target_key],
                        );
                        writeln!(out, "Confirm with {confirm}, or keep with {keep}.")
                    },
                );
            }
            left_in_place = report.left_in_place;
            if report.complete
                && let Err(error) = super::kick_agent(ctx)
            {
                ctx.note(format!(
                    "note: the agent could not refresh Recording controls: {error}"
                ));
            }
            if let Some(pending) = report.pending {
                RetryOutcome::Pending(pending)
            } else if report.saved_meeting.is_some() {
                RetryOutcome::Kept
            } else if report.complete {
                RetryOutcome::DeletedWithItems(std::mem::take(&mut left_in_place))
            } else {
                RetryOutcome::InUse
            }
        }
        Target::Recording(_) | Target::Readings(_) | Target::PlaybackCache => {
            lib.write_checked(check, |tx| {
                let locations = Locations {
                    cache_dir: opts.cache_dir.as_deref(),
                    journal_root: Some(&opts.journal_root),
                };
                retention::retry_pending(
                    tx,
                    ctx.data_dir(),
                    probe,
                    locations,
                    &entry.clone().for_profile(&lib),
                )
            })?
        }
        Target::Person(id) | Target::Voice(id) => {
            match super::write::commit_forget(
                ctx,
                &lib,
                &config,
                broscribe_integrations::ForgetSubject::Pending(id),
                matches!(target, Target::Voice(_)),
                check,
            ) {
                Ok((result, value)) => {
                    forget = Some(value);
                    if !result.is_pending() {
                        RetryOutcome::DeletedWithItems(result.left_in_place)
                    } else {
                        RetryOutcome::Pending(
                            cleanup::pending_entry(lib.root(), &target)?.unwrap_or(entry),
                        )
                    }
                }
                Err(error) if error.code() == PENDING => RetryOutcome::Pending(
                    cleanup::pending_entry(lib.root(), &target)?.ok_or(error)?,
                ),
                Err(error) => return Err(error),
            }
        }
    };
    let left = match &outcome {
        RetryOutcome::DeletedWithItems(items)
        | RetryOutcome::KeptWithItems(items)
        | RetryOutcome::PrimaryAbsent {
            left_in_place: items,
            ..
        } => items.as_slice(),
        _ => left_in_place.as_slice(),
    };
    let mut value = json!({ "target": target.key() });
    super::lifecycle::add_left_in_place(&mut value, left)?;
    let left_details = value["left_in_place_details"].as_str().map(str::to_owned);
    let saved_keep = matches!(outcome, RetryOutcome::KeptWithItems(_))
        && matches!(
            &target,
            Target::Recording(id)
                if lib
                    .load_meeting_without_segments(id)
                    .ok()
                    .and_then(|m| m.recording)
                    .and_then(|r| r.retention_override)
                    == Some(broscribe_core::schema::RetentionOverride::Keep)
        );
    let (state, words, pending) = match outcome {
        RetryOutcome::DeletedWithItems(_) if left_details.is_some() => {
            ("deleted", "Removal complete.", None)
        }
        RetryOutcome::Deleted | RetryOutcome::DeletedWithItems(_) => ("deleted", "Deleted.", None),
        RetryOutcome::PrimaryAbsent { files, .. } => {
            value["recording_outcome"] = "already_absent".into();
            value["files_removed"] = files.into();
            let words = if left_details.is_some() {
                "The recording file was already absent. Remaining removal complete."
            } else if files > 0 {
                "The recording file was already absent; remaining copies were deleted."
            } else {
                "The recording file was already absent."
            };
            value["message"] = words.into();
            ("deleted", words, None)
        }
        RetryOutcome::KeptWithItems(_) => {
            value["recording_outcome"] = "left_in_place".into();
            if saved_keep {
                value["retention_override"] = "keep".into();
            }
            ("kept", "Kept.", None)
        }
        RetryOutcome::KeptByOverride => {
            let words = "This recording is set to Keep, so it wasn’t deleted. Choose Delete recording again if you still want to delete it.";
            value["retention_override"] = "keep".into();
            value["message"] = words.into();
            ("kept", words, None)
        }
        RetryOutcome::Kept => ("kept", "Kept.", None),
        RetryOutcome::Gone if target == Target::PlaybackCache => (
            "gone",
            "The playback cache folder can now be checked.",
            None,
        ),
        RetryOutcome::Gone => ("gone", "Already gone from the library.", None),
        RetryOutcome::InUse => (
            "in_use",
            if matches!(target, Target::Session(_)) {
                "Waiting for the recording to finish."
            } else if matches!(target, Target::Recording(_)) {
                "Still in use. Try again when it finishes."
            } else {
                "Waiting for the job to finish."
            },
            None,
        ),
        RetryOutcome::Pending(entry) => ("pending", "Still pending.", Some(entry)),
    };
    value["state"] = state.into();
    if let Some(entry) = &pending {
        value["pending"] = to_value(entry)?;
        if matches!(target, Target::Meeting(_)) {
            super::lifecycle::describe_delete_pending(&mut value, &lib, &opts, entry);
        }
    }
    if let Some(wait) = pending
        .as_ref()
        .and_then(PendingEntry::wait_message)
        .or((state == "in_use" && !matches!(target, Target::Recording(_))).then_some(words))
    {
        value["waiting"] = json!(wait);
    } else if state == "in_use" && matches!(target, Target::Recording(_)) {
        value["message"] = json!(words);
    }
    if let Some(forget) = forget {
        value["forget"] = forget;
    }
    ctx.emit(value, |out| {
        writeln!(out, "{target}: {words}")?;
        if let Some(details) = &left_details {
            writeln!(out, "Left in place:\n{details}")?;
        }
        if let Some(entry) = &pending {
            write_entry(out, entry)?;
        }
        Ok(())
    })
}
