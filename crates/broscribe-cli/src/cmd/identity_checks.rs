use broscribe_core::{Error, Library, Result, config::Config, ops};
use serde_json::json;

use crate::Ctx;

pub(crate) fn snapshot(
    lib: &Library,
    config: &Config,
    person: Option<&str>,
) -> Result<ops::IdentityChecks> {
    let id = person
        .map(|name| {
            ops::find_person(lib, name)?
                .map(|person| person.id)
                .ok_or_else(|| Error::NotFound(format!("person {name}")))
        })
        .transpose()?;
    ops::identity_checks(lib, id.as_ref(), config)
}

pub(super) fn recheck(ctx: &mut Ctx<'_>, person: Option<&str>) -> Result<()> {
    let config = ctx.config()?;
    let lib = ctx.library_existing(&config)?;
    let checks = snapshot(&lib, &config, person)?;
    ctx.emit(json!(checks), |out| {
        let people = checks.groups.len();
        writeln!(
            out,
            "Compared {} confirmed identifications. {people} {} to double-check.",
            checks.compared,
            if people == 1 { "person" } else { "people" }
        )?;
        for group in &checks.groups {
            writeln!(
                out,
                "{} · {} {} to double-check",
                group.person_name,
                group.meeting_count,
                if group.meeting_count == 1 {
                    "meeting"
                } else {
                    "meetings"
                }
            )?;
            for &index in &group.alert_indices {
                let alert = &checks.alerts[index];
                writeln!(
                    out,
                    "  {} {} · voice similarity {:.2} · {} of {} reference recordings below {:.2}",
                    alert.decision.meeting_id,
                    alert.decision.speaker_id,
                    alert.score,
                    alert.recordings_below_floor,
                    alert.reference_recordings,
                    alert.similarity_floor
                )?;
            }
        }
        if checks.unreadable_meetings > 0 {
            writeln!(
                out,
                "{} meetings could not be read.",
                checks.unreadable_meetings
            )?;
        }
        Ok(())
    })
}

pub(super) fn keep(ctx: &mut Ctx<'_>, decision: ops::IdentityCheckDecision) -> Result<()> {
    let config = ctx.config()?;
    let lib = ctx.library_existing(&config)?;
    lib.write(|tx| ops::keep_identification(tx, &decision, &config))?;
    ctx.emit(json!({ "kept": decision }), |out| {
        writeln!(out, "Identification kept.")?;
        Ok(())
    })
}
