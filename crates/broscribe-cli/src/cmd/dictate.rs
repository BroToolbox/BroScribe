//! The starting connection owns capture and receives the private result.

use std::io::{ErrorKind, IsTerminal};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use broscribe_core::dictation::{
    DictationDeliveryRecord, DictationEntry, DictationId, DictationStore,
};
use broscribe_core::{Error, Result};
use broscribe_ipc::Call;
use broscribe_ipc::dictation::{
    DictationEvent, DictationMode, DictationStart, DictationStarted, DictationState,
    DictationStatus, DictationWorkerState, MAX_CAPTURE_SECONDS, RECOGNITION_TIMEOUT,
    TRANSFORMS_TIMEOUT, WORKER_TIMEOUT,
};
use broscribe_platform_native::ipc::{CallError, CancelToken, Client, Endpoint};
use serde_json::Value;

use crate::Ctx;
use crate::cli::{DictateCmd, DictateRecentsCmd};

use super::daemon::{call_error, connect};

pub(super) fn run(ctx: &mut Ctx<'_>, action: DictateCmd) -> Result<()> {
    let call = match action {
        DictateCmd::Start {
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
            let (entry, input) = start(ctx, &mut open(ctx)?, params, duration)?;
            if let DictationDeliveryRecord::SavedOnly {
                reason: Some(reason),
            } = &entry.outcome
            {
                ctx.note(format!(
                    "Dictation incomplete. Recovered text was saved. {reason}"
                ));
                ctx.exit_code = Some(1);
            }
            let mut result = value(&entry)?;
            if let Some(input) = input {
                result["input"] = input;
            }
            return ctx.emit(result, |out| writeln!(out, "{}", entry.text));
        }
        DictateCmd::Status => Call::DictationStatus,
        DictateCmd::Warmup => Call::DictationWarmup,
        DictateCmd::Unload => Call::DictationUnload,
        DictateCmd::Recents {
            action: DictateRecentsCmd::List,
        } => {
            // From the profile's files, as the app: it works without the agent.
            let entries = DictationStore::new(ctx.data_dir()).list()?;
            let reply =
                serde_json::to_value(&entries).map_err(|e| Error::Internal(e.to_string()))?;
            return ctx.emit(reply, |out| {
                for entry in entries {
                    writeln!(out, "{}\t{}", entry.id, entry.text)?;
                }
                Ok(())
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
        Err(CallError::Remote(error)) if unload_unsupported(&error) => Ok(None),
        Err(error) => Err(call_error(error)),
    }
}

fn unload_unsupported(error: &broscribe_ipc::IpcError) -> bool {
    matches!(error.code.as_str(), "unknown_method" | "unsupported_method")
        || (error.code == broscribe_ipc::IpcError::INVALID_REQUEST
            && error
                .message
                .starts_with("unknown variant `dictation.unload`"))
}

fn start(
    ctx: &mut Ctx<'_>,
    client: &mut Client,
    params: DictationStart,
    duration: Option<u64>,
) -> Result<(DictationEntry, Option<Value>)> {
    let triggered = Instant::now();
    let started: DictationStarted = from_value(
        client
            .call(Call::DictationStart(params))
            .map_err(call_error)?,
    )?;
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
    let deadline =
        began + Duration::from_secs(duration.unwrap_or(MAX_CAPTURE_SECONDS)) + processing_budget;
    let mut processing = false;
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
            client
                .call(Call::DictationFinish {
                    dictation_id: started.dictation_id.clone(),
                })
                .map_err(call_error)?;
            processing = true;
        }
        let event = match client.next_dictation_before(now + Duration::from_millis(100)) {
            Ok(Some(event)) => event,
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
                dictation_id,
                entry,
            } if dictation_id == started.dictation_id => return Ok((*entry, input)),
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

fn value(entry: &DictationEntry) -> Result<Value> {
    serde_json::to_value(entry).map_err(|error| Error::Internal(error.to_string()))
}

fn from_value<T: serde::de::DeserializeOwned>(value: Value) -> Result<T> {
    serde_json::from_value(value).map_err(|_| Error::Internal("invalid dictation response".into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use broscribe_ipc::IpcError;

    #[test]
    fn unload_accepts_only_old_agents_that_lack_the_method() {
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
