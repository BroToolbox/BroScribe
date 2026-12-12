//! The starting connection owns capture and receives the private result.

use std::io::{ErrorKind, IsTerminal};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use broscribe_core::dictation::{DictationEntry, DictationId};
use broscribe_core::{Error, Result};
use broscribe_ipc::Call;
use broscribe_ipc::dictation::{
    DictationEvent, DictationRecentsPage, DictationStart, DictationStarted, MAX_CAPTURE_SECONDS,
};
use broscribe_platform_native::ipc::{CallError, Client};
use serde_json::Value;

use crate::Ctx;
use crate::cli::{DictateCmd, DictateRecentsCmd};

use super::daemon::{call_error, connect};

pub(super) fn run(ctx: &mut Ctx<'_>, action: DictateCmd) -> Result<()> {
    let mut client = connect(ctx.data_dir(), Duration::from_secs(5))?.ok_or_else(unavailable)?;
    let (call, message) = match action {
        DictateCmd::Start {
            ai,
            translate,
            duration,
        } => {
            let entry = start(ctx, &mut client, ai, translate, duration)?;
            return ctx.emit(value(&entry)?, |out| writeln!(out, "{}", entry.text));
        }
        DictateCmd::Status => (Call::DictationStatus, None),
        DictateCmd::Warmup => (Call::DictationWarmup, None),
        DictateCmd::Unload => (Call::DictationUnload, Some("Dictation worker unloaded.")),
        DictateCmd::Recents {
            action: DictateRecentsCmd::List,
        } => {
            let mut entries = Vec::new();
            let mut before = None;
            loop {
                let page: DictationRecentsPage = from_value(
                    client
                        .call(Call::DictationRecentsList { before })
                        .map_err(call_error)?,
                )?;
                entries.extend(page.entries);
                before = page.next_before;
                if before.is_none() {
                    break;
                }
            }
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
        } => (
            Call::DictationRecentsDelete {
                id: DictationId::parse(&id)?,
            },
            None,
        ),
        DictateCmd::Recents {
            action: DictateRecentsCmd::Clear,
        } => (Call::DictationRecentsClear, None),
    };
    let response = client.call(call).map_err(call_error)?;
    ctx.emit(response.clone(), |out| match message {
        Some(message) => writeln!(out, "{message}"),
        None => super::write_value(out, &response, 0),
    })
}

/// Reap the current worker, tolerating agents that predate dictation.
pub(super) fn unload_for_model_change(data_dir: &std::path::Path) -> Result<()> {
    let Some(mut client) = connect(data_dir, Duration::from_secs(5))? else {
        return Ok(());
    };
    match client.call(Call::DictationUnload) {
        Ok(_) => Ok(()),
        Err(CallError::Remote(error)) if unload_unsupported(&error) => Ok(()),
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
    ctx: &Ctx<'_>,
    client: &mut Client,
    ai: bool,
    translate: Option<String>,
    duration: Option<u64>,
) -> Result<DictationEntry> {
    let started: DictationStarted = from_value(
        client
            .call(Call::DictationStart(DictationStart {
                ai_rewrite: ai,
                translate_to: translate,
                ..DictationStart::default()
            }))
            .map_err(call_error)?,
    )?;
    let enter = Arc::new(AtomicBool::new(false));
    if duration.is_none() && std::io::stdin().is_terminal() {
        eprintln!("Dictating. Press Enter to finish or Ctrl+C to cancel.");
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
    // Finishing can wait for an outstanding warmup or partial, recognition,
    // and then translation or rewrite. Leave room for the IPC transitions.
    let processing_budget = Duration::from_secs(120 + 180 + 180 + 20);
    let deadline =
        began + Duration::from_secs(duration.unwrap_or(MAX_CAPTURE_SECONDS)) + processing_budget;
    let mut processing = false;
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
        if !processing && (enter.load(Ordering::Acquire) || finish_at.is_some_and(|at| now >= at)) {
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
            DictationEvent::Completed {
                dictation_id,
                entry,
            } if dictation_id == started.dictation_id => return Ok(*entry),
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
