use broscribe_core::{Error, Library, MeetingId, PersonId, Result, SpeakerId, config::Config, ops};
use serde::Deserialize;
use serde_json::json;

use crate::{Ctx, query::read_stdin, to_value};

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

fn find_person_id(lib: &Library, reference: &str) -> Result<PersonId> {
    ops::find_person(lib, reference)?
        .map(|person| person.id)
        .ok_or_else(|| Error::NotFound(format!("person {}", reference.trim())))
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
            let mut parts = Vec::new();
            if group.meeting_count > 0 {
                parts.push(format!(
                    "{} {}",
                    group.meeting_count,
                    if group.meeting_count == 1 {
                        "meeting"
                    } else {
                        "meetings"
                    }
                ));
            }
            if !group.sample_outlier_indices.is_empty() {
                let n = group.sample_outlier_indices.len();
                parts.push(format!(
                    "{n} {}",
                    if n == 1 {
                        "voice sample"
                    } else {
                        "voice samples"
                    }
                ));
            }
            writeln!(
                out,
                "{} · {} to double-check",
                group.person_name,
                parts.join(" and ")
            )?;
            for &index in &group.alert_indices {
                let alert = &checks.alerts[index];
                let closer = alert.closer_person.as_ref().map_or_else(String::new, |c| {
                    format!(
                        " · sounds closer to {} (voice similarity {:.2})",
                        c.person_name, c.score
                    )
                });
                writeln!(
                    out,
                    "  {} {} · voice similarity {:.2} · {} of {} reference recordings below {:.2}{closer}",
                    alert.decision.meeting_id,
                    alert.decision.speaker_id,
                    alert.score,
                    alert.recordings_below_floor,
                    alert.reference_recordings,
                    alert.similarity_floor
                )?;
            }
            for &index in &group.sample_outlier_indices {
                let sample = &checks.sample_outliers[index];
                let closer = sample.closer_person.as_ref().map_or_else(String::new, |c| {
                    format!(
                        " · sounds closer to {} (voice similarity {:.2})",
                        c.person_name, c.score
                    )
                });
                writeln!(
                    out,
                    "  sample {} ({}) · voice similarity {:.2} · {} of {} reference recordings below {:.2}{closer}",
                    sample.sample_id,
                    sample.source.kind.as_str(),
                    sample.score,
                    sample.recordings_below_floor,
                    sample.reference_recordings,
                    sample.similarity_floor
                )?;
            }
        }
        if !checks.kept.is_empty() {
            writeln!(
                out,
                "{} kept {} still sound different:",
                checks.kept.len(),
                if checks.kept.len() == 1 {
                    "identification"
                } else {
                    "identifications"
                }
            )?;
            for alert in &checks.kept {
                writeln!(
                    out,
                    "  {} {} · {} · voice similarity {:.2}",
                    alert.decision.meeting_id,
                    alert.decision.speaker_id,
                    alert.person_name,
                    alert.score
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReopenSpec {
    person_id: String,
    #[serde(default)]
    meeting_id: Option<String>,
    #[serde(default)]
    speaker_id: Option<String>,
    #[serde(default)]
    all: bool,
}

pub(super) fn reopen(
    ctx: &mut Ctx<'_>,
    person: Option<&str>,
    meeting: Option<&str>,
    speaker: Option<&str>,
    all: bool,
    spec_stdin: bool,
) -> Result<()> {
    let config = ctx.config()?;
    let lib = ctx.library_existing(&config)?;
    let (person_ref, meeting_ref, speaker_ref, reopen_all) = if spec_stdin {
        let spec: ReopenSpec = read_stdin("people reopen-identification")?;
        (spec.person_id, spec.meeting_id, spec.speaker_id, spec.all)
    } else {
        let person_ref = person
            .ok_or_else(|| Error::InvalidInput("give a person or --spec-stdin".into()))?
            .to_owned();
        (
            person_ref,
            meeting.map(str::to_owned),
            speaker.map(str::to_owned),
            all,
        )
    };
    if !reopen_all && (meeting_ref.is_none() || speaker_ref.is_none()) {
        return Err(Error::InvalidInput(
            "give both --meeting and --speaker, or pass --all".into(),
        ));
    }
    if reopen_all && (meeting_ref.is_some() || speaker_ref.is_some()) {
        return Err(Error::InvalidInput(
            "pass either --all or --meeting and --speaker, not both".into(),
        ));
    }
    let person_id = find_person_id(&lib, &person_ref)?;
    let mid = meeting_ref.as_deref().map(MeetingId::parse).transpose()?;
    let sid = speaker_ref
        .as_deref()
        .map(|s| s.parse::<SpeakerId>())
        .transpose()?;
    let model = &config.profile.speaker_embedding;
    let reopened =
        lib.write(|tx| ops::reopen_identification(tx, &person_id, mid.as_ref(), sid, model))?;
    ctx.emit(
        json!({
            "person_id": person_id,
            "meeting_id": mid,
            "speaker_id": sid,
            "reopened": reopened,
        }),
        |out| {
            if reopened == 0 {
                writeln!(out, "No kept identification matched.")
            } else {
                writeln!(
                    out,
                    "Reopened {reopened} kept {}.",
                    if reopened == 1 {
                        "identification"
                    } else {
                        "identifications"
                    }
                )
            }
        },
    )
}

pub(super) fn remove_sample(ctx: &mut Ctx<'_>, person: &str, sample_id: &str) -> Result<()> {
    let config = ctx.config()?;
    let lib = ctx.library_existing(&config)?;
    let person_id = find_person_id(&lib, person)?;
    let outcome = lib.write(|tx| ops::remove_voice_sample(tx, &person_id, sample_id))?;
    let agent_notified = super::kick_recheck(ctx);
    let mut value = to_value(&outcome)?;
    value["agent_notified"] = json!(agent_notified);
    ctx.emit(value, |out| {
        writeln!(
            out,
            "Removed voice sample {} from {}.",
            outcome.sample_id, outcome.person_id
        )
    })
}
