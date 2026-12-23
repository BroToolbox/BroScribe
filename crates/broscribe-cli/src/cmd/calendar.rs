//! Calendar reads use the helper's cache authority. This command never triggers a sync.

use broscribe_core::{Error, Result, calendar::EventRecordingPolicy};
use broscribe_integrations::upcoming::{PolicySource, SavedChoice, UpcomingCalendar};
use broscribe_ipc::Call;

use crate::{
    Ctx,
    cli::{CalendarCmd, CalendarPolicyArg},
};

pub(super) fn run(ctx: &mut Ctx<'_>, action: CalendarCmd) -> Result<()> {
    let call = match action {
        CalendarCmd::Upcoming {
            limit,
            include_today,
        } => Call::CalendarUpcoming {
            include_active: false,
            include_today,
            limit,
            library: Some(broscribe_platform::stable_path(
                &ctx.library_path(&ctx.config()?).0,
            )),
        },
        CalendarCmd::Policy {
            event,
            policy,
            series,
        } => {
            let policy = match policy {
                CalendarPolicyArg::Auto if series => {
                    let why = "a series can be set to ask, never or default, not to auto";
                    return Err(Error::InvalidInput(why.into()));
                }
                CalendarPolicyArg::Auto => Some(EventRecordingPolicy::Auto),
                CalendarPolicyArg::Ask => Some(EventRecordingPolicy::Ask),
                CalendarPolicyArg::Never => Some(EventRecordingPolicy::Never),
                CalendarPolicyArg::Default => None,
            };
            Call::calendar_choice(event, policy, series)
        }
    };
    ctx.check_request_cancelled()?;
    let upcoming = matches!(call, Call::CalendarUpcoming { .. });
    let response = super::daemon::optional_call(ctx.data_dir(), call)?.ok_or_else(|| {
        Error::DaemonUnavailable(
            "Start BroScribe Agent to use its authorized calendar cache.".into(),
        )
    })?;
    if !upcoming {
        let label = response["policy_label"].as_str();
        let label = label.unwrap_or("Recording policy unconfirmed").to_owned();
        let rule = rule(serde_json::from_value(response["decided_by"].clone()).ok());
        return ctx.emit(response, |out| writeln!(out, "Saved. {label}{rule}."));
    }
    let agenda: UpcomingCalendar = serde_json::from_value(response.clone()).map_err(|_| {
        Error::Internal("BroScribe Agent returned an invalid calendar agenda".into())
    })?;
    ctx.emit(response, |out| {
        if agenda.sources.is_empty() {
            return writeln!(
                out,
                "No calendar cache is available. Connect a calendar in Settings."
            );
        }
        for source in agenda.sources {
            write!(out, "{} · ", source.integration)?;
            match source.last_synced_at {
                Some(at) => writeln!(out, "cache as of {at}")?,
                None => writeln!(out, "cache freshness unknown")?,
            }
        }
        if agenda.events.is_empty() {
            writeln!(out, "No upcoming events in the calendar cache.")?;
        }
        for event in agenda.events {
            writeln!(
                out,
                "{}–{} · {} · {}{}",
                event.start,
                event.end,
                event.title.as_deref().unwrap_or("Untitled event"),
                event.policy_label,
                rule(event.decided_by),
            )?;
            if event.details_omitted {
                writeln!(
                    out,
                    "  Some details were omitted. Request fewer events for full details."
                )?;
            }
            if event.conflicting_start {
                writeln!(out, "  Calendar copies have different start times.")?;
            }
            if let Some(app) = event.app {
                writeln!(out, "  {app}")?;
            }
            if let Some(id) = event.event_id {
                writeln!(out, "  Event ID {id}")?;
            }
            for (choice, what) in [(event.own, "this meeting"), (event.series, "the series")] {
                if choice == Some(SavedChoice::Unreadable) {
                    writeln!(out, "  The choice for {what} can't be read; not recorded.")?;
                }
            }
            for link in event.join_links {
                writeln!(out, "  {link}")?;
            }
            for attendee in event.attendees {
                let label = attendee
                    .attendee
                    .name
                    .as_deref()
                    .or(attendee.attendee.email.as_deref())
                    .unwrap_or("Unknown attendee");
                write!(out, "  {label}")?;
                if let Some(id) = attendee.person_id {
                    write!(out, " · {id}")?;
                }
                writeln!(out)?;
            }
        }
        Ok(())
    })
}

/// Whose rule explains the outcome before it, when the agent names one.
fn rule(source: Option<PolicySource>) -> &'static str {
    match source {
        Some(PolicySource::Event) => " (this meeting)",
        Some(PolicySource::Series) => " (whole series)",
        Some(PolicySource::App) => " (app rule)",
        None => "",
    }
}
