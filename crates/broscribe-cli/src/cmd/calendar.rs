//! Calendar reads use the helper's cache authority. This command never triggers a sync.

use broscribe_core::{Error, Result, calendar::EventRecordingPolicy};
use broscribe_integrations::upcoming::UpcomingCalendar;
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
            event: event_id,
            policy,
            series,
        } => {
            let policy = match policy {
                CalendarPolicyArg::Auto => Some(EventRecordingPolicy::Auto),
                CalendarPolicyArg::Ask => Some(EventRecordingPolicy::Ask),
                CalendarPolicyArg::Never => Some(EventRecordingPolicy::Never),
                CalendarPolicyArg::Default => None,
            };
            match (series, policy) {
                (true, Some(EventRecordingPolicy::Auto)) => {
                    return Err(Error::InvalidInput(
                        "a series can be set to ask, never or default, not to auto".into(),
                    ));
                }
                (true, policy) => Call::CalendarPolicySeries { event_id, policy },
                (false, Some(policy)) => Call::CalendarPolicyOverride { event_id, policy },
                (false, None) => Call::CalendarPolicyClear { event_id },
            }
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
        let text = |key: &str| response[key].as_str().unwrap_or_default().to_owned();
        let (policy, rule) = (text("policy_label"), text("rule_label"));
        return ctx.emit(response, |out| writeln!(out, "Saved. {policy} ({rule})."));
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
                "{}–{} · {} · {} ({})",
                event.start,
                event.end,
                event.title.as_deref().unwrap_or("Untitled event"),
                event.policy_label,
                event.rule_label,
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
