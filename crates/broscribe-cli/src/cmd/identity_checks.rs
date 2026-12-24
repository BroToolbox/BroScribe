use broscribe_core::{
    Error, Library, MeetingId, PersonId, Result, SpeakerId, config::Config, ops, render,
    schema::VoiceprintKind,
};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::{Ctx, to_value};

#[derive(Serialize)]
pub(crate) struct Recheck {
    #[serde(flatten)]
    checks: ops::IdentityChecks,
    saved_voices: ops::SavedVoices,
}

pub(crate) fn snapshot(lib: &Library, config: &Config, person: Option<&str>) -> Result<Recheck> {
    snapshot_with_clips(lib, config, person, true)
}

fn snapshot_with_clips(
    lib: &Library,
    config: &Config,
    person: Option<&str>,
    include_clips: bool,
) -> Result<Recheck> {
    let id = person
        .map(|name| super::require_person_id(lib, name))
        .transpose()?;
    let model = &config.profile.speaker_embedding;
    Ok(Recheck {
        checks: ops::identity_checks_indexed_with_clips(lib, id.as_ref(), config, include_clips)?,
        saved_voices: ops::check_saved_voices(lib, id.as_ref(), model)?,
    })
}

/// Both ends of a stretch, with tenths when they fall in the same second.
fn clock(stretch: [f64; 2]) -> [String; 2] {
    let [from, to] = stretch.map(render::format_hms);
    if from != to {
        return [from, to];
    }
    stretch.map(|s| format!("{from}.{}", (s * 10.0) as u64 % 10))
}

pub(super) fn recheck(ctx: &mut Ctx<'_>, person: Option<&str>) -> Result<()> {
    let config = ctx.config()?;
    let lib = ctx.library_existing(&config)?;
    let found = snapshot_with_clips(&lib, &config, person, ctx.json)?;
    ctx.emit_lazy(
        || json!(found),
        |out| {
        let checks = &found.checks;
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
        if !checks.kept.is_empty() || !checks.kept_sample_outliers.is_empty() {
            let kept_total = checks.kept.len() + checks.kept_sample_outliers.len();
            writeln!(
                out,
                "{kept_total} kept {} still sound different:",
                if kept_total == 1 {
                    "check"
                } else {
                    "checks"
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
            for sample in &checks.kept_sample_outliers {
                writeln!(
                    out,
                    "  sample {} ({}) · {} · voice similarity {:.2}",
                    sample.sample_id,
                    sample.source.kind.as_str(),
                    sample.person_name,
                    sample.score
                )?;
            }
        }
        writeln!(
            out,
            "Checked {} saved voice samples against their meetings.",
            found.saved_voices.checked
        )?;
        for sample in &found.saved_voices.samples {
            let when = sample.stretch.map(clock);
            let when = when.map_or(String::new(), |[from, to]| format!(" from {from} to {to}"));
            let why = match sample.doubt {
                ops::SavedVoiceDoubt::OtherVoice => "someone else speaks",
                ops::SavedVoiceDoubt::Pause => "no clear speech of theirs",
                ops::SavedVoiceDoubt::Unchecked => "could not be checked, its origin is unknown",
            };
            writeln!(
                out,
                "  {} · sample {} · {} · {why}{when}{}",
                sample.person_name,
                sample.sample_id,
                sample.meeting_id.as_ref().map_or("no meeting", |id| id.as_str()),
                if sample.kept { " · kept" } else { "" }
            )?;
        }
        if checks.unreadable_meetings > 0 {
            writeln!(
                out,
                "{} meetings could not be read.",
                checks.unreadable_meetings
            )?;
        }
        let saved = &found.saved_voices;
        for (n, what, check) in [
            (checks.unreadable_profiles, "profiles", "names"),
            (saved.unreadable_profiles, "profiles", "saved samples"),
            (saved.unreadable_meetings, "meetings", "saved samples"),
        ] {
            if n > 0 {
                writeln!(out, "{n} {what} could not be read to check {check}.")?;
            }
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

pub(super) fn keep_sample(ctx: &mut Ctx<'_>, decision: ops::SampleOutlierDecision) -> Result<()> {
    let config = ctx.config()?;
    let lib = ctx.library_existing(&config)?;
    lib.write(|tx| ops::keep_sample_outlier(tx, &decision, &config))?;
    ctx.emit(json!({ "kept": decision }), |out| {
        writeln!(out, "Voice sample kept.")?;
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
    sample_id: Option<String>,
    #[serde(default)]
    all: bool,
    /// Accepted and ignored so `alert.decision` / `SampleOutlierDecision` JSON
    /// from `people recheck --json` can be piped directly.
    #[serde(default, rename = "revision")]
    _revision: Option<String>,
}

#[derive(Serialize)]
pub(crate) struct ReopenOutcome {
    pub person_id: PersonId,
    pub meeting_id: Option<MeetingId>,
    pub speaker_id: Option<SpeakerId>,
    pub sample_id: Option<String>,
    pub reopened: usize,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn reopen_locked(
    lib: &Library,
    config: &Config,
    person: &str,
    meeting: Option<&str>,
    speaker: Option<&str>,
    sample: Option<&str>,
    all: bool,
    cli_flags: bool,
    check_cancel: impl Fn() -> Result<()>,
) -> Result<ReopenOutcome> {
    let has_meeting_pair = meeting.is_some() || speaker.is_some();
    let has_sample = sample.is_some();
    let mode_count = usize::from(all) + usize::from(has_meeting_pair) + usize::from(has_sample);
    if mode_count != 1 {
        return Err(Error::InvalidInput(
            if cli_flags {
                "give --meeting and --speaker, or --sample, or --all (exactly one)"
            } else {
                "pass meeting_id and speaker_id, or sample_id, or all: true (exactly one)"
            }
            .into(),
        ));
    }
    if has_meeting_pair && (meeting.is_none() || speaker.is_none()) {
        return Err(Error::InvalidInput(
            if cli_flags {
                "give both --meeting and --speaker"
            } else {
                "give both meeting_id and speaker_id"
            }
            .into(),
        ));
    }
    let mid = meeting.map(super::meeting_id).transpose()?;
    let sid = speaker.map(super::speaker_id).transpose()?;
    let model = &config.profile.speaker_embedding;
    let (person_id, reopened) = lib.write(|tx| {
        check_cancel()?;
        let person_id = super::require_person_id(tx.library(), person)?;
        let reopened = if let Some(sample_id) = sample {
            ops::reopen_sample_outlier(tx, &person_id, sample_id, model)?
        } else {
            ops::reopen_identification(tx, &person_id, mid.as_ref(), sid, model)?
        };
        Ok((person_id, reopened))
    })?;
    Ok(ReopenOutcome {
        person_id,
        meeting_id: mid,
        speaker_id: sid,
        sample_id: sample.map(str::to_owned),
        reopened,
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) fn reopen(
    ctx: &mut Ctx<'_>,
    person: Option<&str>,
    meeting: Option<&str>,
    speaker: Option<&str>,
    sample: Option<&str>,
    all: bool,
    spec_stdin: bool,
) -> Result<()> {
    let config = ctx.config()?;
    let lib = ctx.library_existing(&config)?;
    let (person_ref, meeting_ref, speaker_ref, sample_ref, reopen_all) = if spec_stdin {
        let spec: ReopenSpec = ctx.input_json("people reopen-identification")?;
        (
            spec.person_id,
            spec.meeting_id,
            spec.speaker_id,
            spec.sample_id,
            spec.all,
        )
    } else {
        let person_ref = person
            .ok_or_else(|| Error::InvalidInput("give a person or --spec-stdin".into()))?
            .to_owned();
        (
            person_ref,
            meeting.map(str::to_owned),
            speaker.map(str::to_owned),
            sample.map(str::to_owned),
            all,
        )
    };
    let outcome = reopen_locked(
        &lib,
        &config,
        &person_ref,
        meeting_ref.as_deref(),
        speaker_ref.as_deref(),
        sample_ref.as_deref(),
        reopen_all,
        true,
        || ctx.check_request_cancelled(),
    )?;
    ctx.emit(to_value(&outcome)?, |out| {
        if outcome.reopened == 0 {
            writeln!(out, "No kept check matched.")
        } else {
            writeln!(
                out,
                "Reopened {} kept {}.",
                outcome.reopened,
                if outcome.reopened == 1 {
                    "check"
                } else {
                    "checks"
                }
            )
        }
    })
}

pub(crate) fn remove_sample_preview(
    lib: &Library,
    person: &str,
    sample_id: &str,
) -> Result<serde_json::Value> {
    let person_id = super::require_person_id(lib, person)?;
    let preview = ops::remove_voice_sample_preview(lib, &person_id, sample_id)?;
    to_value(&preview)
}

pub(super) fn remove_sample(
    ctx: &mut Ctx<'_>,
    person: &str,
    sample_id: &str,
    dry_run: bool,
) -> Result<()> {
    let config = ctx.config()?;
    let lib = ctx.library_existing(&config)?;
    if dry_run {
        let preview = remove_sample_preview(&lib, person, sample_id)?;
        return ctx.emit(preview.clone(), |out| {
            let copies = match preview["copies"].as_u64() {
                Some(n) if n > 0 => format!(" and its copies for {n} other voice models"),
                _ => String::new(),
            };
            writeln!(
                out,
                "Would remove voice sample {} from {}{copies}. Pass --yes to confirm.",
                preview["sample_id"].as_str().unwrap_or(sample_id),
                preview["person_id"].as_str().unwrap_or(person),
            )
        });
    }
    let outcome = lib.write(|tx| {
        let person_id = super::require_person_id(tx.library(), person)?;
        ops::remove_voice_sample(tx, &person_id, sample_id)
    })?;
    let agent_notified = super::kick_recheck(ctx);
    let mut value = to_value(&outcome)?;
    value["agent_notified"] = json!(agent_notified);
    ctx.emit(value, |out| {
        writeln!(
            out,
            "Removed voice sample {} from {}.",
            outcome.sample_id, outcome.person_id
        )?;
        if outcome.kind != VoiceprintKind::Enrollment {
            writeln!(
                out,
                "To learn from that recording again, name the speaker again in the meeting."
            )?;
        }
        Ok(())
    })
}
