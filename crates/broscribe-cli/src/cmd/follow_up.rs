//! Read locally unless the user explicitly selects a native action.
use broscribe_core::{
    Error, Result,
    follow_up::{FollowUp, format_task_list},
};
use broscribe_platform::FollowUpLauncher;
use broscribe_platform_native::NativePlatform;
use serde_json::json;

use super::meeting_id;
use crate::{Ctx, cli::FollowUpAction};

pub(super) fn run(
    ctx: &mut Ctx<'_>,
    meeting: &str,
    action: FollowUpAction,
    to_participants: bool,
) -> Result<()> {
    let lib = ctx.library_existing(&ctx.config()?)?;
    let meeting = lib.load_meeting_without_words(&meeting_id(meeting)?)?;
    let people = lib.people_lookup_for_meeting(&meeting)?;
    let mut draft = FollowUp::from_meeting(&meeting, &people, ctx.deps.clock.now())?;
    if to_participants {
        draft.address_to(FollowUp::participant_addresses(&lib, &meeting)?);
    }
    let unaddressed = to_participants && draft.mail.to.is_empty();
    let no_address = "No participant has an address from an invitation or a known profile.";
    let stale_warning = "Summary out of date. Generate it again to include the summary and tasks.";
    if action == FollowUpAction::Preview {
        return ctx.emit(json!(draft), |out| {
            if !draft.mail.to.is_empty() {
                writeln!(out, "To: {}", draft.mail.to.join(", "))?;
            }
            if unaddressed {
                writeln!(out, "{no_address}")?;
            }
            writeln!(out, "{}", draft.mail.subject)?;
            if draft.summary_stale {
                writeln!(out, "{stale_warning}")?;
            }
            writeln!(out, "{}", draft.mail.body)?;
            writeln!(
                out,
                "{} ({} min)",
                draft.invite.start, draft.invite.duration_minutes
            )?;
            writeln!(out, "{}", format_task_list(&draft.tasks))
        });
    }
    let launcher = NativePlatform::follow_up(&ctx.paths.cache_dir);
    let created = hand_off(&draft, action, launcher.as_ref())?;
    if let Some(count) = created {
        let remaining = &draft.tasks[count..];
        if !remaining.is_empty() {
            ctx.exit_code = Some(1);
        }
        ctx.emit(json!({"created":count,"remaining":remaining}), |out| {
            writeln!(out, "Created {count} reminders.")?;
            if !remaining.is_empty() {
                writeln!(
                    out,
                    "Add only these remaining tasks manually to avoid duplicates."
                )?;
                writeln!(out, "{}", format_task_list(remaining))?;
            }
            Ok(())
        })
    } else {
        ctx.emit(
            json!({"opened":true, "summary_stale":draft.summary_stale}),
            |out| {
                if draft.summary_stale {
                    writeln!(out, "{stale_warning}")?;
                }
                if unaddressed {
                    writeln!(out, "{no_address}")?;
                }
                writeln!(out, "Opened draft.")
            },
        )
    }
}

fn hand_off(
    draft: &FollowUp,
    action: FollowUpAction,
    launcher: &dyn FollowUpLauncher,
) -> Result<Option<usize>> {
    match action {
        FollowUpAction::Mail => launcher.open_mail_draft(&draft.mail)?,
        FollowUpAction::Invite => launcher.open_calendar_invite(&draft.invite)?,
        FollowUpAction::Reminders => {
            if draft.tasks.is_empty() {
                return Err(Error::InvalidInput(
                    "No current open tasks. Check the meeting summary.".into(),
                ));
            }
            if !launcher.supports_native_reminders() {
                return Err(Error::Unsupported(
                    "Native reminders are unavailable. Copy tasks from the preview.".into(),
                ));
            }
            let created = launcher.create_reminders(&draft.tasks)?;
            if created > draft.tasks.len() {
                return Err(Error::Internal(
                    "Check Reminders before trying again.".into(),
                ));
            }
            return Ok(Some(created));
        }
        FollowUpAction::Preview => unreachable!(),
    }
    Ok(None)
}
