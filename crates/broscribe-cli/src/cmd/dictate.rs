//! The starting connection owns capture and receives the private result.

use std::io::{BufRead as _, ErrorKind, IsTerminal, Read as _};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use broscribe_core::dictation::{
    DictationDeliveryRecord, DictationId, DictationRetryPreview, DictationStage, DictationStore,
    GlossaryStatus, SpellingSelection,
};
use broscribe_core::{Error, Result};
use broscribe_ipc::Call;
use broscribe_ipc::dictation::{
    DictationEvent, DictationMode, DictationStart, DictationStarted, DictationState,
    DictationStatus, DictationWorkerState, MAX_CAPTURE_SECONDS, RECOGNITION_TIMEOUT,
    TRANSFORMS_TIMEOUT, WORKER_TIMEOUT,
};
use broscribe_pipeline::dictation::RetryExpectation;
use broscribe_platform_native::ipc::{ANSWER_TIMEOUT, CallError, CancelToken, Client, Endpoint};
use serde_json::Value;

use crate::Ctx;
use crate::cli::{DictateCmd, DictateRecentsCmd, SpellingCmd};

use super::daemon::{call_error, connect};

pub(super) fn run(ctx: &mut Ctx<'_>, action: DictateCmd) -> Result<()> {
    let call = match action {
        DictateCmd::Start {
            temporary,
            literal,
            ai,
            translate,
            duration,
        } => {
            let params = DictationStart {
                mode: if literal {
                    DictationMode::Literal
                } else {
                    DictationMode::Toggle
                },
                ai_rewrite: ai,
                translate_to: translate,
                ..DictationStart::default()
            };
            return start(ctx, &mut open(ctx)?, params, temporary, duration);
        }
        DictateCmd::Status => Call::DictationStatus,
        DictateCmd::Warmup => Call::DictationWarmup,
        DictateCmd::Unload => Call::DictationUnload,
        DictateCmd::Spelling { action } => {
            let store = DictationStore::new(ctx.data_dir());
            if let SpellingCmd::Import { file, spec_stdin } = action {
                if spec_stdin {
                    let choice: SpellingSelection =
                        ctx.input_json("dictate spelling import").map_err(|_| {
                            Error::InvalidInput(
                                "Supply the preview revision and selected file lines as JSON."
                                    .into(),
                            )
                        })?;
                    ctx.check_request_cancelled()?;
                    let batch = store.import_glossary(&file, &choice)?;
                    let added = choice.selected.len();
                    return ctx.emit(serde_json::json!({"batch": batch, "added": added}), |out| {
                        writeln!(out, "Local spellings added: {added}. Batch: {batch}")
                    });
                }
                let preview = store.preview_glossary(&file)?;
                return ctx.emit(value(&preview)?, |out| {
                    for row in preview.rows {
                        let status = match row.status {
                            GlossaryStatus::New => "new",
                            GlossaryStatus::Duplicate => "duplicate",
                            GlossaryStatus::Conflict => "conflict",
                            GlossaryStatus::Invalid => "invalid",
                        };
                        write!(out, "{}. {status}", row.line)?;
                        if let Some(pair) = row.pair {
                            write!(out, "  {} → {}", pair.heard, pair.written)?;
                        }
                        writeln!(out)?;
                    }
                    writeln!(
                        out,
                        "Available slots: {}\nRevision: {}",
                        preview.available, preview.revision
                    )
                });
            }
            if let SpellingCmd::UndoImport { batch } = action {
                ctx.check_request_cancelled()?;
                let removed = store.undo_glossary(&batch)?;
                return ctx.emit(serde_json::json!({"removed": removed}), |out| {
                    writeln!(out, "Imported spellings removed: {removed}")
                });
            }
            if let SpellingCmd::Preview { meeting } = action {
                let lib = ctx.library_existing(&ctx.config()?)?;
                let preview = store.review_spellings(&lib.load_meeting(&meeting)?)?;
                return ctx.emit(value(&preview)?, |out| {
                    for hit in preview.occurrences {
                        writeln!(
                            out,
                            "{}. {:.1}s  {}[{} → {}]{}",
                            hit.number, hit.at_s, hit.prefix, hit.heard, hit.written, hit.suffix
                        )?;
                    }
                    writeln!(out, "Revision: {}", preview.revision)
                });
            }
            if let SpellingCmd::Apply { meeting, .. } = action {
                return super::write::apply_spellings(ctx, &store, &meeting);
            }
            if matches!(action, SpellingCmd::List) {
                let pairs = store.saved_spellings()?;
                return ctx.emit(value(&pairs)?, |out| {
                    for saved in pairs {
                        write!(out, "{} → {}", saved.pair.heard, saved.pair.written)?;
                        if let Some(batch) = saved.batch {
                            write!(out, "  (batch {batch})")?;
                        }
                        writeln!(out)?;
                    }
                    Ok(())
                });
            }
            let pair = ctx.input_json("dictate spelling").map_err(|_| {
                Error::InvalidInput("Supply JSON with heard and written strings.".into())
            })?;
            ctx.check_request_cancelled()?;
            let changed = store.set_spelling(&pair, matches!(action, SpellingCmd::Add { .. }))?;
            return ctx.emit(serde_json::json!({"changed": changed}), |out| {
                writeln!(
                    out,
                    "{}",
                    if changed {
                        "Local spellings updated."
                    } else {
                        "No change."
                    }
                )
            });
        }
        DictateCmd::Recents {
            action: DictateRecentsCmd::Last,
        } => {
            let entry = DictationStore::new(ctx.data_dir())
                .last_delivered()?
                .ok_or_else(|| Error::NotFound("No delivered dictation is available.".into()))?
                .entry;
            return ctx.emit(
                serde_json::json!({"id": entry.id, "text": entry.text}),
                |out| write!(out, "{}", entry.text),
            );
        }
        DictateCmd::Recents {
            action:
                DictateRecentsCmd::Draft {
                    id,
                    meeting,
                    action,
                },
        } => {
            let lib = ctx.library_existing(&ctx.config()?)?;
            let (target, entry) = DictationStore::new(ctx.data_dir()).meeting_draft(
                &lib,
                &meeting,
                &DictationId::parse(&id)?,
                None,
            )?;
            let mut draft = serde_json::json!({"meeting_id": meeting, "title": target.title});
            if action {
                draft["action"] = value(&entry.action_draft(meeting))?;
                if !ctx.json {
                    ctx.note(format!("Authorized tools can read saved actions. Review the meeting, owner and due date. Keep the text on one line, up to {} characters. To create a separate action, pass the action object to actions add --spec-stdin. It can outlive the meeting.", broscribe_core::manual_actions::MAX_TEXT));
                }
            } else {
                let revision = broscribe_core::ops::notes_body_revision(&target);
                let notes = broscribe_core::ops::append_note_draft(
                    target.notes_body.as_deref().unwrap_or_default(),
                    &entry.text,
                );
                let notes = broscribe_core::ops::normalize_notes_body(&notes)?;
                draft["notes"] = Value::String(notes.unwrap_or_default());
                if !ctx.json {
                    ctx.note(format!("Authorized tools can read saved notes. Review the text. To save, pass the notes text to meeting notes {meeting} --stdin --expect {revision}."));
                }
                draft["notes_revision"] = Value::String(revision);
            }
            return ctx.emit(draft.clone(), |out| {
                serde_json::to_writer_pretty(&mut *out, &draft)?;
                writeln!(out)
            });
        }
        DictateCmd::Recents {
            action: DictateRecentsCmd::List,
        } => {
            // From the profile's files, as the app: it works without the agent.
            let entries = DictationStore::new(ctx.data_dir()).list()?;
            let reply =
                serde_json::to_value(&entries).map_err(|e| Error::Internal(e.to_string()))?;
            return ctx.emit(reply, |out| {
                for entry in entries {
                    let pending = match entry.stage {
                        _ if entry.rewrite_review.is_some() => "[review rewrite] ",
                        Some(DictationStage::AwaitingTranslation { .. }) => {
                            "[translation pending] "
                        }
                        Some(DictationStage::AwaitingRewrite) => "[rewrite pending] ",
                        _ => "",
                    };
                    writeln!(out, "{}\t{pending}{}", entry.id, entry.text)?;
                }
                Ok(())
            });
        }
        DictateCmd::Recents {
            action:
                DictateRecentsCmd::Retry {
                    id,
                    plan,
                    plan_stdin,
                    expect_revision,
                },
        } => {
            let id = DictationId::parse(&id)?;
            if plan {
                let plan = broscribe_pipeline::dictation::retry_plan(ctx.data_dir(), &id)?;
                return ctx.emit(value(&plan)?, |out| {
                    serde_json::to_writer_pretty(&mut *out, &plan)?;
                    writeln!(out)
                });
            }
            let cancel = ctx.request_cancel.clone().unwrap_or_default();
            let expected = retry_expectation(ctx, expect_revision, plan_stdin, &cancel)?;
            watch_preview(ctx, &cancel);
            let preview = broscribe_pipeline::dictation::retry(
                ctx.data_dir(),
                &id,
                expected.as_ref(),
                &cancel,
                ctx.deps.secrets.as_ref(),
                &ctx.deps.execution,
            )?;
            return emit_preview(ctx, &preview);
        }
        DictateCmd::Recents {
            action:
                DictateRecentsCmd::Retranscribe {
                    id,
                    expect_revision,
                },
        } => {
            let id = DictationId::parse(&id)?;
            let cancel = ctx.request_cancel.clone().unwrap_or_default();
            let revision = if expect_revision {
                Some(read_revision(ctx, &cancel)?)
            } else {
                None
            };
            watch_preview(ctx, &cancel);
            let preview = retranscribe(ctx, &id, revision.as_deref(), &cancel)?;
            return emit_preview(ctx, &preview);
        }
        DictateCmd::Recents {
            action: DictateRecentsCmd::ApplyRetry { id, yes },
        } => {
            let id = DictationId::parse(&id)?;
            if !yes {
                return Err(Error::InvalidInput(
                    "Review the preview, then use --yes to save it.".into(),
                ));
            }
            let bytes =
                ctx.input_bytes("dictation preview", broscribe_ipc::MAX_LINE_BYTES as u64)?;
            let preview = serde_json::from_slice(&bytes)
                .map_err(|_| Error::InvalidInput("Invalid dictation preview.".into()))?;
            let entry = DictationStore::new(ctx.data_dir()).apply_retry(&id, &preview)?;
            return ctx.emit(value(&entry)?, |out| {
                if entry.can_retry_text() {
                    writeln!(out, "Updated {}. Rewriting is still pending.", entry.id)
                } else {
                    writeln!(out, "Updated {}.", entry.id)
                }
            });
        }
        DictateCmd::Recents {
            action: DictateRecentsCmd::Delete { id },
        } => Call::DictationRecentsDelete {
            id: DictationId::parse(&id)?,
        },
        DictateCmd::Recents {
            action: DictateRecentsCmd::Clear,
        } => Call::DictationRecentsClear,
    };
    let mut client = open(ctx)?;
    let status_call = matches!(call, Call::DictationStatus);
    let mcp_status = ctx.request_library.is_some() && status_call;
    let unload = matches!(call, Call::DictationUnload);
    let response = if call.is_connection_dictation() {
        client.call(call)
    } else {
        client.call_connected_mutating(&Endpoint::new(ctx.data_dir()), call, &CancelToken::new())
    }
    .map_err(|error| {
        if mcp_status {
            sanitize_mcp_status_error(error)
        } else {
            call_error(error)
        }
    })?;
    if status_call {
        let status: DictationStatus = from_value(response)?;
        let shortcuts = ctx.raw_config().ok().map(|config| {
            serde_json::json!({
                "hold_enabled": config.dictation.hold_enabled,
                "toggle_enabled": config.dictation.toggle_enabled,
                "ai_enabled": config.dictation.ai_enabled,
            })
        });
        let recents_count = DictationStore::new(ctx.data_dir()).recents_count().ok();
        let payload = if mcp_status {
            // Allow only typed metadata. Diagnostics and future IPC fields may contain private text.
            serde_json::json!({
                "state": status.state,
                "worker": status.worker,
                "metrics": status.metrics,
                "shortcuts": shortcuts,
                "recents_count": recents_count,
            })
        } else {
            serde_json::json!({
                "state": status.state,
                "dictation_id": status.dictation_id,
                "worker": status.worker,
                "last_issue": status.last_issue,
                "metrics": status.metrics,
                "shortcuts": shortcuts,
                "recents_count": recents_count,
            })
        };
        return ctx.emit(payload.clone(), |out| super::write_value(out, &payload, 0));
    }
    let message = if unload {
        let status: DictationStatus = from_value(response.clone())?;
        Some(if status.worker == DictationWorkerState::Unloaded {
            "Dictation worker unloaded."
        } else {
            "Dictation worker will unload after dictation finishes."
        })
    } else {
        None
    };
    ctx.emit(response.clone(), |out| match message {
        Some(message) => writeln!(out, "{message}"),
        None => super::write_value(out, &response, 0),
    })
}

fn open(ctx: &Ctx<'_>) -> Result<Client> {
    connect(ctx.data_dir(), Duration::from_secs(5))?.ok_or_else(unavailable)
}

pub(super) fn unload_for_model_change(data_dir: &std::path::Path) -> Result<()> {
    request_unload(data_dir).map(|_| ())
}

pub(super) fn unload_before_model_removal(data_dir: &std::path::Path) -> Result<()> {
    if request_unload(data_dir)?.is_some_and(|status| {
        status.state != DictationState::Idle || status.worker != DictationWorkerState::Unloaded
    }) {
        return Err(service(
            "dictation_busy",
            "Finish or cancel the active dictation before removing an ASR model.",
        ));
    }
    Ok(())
}

/// Request a reap, tolerating agents that predate dictation.
fn request_unload(data_dir: &std::path::Path) -> Result<Option<DictationStatus>> {
    let Some(client) = connect(data_dir, Duration::from_secs(5))? else {
        return Ok(None);
    };
    match client.call_connected_mutating(
        &Endpoint::new(data_dir),
        Call::DictationUnload,
        &CancelToken::new(),
    ) {
        Ok(reply) => from_value(reply).map(Some),
        Err(CallError::Remote(error)) if error.is_missing_method("dictation.unload") => Ok(None),
        Err(error) => Err(call_error(error)),
    }
}

/// Desktop requests leave stdin open after a fixed revision or a single
/// compact plan line. EOF then cancels the provider through the same flag as
/// Ctrl-C. Terminal --plan-stdin accepts ordinary (including pretty) JSON.
fn retry_expectation(
    ctx: &Ctx<'_>,
    expect_revision: bool,
    plan_stdin: bool,
    cancel: &Arc<AtomicBool>,
) -> Result<Option<RetryExpectation>> {
    if !expect_revision && !plan_stdin {
        return Ok(None);
    }
    if !plan_stdin {
        return read_revision(ctx, cancel)
            .map(RetryExpectation::Revision)
            .map(Some);
    }
    let limit = broscribe_ipc::MAX_LINE_BYTES as u64;
    let bytes = if !expect_revision || ctx.request_input.is_some() || ctx.request_cancel.is_some() {
        ctx.input_bytes("dictation retry input", limit)?
    } else {
        let mut line = Vec::new();
        std::io::stdin()
            .lock()
            .take(limit)
            .read_until(b'\n', &mut line)
            .map_err(|e| Error::io("reading the saved dictation plan", e))?;
        if !line.ends_with(b"\n") {
            return Err(Error::InvalidInput(
                "Incomplete dictation retry plan.".into(),
            ));
        }
        super::models::watch_pull_stdin(cancel.clone(), None);
        line
    };
    Ok(Some(RetryExpectation::Plan(
        serde_json::from_slice(&bytes)
            .map_err(|_| Error::InvalidInput("Invalid dictation retry plan.".into()))?,
    )))
}

fn read_revision(ctx: &Ctx<'_>, cancel: &Arc<AtomicBool>) -> Result<Vec<u8>> {
    if ctx.request_input.is_some() || ctx.request_cancel.is_some() {
        return ctx.input_bytes("saved dictation revision", 64);
    }
    let mut bytes = vec![0; 64];
    std::io::stdin()
        .read_exact(&mut bytes)
        .map_err(|e| Error::io("reading the saved dictation revision", e))?;
    super::models::watch_pull_stdin(cancel.clone(), None);
    Ok(bytes)
}

fn watch_preview(ctx: &Ctx<'_>, cancel: &Arc<AtomicBool>) {
    // A provider can own a separate process group. Give it the same
    // cleanup path on a terminal interrupt as on desktop cancellation.
    if ctx.env_selectors == crate::EnvSelectors::Process && ctx.request_cancel.is_none() {
        super::enrich::watch_interrupts(
            cancel.clone(),
            "Stopping the preview. Press Ctrl-C again to quit immediately.",
            ctx.background_notes(),
        );
    }
}

fn emit_preview(ctx: &mut Ctx<'_>, preview: &DictationRetryPreview) -> Result<()> {
    if !ctx.json {
        ctx.note(format_args!(
            "Review the proposed text. To save it, pass this JSON on stdin to broscribe dictate recents apply-retry {} --yes.",
            preview.id
        ));
    }
    ctx.emit_try_lazy(
        || value(preview),
        |out| {
            serde_json::to_writer_pretty(&mut *out, preview)?;
            writeln!(out)
        },
    )
}

fn retranscribe(
    ctx: &Ctx<'_>,
    id: &DictationId,
    expected: Option<&[u8]>,
    cancelled: &AtomicBool,
) -> Result<DictationRetryPreview> {
    let store = DictationStore::new(ctx.data_dir());
    let check = || {
        if cancelled.load(Ordering::Acquire) {
            return Err(service("dictation_cancelled", "Transcription cancelled."));
        }
        Ok(())
    };
    check()?;
    let input = store.recording(id).map_err(|error| {
        if expected.is_none() && error.code() == broscribe_core::confirmation::CHANGED_CODE {
            Error::NotFound(
                "No recording is available to transcribe again for this dictation.".into(),
            )
        } else {
            error
        }
    })?;
    if let Some(expected) = expected
        && expected != store.retry_revision(&input.entry)?.as_bytes()
    {
        return Err(broscribe_core::confirmation::changed());
    }
    let revision = input.revision;
    drop(input.wav);
    let mut client = open(ctx)?;
    check()?;
    let call = Call::DictationRetranscribe {
        id: id.clone(),
        revision: revision.clone(),
    };
    let method = call.method();
    let started: DictationStarted = match client.call(call) {
        Ok(reply) => from_value(reply)?,
        Err(CallError::Remote(error)) if error.is_missing_method(method) => {
            return Err(service(
                "helper_outdated",
                "Update and restart BroScribe Agent to transcribe a recording again.",
            ));
        }
        Err(error) => return Err(call_error(error)),
    };
    // Closing this private connection cancels the worker on an interrupt,
    // a desktop cancellation or timeout. No capture and no automatic save.
    let deadline = Instant::now() + WORKER_TIMEOUT + RECOGNITION_TIMEOUT + ANSWER_TIMEOUT;
    loop {
        check()?;
        let now = Instant::now();
        if now >= deadline {
            return Err(service(
                "dictation_timeout",
                "Timed out waiting for transcription.",
            ));
        }
        let event = match client.next_dictation_before(now + Duration::from_millis(100)) {
            Ok(Some(event)) => event,
            Ok(None) => return Err(unavailable()),
            Err(error) if error.kind() == ErrorKind::TimedOut => continue,
            Err(error) => return Err(error.into()),
        };
        match event {
            DictationEvent::TemporaryResult {
                dictation_id,
                result,
                incomplete_reason: None,
                rewrite_review: None,
            } if dictation_id == started.dictation_id
                && !result.ai_rewritten
                && result.target_language.is_none() =>
            {
                let current = store.recording(id)?;
                check()?;
                if current.revision != revision {
                    return Err(broscribe_core::confirmation::changed());
                }
                return current.proposal(&store, &result.text, result.source_language);
            }
            DictationEvent::Preempted { reason, .. } => {
                return Err(service("dictation_preempted", &reason));
            }
            DictationEvent::Cancelled { .. } => {
                return Err(service("dictation_cancelled", "Transcription cancelled."));
            }
            DictationEvent::Failed { code, message, .. } => {
                return Err(call_error(CallError::Remote(broscribe_ipc::IpcError::new(
                    code, message,
                ))));
            }
            _ => return Err(Error::Internal("Unexpected transcription reply.".into())),
        }
    }
}

fn start(
    ctx: &mut Ctx<'_>,
    client: &mut Client,
    mut params: DictationStart,
    temporary: bool,
    duration: Option<u64>,
) -> Result<()> {
    const EVENT_POLL: Duration = Duration::from_millis(100);
    let triggered = Instant::now();
    // Live CLI capture can inherit a configured translation too. A terminal
    // without a verifiable editor can still recognize locally and retry a
    // saved step explicitly. Never infer permission from its process name.
    let output = broscribe_platform_native::NativePlatform::dictation_output();
    let pinned = (params.mode != DictationMode::Literal)
        .then(|| output.capture_target_at(triggered).ok())
        .flatten()
        .filter(broscribe_platform::TargetApp::can_verify_for_dictation);
    params.verify_target = pinned.is_some();
    if !params.verify_target
        && params.mode != DictationMode::Literal
        && (params.ai_rewrite
            || params.translate_to.is_some()
            || ctx
                .raw_config()
                .is_ok_and(|c| c.dictation.translation_target().is_some()))
    {
        ctx.note(if temporary {
            "No verifiable editor. Recognition only. Temporary dictation leaves no saved step to retry."
        } else {
            "No verifiable editor. Recognition only. Review any saved step with dictate recents retry."
        });
    }
    let call = Call::DictationStartGuarded { params, temporary };
    let method = call.method();
    let started: DictationStarted = match client.call(call) {
        Ok(reply) => from_value(reply)?,
        Err(CallError::Remote(error)) if error.is_missing_method(method) => {
            return Err(service(
                "helper_outdated",
                "Update and restart BroScribe Agent to verify dictation targets.",
            ));
        }
        Err(error) => return Err(call_error(error)),
    };
    let enter = Arc::new(AtomicBool::new(false));
    if duration.is_none() && std::io::stdin().is_terminal() {
        ctx.note("Preparing the microphone. Press Enter to finish or Ctrl+C to cancel.");
        let enter = enter.clone();
        std::thread::spawn(move || {
            let _ = std::io::stdin().read_line(&mut String::new());
            enter.store(true, Ordering::Release);
        });
    }
    let began = Instant::now();
    let finish_at = duration
        .filter(|&seconds| seconds < MAX_CAPTURE_SECONDS)
        .map(|seconds| began + Duration::from_secs(seconds));
    let finish_requested =
        |now| enter.load(Ordering::Acquire) || finish_at.is_some_and(|at| now >= at);
    // Finishing can wait for an outstanding warmup or partial, recognition,
    // and then translation or rewrite. Leave room for the IPC transitions.
    let processing_budget =
        WORKER_TIMEOUT + RECOGNITION_TIMEOUT + TRANSFORMS_TIMEOUT + Duration::from_secs(20);
    let mut deadline =
        began + Duration::from_secs(duration.unwrap_or(MAX_CAPTURE_SECONDS)) + processing_budget;
    let mut processing = false;
    let mut finish_sent = None;
    let mut finish_error = None;
    let mut input = None;
    let mut noted_device = false;
    loop {
        let now = Instant::now();
        if now >= deadline {
            return Err(service(
                "dictation_timeout",
                "Timed out waiting for dictation.",
            ));
        }
        if ctx.check_request_cancelled().is_err() {
            // Closing this client also cancels if the daemon is unreachable.
            let _ = client.call(Call::DictationCancel {
                dictation_id: started.dictation_id.clone(),
            });
            ctx.check_request_cancelled()?;
        }
        if !processing && finish_requested(now) {
            match client.call(Call::DictationFinish {
                check_speech: false,
                dictation_id: started.dictation_id.clone(),
            }) {
                Ok(_) => finish_sent = Some(now),
                // A meeting can preempt capture just before Finish. Drain the
                // private result, which may be the only copy of the text.
                Err(CallError::Remote(e)) if temporary && e.code == "dictation_not_owned" => {
                    deadline = Instant::now() + ANSWER_TIMEOUT;
                }
                // A failed Finish write can leave the result in the socket.
                // Allow one poll interval for all queued frames. Never retry.
                Err(error @ CallError::NotSent(_)) if temporary => {
                    finish_error = Some((error, Instant::now() + EVENT_POLL));
                }
                Err(error) => return Err(call_error(error)),
            }
            processing = true;
        }
        let read_until = finish_error
            .as_ref()
            .map_or(now + EVENT_POLL, |(_, until)| *until);
        let event = match client.next_dictation_before(read_until) {
            Ok(Some(event)) => event,
            _ if let Some((error, _)) = finish_error.take() => return Err(call_error(error)),
            Ok(None) => return Err(unavailable()),
            Err(error) if error.kind() == ErrorKind::TimedOut => continue,
            Err(error) => return Err(error.into()),
        };
        match event {
            DictationEvent::Level {
                dictation_id,
                input: evidence,
                ..
            } if dictation_id == started.dictation_id && !processing && input.is_none() => {
                // Enter or the deadline may have arrived during the blocking read.
                if finish_requested(Instant::now()) || ctx.check_request_cancelled().is_err() {
                    continue;
                }
                let Some(evidence) = evidence else {
                    if !ctx.json && !noted_device {
                        ctx.note("Listening.");
                        noted_device = true;
                    }
                    continue;
                };
                if !noted_device && !ctx.json {
                    if evidence.mic_fallback {
                        ctx.note("Selected microphone unavailable. Using the system default.");
                    }
                    if evidence.channel_fallback {
                        ctx.note("Selected microphone channel unavailable. Using the average.");
                    }
                    noted_device = true;
                }
                if let Some(ms) = evidence.first_signal_ms(triggered.elapsed()) {
                    if !ctx.json {
                        ctx.note("Microphone ready. Speak now.");
                    }
                    input = Some(serde_json::json!({
                        "first_signal_ms": ms,
                        "mic_fallback": evidence.mic_fallback,
                        "channel_fallback": evidence.channel_fallback,
                    }));
                }
            }
            DictationEvent::Completed {
                speech_detected: _,
                dictation_id,
                entry,
            } if dictation_id == started.dictation_id && !temporary => {
                if let Some(review) = &entry.rewrite_review {
                    ctx.note(format!("{} Compare the saved versions locally with broscribe dictate recents retry {}.", review.warning.message(), entry.id));
                    ctx.exit_code = Some(1);
                } else if let DictationDeliveryRecord::SavedOnly {
                    reason: Some(reason),
                } = &entry.outcome
                {
                    let reason = recovery_message(reason);
                    ctx.note(format!(
                        "Dictation incomplete. Recovered text was saved. {reason}"
                    ));
                    ctx.exit_code = Some(1);
                }
                return emit_text(ctx, &entry.text, value(&entry)?, input);
            }
            DictationEvent::TemporaryResult {
                dictation_id,
                result,
                incomplete_reason,
                rewrite_review,
            } if dictation_id == started.dictation_id && temporary => {
                let final_wait = finish_sent.map(|sent| sent.elapsed().as_millis() as u64);
                ctx.check_request_cancelled()?;
                let mut payload = value(&result)?;
                payload["temporary"] = Value::Bool(true);
                if let Some(ms) =
                    final_wait.filter(|_| incomplete_reason.is_none() && rewrite_review.is_none())
                {
                    payload["final_wait_ms"] = Value::from(ms);
                }
                payload["id"] = Value::String(dictation_id.into());
                if let Some(reason) = incomplete_reason {
                    ctx.note(format!(
                        "Dictation incomplete. Recovered text was not saved. {}",
                        recovery_message(&reason)
                    ));
                    ctx.exit_code = Some(1);
                    payload["incomplete_reason"] = Value::String(reason);
                }
                if let Some(review) = rewrite_review {
                    ctx.note(review.warning.message());
                    ctx.exit_code = Some(1);
                    payload["rewrite_review"] = value(&review)?;
                    if let Some(input) = input {
                        payload["input"] = input;
                    }
                    return ctx.emit(payload, |out| {
                        writeln!(
                            out,
                            "Before rewrite\n{}\n\nProposed text\n{}",
                            result.text, review.suggestion
                        )
                    });
                }
                return emit_text(ctx, &result.text, payload, input);
            }
            DictationEvent::Completed { dictation_id, .. }
            | DictationEvent::TemporaryResult { dictation_id, .. }
                if dictation_id == started.dictation_id =>
            {
                return Err(Error::Internal("Unexpected dictation result type.".into()));
            }
            DictationEvent::CheckTarget {
                dictation_id,
                attempt,
            } if dictation_id == started.dictation_id => {
                let allowed = pinned
                    .as_ref()
                    .is_some_and(|target| output.verify_dictation_target(target))
                    && ctx.check_request_cancelled().is_ok();
                let _ = client.call(Call::DictationTargetDecision {
                    dictation_id,
                    attempt,
                    allowed,
                });
            }
            DictationEvent::Processing { dictation_id } if dictation_id == started.dictation_id => {
                processing = true
            }
            DictationEvent::Preempted {
                dictation_id,
                reason,
            } if dictation_id == started.dictation_id => {
                return Err(service("dictation_preempted", &reason));
            }
            DictationEvent::Cancelled { dictation_id } if dictation_id == started.dictation_id => {
                return Err(service(
                    "dictation_cancelled",
                    "Dictation ended without a transcript.",
                ));
            }
            DictationEvent::Failed {
                dictation_id,
                code,
                message,
            } if dictation_id == started.dictation_id => {
                return Err(call_error(
                    broscribe_platform_native::ipc::CallError::Remote(
                        broscribe_ipc::IpcError::new(code, message),
                    ),
                ));
            }
            _ => {}
        }
    }
}

fn recovery_message(reason: &str) -> &str {
    if reason == broscribe_core::dictation::DICTATION_TARGET_BLOCKED {
        "Could not verify the original field. Automatic text processing stopped."
    } else {
        reason
    }
}

fn unavailable() -> Error {
    service("daemon_unavailable", "BroScribe Agent is not reachable.")
}

fn sanitize_mcp_status_error(error: CallError) -> Error {
    match error {
        CallError::Remote(remote) => {
            let code = call_error(CallError::Remote(remote)).code();
            service(code, "BroScribe Agent could not report dictation status.")
        }
        other => call_error(other),
    }
}

fn service(code: &'static str, message: &str) -> Error {
    Error::Service {
        code,
        message: message.into(),
    }
}

fn emit_text(
    ctx: &mut Ctx<'_>,
    text: &str,
    mut payload: Value,
    input: Option<Value>,
) -> Result<()> {
    if let Some(input) = input {
        payload["input"] = input;
    }
    ctx.emit(payload, |out| writeln!(out, "{text}"))
}

fn value(result: &impl serde::Serialize) -> Result<Value> {
    serde_json::to_value(result).map_err(|error| Error::Internal(error.to_string()))
}

fn from_value<T: serde::de::DeserializeOwned>(value: Value) -> Result<T> {
    serde_json::from_value(value).map_err(|_| Error::Internal("invalid dictation response".into()))
}

#[cfg(test)]
mod tests {
    use broscribe_ipc::IpcError;

    #[test]
    fn unload_accepts_only_old_agents_that_lack_the_method() {
        let unload_unsupported = |error: &IpcError| error.is_missing_method("dictation.unload");
        for error in [
            IpcError::new("unknown_method", "unsupported"),
            IpcError::new("unsupported_method", "unsupported"),
            IpcError::new(
                IpcError::INVALID_REQUEST,
                "unknown variant `dictation.unload`, expected a known method",
            ),
        ] {
            assert!(unload_unsupported(&error));
        }
        assert!(!unload_unsupported(&IpcError::new(
            IpcError::INVALID_REQUEST,
            "malformed request"
        )));
        assert!(!unload_unsupported(&IpcError::new(
            IpcError::BUSY,
            "worker is busy"
        )));
    }
}
