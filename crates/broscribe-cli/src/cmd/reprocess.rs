//! `reprocess <meeting> [--profile p] [--asr-only] [--lang tag|auto] [--queue]`
//! (design §11, plan M2 §9.6, §10.1): runs recognition (and, unless `--asr-only`,
//! diarization and identity) again on the stored recording, keeping
//! confirmed names, rejections and user-set action statuses. Afterwards:
//! search vectors and retention for the meeting, then enrichment when the
//! setting for the meeting's source (`auto_enrich` for an import,
//! `auto_enrich_recorded_opt_in` for a recording) approved it when the
//! transcript was saved and still does, and it has no current one.
//!
//! The run holds the meeting's `reprocess` queue job under a lease, so it
//! and a queued reprocessing never run at once (`library_busy`); a worker
//! that claimed the job first runs it instead. The first Ctrl-C (or
//! SIGTERM) saves nothing more and marks the job failed (`interrupted`,
//! never re-run); a second one quits at once.
//!
//! `--queue` asks the background worker instead: the request is checked
//! and reserved in one library write (`enqueue_reprocess_request`, the
//! same reservation as the synchronous run, so each excludes the other).
//! A refused request changes nothing: no model is loaded, no job is
//! touched and the agent is not woken.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use broscribe_core::config::normalize_language_tag;
use broscribe_core::confirmation::{self, Preview};
use broscribe_core::{Error, Library, MeetingId, Result};
use broscribe_models::{Registry, Role};
use broscribe_pipeline::Env;
use broscribe_pipeline::enrich::ApprovalAtSave;
use broscribe_pipeline::reprocess::{
    AUTO_LANGUAGE, InteractiveReprocess, ReprocessOptions, SpeechProfile,
    enqueue_reprocess_request, profile_named, run_reprocess_interactive,
};
use serde_json::json;

use super::enrich::{Approval, watch_interrupts};
use super::meeting_id;
use crate::cli::ReprocessArgs;
use crate::{Ctx, to_value};

/// What the first Ctrl-C does to a synchronous reprocessing.
const STOP_NOTICE: &str = "Stopping: the reprocessing saves nothing; press Ctrl-C again to quit \
     now (the job is then marked failed).";

/// The language `--lang` asks the speech model `asr` for, and what to tell the
/// user about it: the model ignores it, or it replaces several saved ones. A
/// language the model does not know is refused.
fn requested_language(
    data_dir: &Path,
    lib: &Library,
    id: &MeetingId,
    asr: &str,
    lang: Option<&str>,
) -> Result<(Option<String>, Vec<String>)> {
    let mut notes = Vec::new();
    let Some(lang) = lang else {
        return Ok((None, notes));
    };
    let language = if lang.trim().eq_ignore_ascii_case(AUTO_LANGUAGE) {
        AUTO_LANGUAGE.to_owned()
    } else {
        normalize_language_tag(lang).ok_or_else(|| {
            Error::InvalidInput(format!(
                "{lang:?} is not a language tag. Use auto or a tag such as en or pt-BR."
            ))
        })?
    };
    let registry = Registry::load(data_dir)?;
    let model = registry.require_as(asr, Role::Asr)?;
    if language != AUTO_LANGUAGE {
        if !model.recognises_language(&language) {
            return Err(Error::InvalidInput(format!(
                "{asr} does not recognise {language}. Choose auto, a language it supports or \
                 another model profile."
            )));
        }
        if !model.takes_language() {
            notes.push(format!(
                "{asr} detects the language itself: {language} is saved on the meeting but has \
                 no effect on recognition."
            ));
        }
    }
    let meeting = lib.load_meeting_without_words(id)?;
    let saved: BTreeSet<&str> = meeting.languages.iter().map(|l| l.lang.as_str()).collect();
    if saved.len() > 1 {
        notes.push(format!(
            "The language covers the whole recording and replaces the saved ones: {}.",
            Vec::from_iter(saved).join(", ")
        ));
    }
    Ok((Some(language), notes))
}

pub(super) fn run(ctx: &mut Ctx<'_>, a: ReprocessArgs) -> Result<()> {
    let deps = ctx.deps;
    let id = meeting_id(&a.meeting)?;
    // The active config: the producer applies `--profile` to this run only
    // (the config is not saved).
    let config = ctx.config()?;
    let lib = ctx.library_existing(&config)?;
    let cli = ctx.cli_hint(Some(&config));
    if a.queue {
        return queue(ctx, &lib, &id, &a, &cli);
    }
    let asr = profile_named(&config.profile, a.profile.as_deref())?.asr;
    let (language, notes) = requested_language(ctx.data_dir(), &lib, &id, &asr, a.lang.as_deref())?;
    for note in &notes {
        ctx.note(format!("note: {note}"));
    }
    let search = broscribe_pipeline::vectors::search_confirmation(&config, ctx.data_dir())?;
    let env = Env {
        lib: &lib,
        config: &config,
        decoders: &deps.decoder,
        probe: deps.process.as_ref(),
        execution: &deps.execution,
        progress: Some(ctx.pipeline_progress()),
    };
    let source = lib.load_meeting(&id)?.source;
    let data_dir = ctx.data_dir().to_owned();
    let approval = ApprovalAtSave::new(&data_dir, source);
    let cancelled = Arc::new(AtomicBool::new(false));
    watch_interrupts(cancelled.clone(), STOP_NOTICE, ctx.background_notes());
    let ran = run_reprocess_interactive(
        &env,
        &id,
        a.profile.as_deref(),
        ReprocessOptions {
            asr_only: a.asr_only,
            language: language.as_deref(),
        },
        deps.models.as_ref(),
        &cancelled,
        Some(&search),
        &|| approval.read(),
    )?;
    let out = match ran {
        InteractiveReprocess::Ran(out) => out,
        InteractiveReprocess::Queued(job) => {
            // The background worker claimed the job first: it runs it, with
            // its follow-ups.
            let value = json!({ "queued": true, "job_id": job, "notes": notes });
            return ctx.emit(value, |out_w| {
                writeln!(
                    out_w,
                    "The background worker is reprocessing {id}: job {job}"
                )
            });
        }
    };
    let mut enrichment = serde_json::Value::Null;
    if let Some(publication) = &out.publication {
        if let Err(e) = broscribe_pipeline::vectors::refresh_reprocessed(
            &lib,
            publication,
            &search,
            ctx.data_dir(),
            ctx.deps.secrets.as_ref(),
            &ctx.deps.execution,
        ) {
            ctx.note(format!("note: search vectors not updated: {e}"));
        }
        let publications = std::slice::from_ref(publication);
        super::retain_publications(ctx, &lib, publications);
        if out.needs_enrichment {
            enrichment = super::enrich::queue_after_import(
                ctx,
                &lib,
                publications,
                Approval::AtSave(&approval),
                false,
            );
        }
    }
    let mut value = to_value(&out)?;
    value["enrichment"] = enrichment;
    value["notes"] = json!(notes);
    ctx.emit(value, |out_w| {
        if let Some(why) = &out.skipped {
            return writeln!(out_w, "{why}");
        }
        writeln!(
            out_w,
            "Reprocessed {id}: {} segments, {} speakers ({} confirmed kept, {} named automatically, {} suggested)",
            out.segments, out.speakers, out.confirmed_kept, out.auto, out.suggested
        )?;
        if out.enrichment_stale {
            writeln!(out_w, "The summary predates reprocessing (run `{cli} enrich {id}`).")?;
        }
        if !out.needs_review.is_empty() {
            writeln!(out_w, "Needs review:")?;
            for r in &out.needs_review {
                writeln!(out_w, "  {r}")?;
            }
        }
        Ok(())
    })
}

/// `reprocess <meeting> --queue`: checks and reserves the meeting's
/// reprocessing job for the background worker in one library write, then
/// wakes the agent. A queued or running reprocessing (synchronous or not)
/// is `library_busy`. A completed or failed transcription can be queued.
/// A meeting being deleted, an unfinished transcription, missing audio, an
/// unknown profile or ASR-only on a microphone + system pair is refused.
fn queue(
    ctx: &mut Ctx<'_>,
    lib: &Library,
    id: &MeetingId,
    a: &ReprocessArgs,
    cli: &str,
) -> Result<()> {
    use broscribe_core::retention::reprocess_preview;
    use broscribe_pipeline::vectors;

    let (job, speech_profile, notes) = lib.write_admitted(
        || {
            ctx.check_request_cancelled()?;
            let config = ctx.config()?;
            let speech = confirmation::admit(a.expect_speech_profile.as_deref(), || {
                let speech =
                    SpeechProfile::from(&profile_named(&config.profile, a.profile.as_deref())?);
                Preview::from_resolved(&speech, Clone::clone, |speech| Ok(speech.fingerprint()))
            })?;
            if let Some(expected) = &a.expect_retention {
                confirmation::admit(Some(expected.as_str()), || {
                    reprocess_preview(
                        lib,
                        &lib.load_meeting_without_words(id)?,
                        &config,
                        broscribe_core::schema::now(),
                    )
                })?;
            }
            // An empty token on an inline retry intentionally allows only local follow-ups.
            let search = match a.expect_search.as_deref() {
                Some("") => String::new(),
                expected => vectors::admit_search(&config, ctx.data_dir(), expected)?,
            };
            let asr = &speech.label.asr;
            let language = requested_language(ctx.data_dir(), lib, id, asr, a.lang.as_deref())?;
            Ok((speech.label, search, language))
        },
        |tx, (speech_profile, search, (language, notes))| {
            let job = enqueue_reprocess_request(
                tx,
                id,
                a.profile.as_deref(),
                &speech_profile,
                ReprocessOptions {
                    asr_only: a.asr_only,
                    language: language.as_deref(),
                },
                Some(&search),
            )?;
            Ok((job, speech_profile, notes))
        },
    )?;
    for note in &notes {
        ctx.note(format!("note: {note}"));
    }
    let notified = match super::kick_agent(ctx) {
        Ok(true) => true,
        Ok(false) => {
            ctx.note(format!(
                "note: no agent is running; run `{cli} queue work` (or open the app) to \
                 reprocess now",
            ));
            false
        }
        Err(e) => {
            ctx.note(format!(
                "note: reprocessing queued but the agent could not be notified: {e}"
            ));
            false
        }
    };
    ctx.emit(
        json!({
            "queued": true, "job_id": job, "meeting_id": id, "agent_notified": notified,
            "speech_profile": speech_profile, "notes": notes,
        }),
        |out| writeln!(out, "Queued the reprocessing of {id}: job {job}"),
    )
}
