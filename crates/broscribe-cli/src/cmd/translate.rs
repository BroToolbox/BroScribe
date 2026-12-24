//! `transcript translate <meeting> --to <bcp47> [--queue]` (design §8.4a):
//! translates the saved transcript with the profile's default AI provider
//! and stores the result beside it (`Meeting::translations`); the
//! transcript is never changed. Read it with `transcript <meeting>
//! --translation <lang>`.
//!
//! The default provider is resolved here, disclosed on stderr and pinned in
//! the job: every request goes to that provider and model, and consent is
//! checked again before each one. Not available through MCP (it sends
//! meeting text to a provider); MCP reads the stored result.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use broscribe_core::Result;
use broscribe_core::queue::Queue;
use broscribe_core::translation::normalize_lang;
use broscribe_models::llm::ProviderRegistry;
use broscribe_pipeline::translate::{
    InteractiveTranslate, TranslateOutcome, enqueue_translate_request, resolve_destination_for,
    run_translate_interactive,
};
use serde_json::json;

use super::enrich::{PROVIDER_STOP_NOTICE, env, watch_interrupts};
use super::meeting_id;
use crate::{Ctx, to_value};

fn outcome_line(o: &TranslateOutcome) -> String {
    let mut line = format!(
        "Translated {} into {} with {} ({} segments",
        o.meeting_id, o.lang, o.provider, o.segments
    );
    if let Some(m) = &o.model {
        line.push_str(&format!(", {m}"));
    }
    line.push(')');
    line
}

pub(crate) fn run(
    ctx: &mut Ctx<'_>,
    meeting: &str,
    to: &str,
    provider: Option<&str>,
    expect_providers: Option<&str>,
    queue: bool,
) -> Result<()> {
    let lang = normalize_lang(to)?;
    let id = meeting_id(meeting)?;
    let config = ctx.config()?;
    let lib = ctx.library_existing(&config)?;
    // Nothing goes anywhere without consent; the run checks it again.
    let dest = broscribe_core::confirmation::admit(expect_providers, || {
        let registry = ProviderRegistry::load_with_config(ctx.data_dir(), &config)?;
        resolve_destination_for(&config, &registry, provider)
            .map(|dest| broscribe_core::confirmation::Preview {
                token: dest.confirmation.clone(),
                label: dest,
            })
            .map_err(|error| {
                if expect_providers.is_some() {
                    broscribe_core::confirmation::changed()
                } else {
                    error
                }
            })
    })?
    .label;
    ctx.note(format!(
        "Sending the transcript text (speakers only as S1, S2, …) to {}{} to translate it into {lang}.",
        dest.label,
        dest.model
            .as_deref()
            .map(|m| format!(", model {m}"))
            .unwrap_or_default()
    ));
    if queue {
        let (job, run) = lib.write(|tx| {
            let job = enqueue_translate_request(tx, &id, &lang, &dest)?;
            let run = Queue::open(tx.root())?.get(&job)?.generation_run;
            Ok((job, run))
        })?;
        if let Err(e) = super::daemon::optional_call(ctx.data_dir(), broscribe_ipc::Call::KickQueue)
        {
            ctx.note(format!(
                "note: translation queued but the agent could not be notified: {e}"
            ));
        }
        return ctx.emit(
            json!({
                "queued": true, "job_id": job, "lang": lang, "run": run,
                "provider": dest.provider, "model": dest.model,
            }),
            |out| writeln!(out, "Queued translation of {id} into {lang}: job {job}"),
        );
    }
    let cancelled = Arc::new(AtomicBool::new(false));
    watch_interrupts(
        cancelled.clone(),
        PROVIDER_STOP_NOTICE,
        ctx.background_notes(),
    );
    let ran = run_translate_interactive(
        &env(ctx, &lib, &config),
        ctx.data_dir(),
        ctx.deps.secrets.as_ref(),
        &id,
        &lang,
        &dest,
        &cancelled,
    )?;
    match ran {
        InteractiveTranslate::Ran(o) => {
            let value = json!({ "queued": false, "outcome": to_value(&o)? });
            ctx.emit(value, |out| writeln!(out, "{}", outcome_line(&o)))
        }
        // The background worker claimed the job first: it runs it.
        InteractiveTranslate::Queued(job) => {
            ctx.emit(json!({ "queued": true, "job_id": job }), |out| {
                writeln!(
                    out,
                    "The background worker is translating {id} into {lang}: job {job}"
                )
            })
        }
    }
}
