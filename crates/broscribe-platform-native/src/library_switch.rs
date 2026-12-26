//! Coordinated library switching shared by the CLI and desktop Settings.
//!
//! Acquires agent switch admission (or fences offline agent startup), checks
//! standalone queue leases, opens and validates the target folder, revalidates
//! the saved library under the config lock before writing, then stops and
//! restarts a previously running agent and verifies it opened the new root.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, Instant};

use broscribe_core::config::Config;
use broscribe_core::lock::{AppInstanceLock, DaemonStartupLock};
use broscribe_core::queue::Queue;
use broscribe_core::{Error, Library, Result};
use broscribe_ipc::{AgentPing, Call, IpcError};
use broscribe_platform::shell::HandoffRequest;
use broscribe_platform::{
    AgentInstanceProbe, AgentServiceStatus, Autostart, InstanceChannel, ProcessProbe,
    plain_verbatim,
};
use serde_json::Value;

use crate::ipc::{ANSWER_TIMEOUT, CallError, Client, Endpoint};

const POLL: Duration = Duration::from_millis(250);
const EXIT_POLL: Duration = Duration::from_millis(50);
const ACQUIRE_TIMEOUT: Duration = Duration::from_secs(10);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(30);

const PHASE_PRE_COMMIT: u8 = 0;
const PHASE_COMMITTING: u8 = 1;
const PHASE_CANCELLED: u8 = 2;
const PHASE_WITHDRAWN: u8 = 3;

/// Atomic gate making pre-commit cancellation or readiness withdrawal
/// mutually exclusive with committing `config.toml` and restarting the agent.
#[derive(Clone, Debug)]
pub struct SwitchPhaseGate(Arc<AtomicU8>);

impl Default for SwitchPhaseGate {
    fn default() -> Self {
        Self::new()
    }
}

impl SwitchPhaseGate {
    pub fn new() -> Self {
        Self(Arc::new(AtomicU8::new(PHASE_PRE_COMMIT)))
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn new_committing_for_test() -> Self {
        Self(Arc::new(AtomicU8::new(PHASE_COMMITTING)))
    }

    pub fn is_committing(&self) -> bool {
        self.0.load(Ordering::Acquire) == PHASE_COMMITTING
    }

    /// Cancels the switch if it has not yet entered commit. Returns `false`
    /// once commit has started.
    pub fn try_cancel(&self) -> bool {
        match self.0.compare_exchange(
            PHASE_PRE_COMMIT,
            PHASE_CANCELLED,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => true,
            Err(PHASE_CANCELLED) => true,
            Err(PHASE_WITHDRAWN) => self
                .0
                .compare_exchange(
                    PHASE_WITHDRAWN,
                    PHASE_CANCELLED,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok(),
            Err(_) => false,
        }
    }

    /// Withdraws the in-flight attempt before commit so the caller can return
    /// to `Waiting` while new local activity or drafts finish. Returns `false`
    /// once commit has started (or if already cancelled).
    pub fn try_withdraw(&self) -> bool {
        match self.0.compare_exchange(
            PHASE_PRE_COMMIT,
            PHASE_WITHDRAWN,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) | Err(PHASE_WITHDRAWN) => true,
            Err(_) => false,
        }
    }

    /// Claims the commit phase if still pre-commit. Returns `true` if this
    /// call transitioned `PRE_COMMIT -> COMMITTING`, or `false` if already
    /// cancelled, withdrawn, or committing.
    pub fn try_enter_commit(&self) -> bool {
        self.0
            .compare_exchange(
                PHASE_PRE_COMMIT,
                PHASE_COMMITTING,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    fn check_pre_commit(&self) -> std::result::Result<(), SwitchError> {
        match self.0.load(Ordering::Acquire) {
            PHASE_CANCELLED => Err(SwitchError::cancelled(Error::Service {
                code: "cancelled",
                message: "library switch cancelled".into(),
            })),
            PHASE_WITHDRAWN => Err(SwitchError::withdrawn(Error::LibraryBusy(
                "library switch paused while local work finishes".into(),
            ))),
            _ => Ok(()),
        }
    }

    fn enter_commit(&self) -> std::result::Result<(), SwitchError> {
        match self.0.compare_exchange(
            PHASE_PRE_COMMIT,
            PHASE_COMMITTING,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => Ok(()),
            Err(PHASE_CANCELLED) => Err(SwitchError::cancelled(Error::Service {
                code: "cancelled",
                message: "library switch cancelled".into(),
            })),
            Err(PHASE_WITHDRAWN) => Err(SwitchError::withdrawn(Error::LibraryBusy(
                "library switch paused while local work finishes".into(),
            ))),
            Err(_) => Ok(()),
        }
    }
}

/// Platform capabilities used to coordinate a library switch with the agent.
pub struct SwitchDeps<'a> {
    pub autostart: &'a dyn Autostart,
    pub agent_instance: &'a dyn AgentInstanceProbe,
    pub process: &'a dyn ProcessProbe,
}

/// Inputs for one coordinated library switch.
pub struct SwitchRequest<'a> {
    pub data_dir: &'a Path,
    /// Resolved configured library folder before the switch.
    pub old_library: &'a Path,
    /// Saved `config.library` value expected under the config lock at commit.
    pub expected_saved_library: Option<&'a Path>,
    /// Chosen destination library folder.
    pub target: &'a Path,
    /// Total wait budget across admission, shutdown, restart and verification.
    pub timeout: Duration,
    /// When `Some`, also acquires the app instance lock or polls the running
    /// app's switch-readiness handoff (CLI path). The initiating UI passes
    /// `None` so it never waits on its own handoff.
    pub coordinate_app: Option<&'a dyn InstanceChannel>,
    /// Optional atomic phase gate shared with the UI to fence pre-commit
    /// cancel/withdrawal against commit entry.
    pub phase_gate: Option<SwitchPhaseGate>,
    /// Optional UI readiness handshake run right before acquiring the config
    /// lock (never under the lock). Returning `false` withdraws pre-commit so
    /// unobserved window-local drafts (Meeting Notes, People) cannot race the
    /// poll interval.
    pub confirm_ready_before_commit: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
}

/// Result of a completed library switch (before any UI relaunch/handoff).
#[derive(Debug)]
pub struct SwitchOutcome {
    pub library_folder: PathBuf,
    pub config: Config,
    pub agent_switched: bool,
    pub had_app: bool,
}

/// Classification of a library-switch failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwitchErrorKind {
    /// Pre-commit busy/admission timeout (agent busy, queued/deferred jobs,
    /// standalone job lease, startup lock busy, or acquisition timeout).
    RetryableBusy,
    /// Cancelled before commit; `config.toml` is unchanged.
    Cancelled,
    /// Withdrawn before commit because local UI readiness became busy.
    Withdrawn,
    /// Non-retryable pre-commit refusal (e.g., saved library changed,
    /// mismatched agent root, agent not installed, invalid folder).
    Refused,
    /// `config.toml` was published (including a post-rename `sync_dir` error)
    /// or a post-commit agent stop/start/verification step failed.
    PartialAfterCommit,
}

/// Failure during a library switch, distinguishing partial outcomes where
/// `config.toml` already points to the new library.
#[derive(Debug)]
pub struct SwitchError {
    pub error: Error,
    pub config_saved: bool,
    pub kind: SwitchErrorKind,
}

impl SwitchError {
    pub fn retryable_busy(error: Error) -> Self {
        Self {
            error,
            config_saved: false,
            kind: SwitchErrorKind::RetryableBusy,
        }
    }

    pub fn cancelled(error: Error) -> Self {
        Self {
            error,
            config_saved: false,
            kind: SwitchErrorKind::Cancelled,
        }
    }

    pub fn withdrawn(error: Error) -> Self {
        Self {
            error,
            config_saved: false,
            kind: SwitchErrorKind::Withdrawn,
        }
    }

    pub fn refused(error: Error) -> Self {
        Self {
            error,
            config_saved: false,
            kind: SwitchErrorKind::Refused,
        }
    }

    pub fn after_commit(error: Error) -> Self {
        Self {
            error,
            config_saved: true,
            kind: SwitchErrorKind::PartialAfterCommit,
        }
    }
}

fn check_external_cancel(
    check_cancelled: &mut dyn FnMut() -> Result<()>,
) -> std::result::Result<(), SwitchError> {
    check_cancelled().map_err(|err| {
        if err.code() == "cancelled" {
            SwitchError::cancelled(err)
        } else {
            SwitchError::refused(err)
        }
    })
}

/// Coordinates a library switch with the running (or absent) recording agent
/// and optional external app handoff, commits `config.library`, and restarts
/// and verifies any previously running agent on the new root.
pub fn switch_library(
    request: SwitchRequest<'_>,
    deps: SwitchDeps<'_>,
    check_cancelled: &mut dyn FnMut() -> Result<()>,
    open_target: &mut dyn FnMut(&Path) -> Result<Library>,
) -> std::result::Result<SwitchOutcome, SwitchError> {
    let data = request.data_dir;
    let old = request.old_library;
    let gate = request.phase_gate.unwrap_or_default();
    let deadline = Instant::now() + request.timeout;
    let remaining = || deadline.saturating_duration_since(Instant::now());
    let wait_error = || {
        Error::LibraryBusy(
            "the app or BroScribe Agent did not become idle before the switch timeout".into(),
        )
    };

    let (held, held_pid, app_lock, startup, had_app) = loop {
        gate.check_pre_commit()?;
        check_external_cancel(check_cancelled)?;
        let budget = remaining();
        if budget.is_zero() {
            return Err(SwitchError::retryable_busy(wait_error()));
        }
        let (app_lock, had_app) = if let Some(channel) = request.coordinate_app {
            let app_lock = AppInstanceLock::try_acquire(data).map_err(SwitchError::refused)?;
            if app_lock.is_none() {
                match channel
                    .request(
                        HandoffRequest::LibrarySwitchStatus,
                        budget.min(Duration::from_secs(2)),
                    )
                    .map_err(SwitchError::refused)?
                    .as_str()
                {
                    "ready" => {}
                    "busy" => {
                        std::thread::sleep(POLL.min(remaining()));
                        continue;
                    }
                    _ => {
                        return Err(SwitchError::refused(Error::Unsupported(
                            "the running app does not support library switching from the CLI"
                                .into(),
                        )));
                    }
                }
            }
            let had_app = app_lock.is_none();
            (app_lock, had_app)
        } else {
            (None, false)
        };

        let mut held = match connect_daemon(data, remaining().min(Duration::from_secs(2))) {
            Ok(client) => client,
            Err(err) if is_retryable_io(&err) => {
                if remaining().is_zero() {
                    return Err(SwitchError::retryable_busy(wait_error()));
                }
                std::thread::sleep(POLL.min(remaining()));
                continue;
            }
            Err(err) => return Err(SwitchError::refused(err)),
        };
        let mut held_pid = None;
        let mut startup = None;
        if let Some(client) = &mut held {
            let state = match client.call(Call::Status) {
                Ok(state) => state,
                Err(err) if is_retryable_call_timeout(&err) => {
                    drop(held);
                    if remaining().is_zero() {
                        return Err(SwitchError::retryable_busy(wait_error()));
                    }
                    std::thread::sleep(POLL.min(remaining()));
                    continue;
                }
                Err(err) => return Err(SwitchError::refused(call_error(err))),
            };
            let busy = library_switch_busy(&state);
            let service = deps
                .autostart
                .agent_status()
                .map_err(SwitchError::refused)?;
            if busy || service == AgentServiceStatus::NotInstalled {
                if !busy {
                    return Err(SwitchError::refused(Error::Unsupported(
                        "install BroScribe Agent before switching a manually launched BroScribe Agent"
                            .into(),
                    )));
                }
                std::thread::sleep(POLL.min(remaining()));
                continue;
            }
            let agent_library = state["library"].as_str().ok_or_else(|| {
                SwitchError::refused(Error::Internal(
                    "BroScribe Agent did not report its library".into(),
                ))
            })?;
            let agent_root = Path::new(agent_library)
                .canonicalize()
                .map_err(|e| SwitchError::refused(Error::io_at(Path::new(agent_library), e)))?;
            let expected_root = old
                .canonicalize()
                .map_err(|e| SwitchError::refused(Error::io_at(old, e)))?;
            if agent_root != expected_root {
                return Err(SwitchError::refused(Error::InvalidInput(
                    "the running BroScribe Agent uses a different library than this profile".into(),
                )));
            }
            let acquire_budget = remaining();
            if acquire_budget.is_zero() {
                return Err(SwitchError::retryable_busy(wait_error()));
            }
            // Acquisition may wait for the 5 s library lock and dictation teardown.
            client.set_timeout(acquire_budget.min(ACQUIRE_TIMEOUT));
            match client.call(Call::LibrarySwitchAcquire) {
                Ok(_) => {}
                Err(CallError::Remote(e))
                    if matches!(
                        e.code.as_str(),
                        IpcError::RECORDING_ACTIVE
                            | IpcError::BUSY
                            | IpcError::INSTALLING
                            | "dictation_busy"
                    ) =>
                {
                    drop(held);
                    std::thread::sleep(POLL.min(remaining()));
                    continue;
                }
                Err(CallError::NotSent(e))
                    if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) =>
                {
                    // Dropping the connection releases any connection-bound lease.
                    drop(held);
                    if remaining().is_zero() {
                        return Err(SwitchError::retryable_busy(wait_error()));
                    }
                    std::thread::sleep(POLL.min(remaining()));
                    continue;
                }
                Err(CallError::Uncertain { .. }) => {
                    drop(held);
                    if remaining().is_zero() {
                        return Err(SwitchError::retryable_busy(wait_error()));
                    }
                    std::thread::sleep(POLL.min(remaining()));
                    continue;
                }
                Err(e) => return Err(SwitchError::refused(call_error(e))),
            }
            let status_budget = remaining();
            if status_budget.is_zero() {
                return Err(SwitchError::retryable_busy(wait_error()));
            }
            client.set_timeout(status_budget.min(ANSWER_TIMEOUT));
            let after = match client.call(Call::Status) {
                Ok(after) => after,
                Err(err) if is_retryable_call_timeout(&err) => {
                    drop(held);
                    if remaining().is_zero() {
                        return Err(SwitchError::retryable_busy(wait_error()));
                    }
                    std::thread::sleep(POLL.min(remaining()));
                    continue;
                }
                Err(err) => return Err(SwitchError::refused(call_error(err))),
            };
            if jobs_busy(&after) {
                drop(held);
                std::thread::sleep(POLL.min(remaining()));
                continue;
            }
            let ping_budget = remaining();
            if ping_budget.is_zero() {
                return Err(SwitchError::retryable_busy(wait_error()));
            }
            client.set_timeout(ping_budget.min(ANSWER_TIMEOUT));
            held_pid = Some(match client.call(Call::Ping) {
                Ok(value) => {
                    AgentPing::from_value(value)
                        .map_err(IpcError::into_core)
                        .map_err(SwitchError::refused)?
                        .pid
                }
                Err(err) if is_retryable_call_timeout(&err) => {
                    drop(held);
                    if remaining().is_zero() {
                        return Err(SwitchError::retryable_busy(wait_error()));
                    }
                    std::thread::sleep(POLL.min(remaining()));
                    continue;
                }
                Err(err) => return Err(SwitchError::refused(call_error(err))),
            });
        } else {
            startup = Some(loop {
                gate.check_pre_commit()?;
                check_external_cancel(check_cancelled)?;
                if remaining().is_zero() {
                    return Err(SwitchError::retryable_busy(Error::Service {
                        code: IpcError::BUSY,
                        message: "timed out waiting for the profile's BroScribe Agent startup lock"
                            .into(),
                    }));
                }
                if let Some(guard) =
                    DaemonStartupLock::try_acquire(data).map_err(SwitchError::refused)?
                {
                    break guard;
                }
                std::thread::sleep(POLL.min(remaining()));
            });
            if deps
                .agent_instance
                .is_held(data)
                .map_err(|e| Error::io("checking the BroScribe Agent instance lock", e))
                .map_err(SwitchError::refused)?
            {
                return Err(SwitchError::refused(Error::Service {
                    code: "agent_unreachable",
                    message: "a BroScribe Agent holds this profile's instance lock without a reachable endpoint; the library folder was not changed".into(),
                }));
            }
        }
        // Also include jobs leased by a standalone worker.
        if let Some(queue) = Queue::open_existing(old).map_err(SwitchError::refused)?
            && queue
                .snapshot()
                .map_err(SwitchError::refused)?
                .jobs
                .iter()
                .any(|job| queue.is_held(job, deps.process))
        {
            drop(held);
            drop(startup);
            std::thread::sleep(POLL.min(remaining()));
            continue;
        }
        break (held, held_pid, app_lock, startup, had_app);
    };

    gate.check_pre_commit()?;
    check_external_cancel(check_cancelled)?;
    if remaining().is_zero() {
        return Err(SwitchError::retryable_busy(wait_error()));
    }
    let new = open_target(request.target).map_err(SwitchError::refused)?;
    let new_path = new
        .root()
        .canonicalize()
        .map_err(|e| Error::io_at(new.root(), e))
        .map_err(SwitchError::refused)?;
    let saved_path = plain_verbatim(&new_path);

    gate.check_pre_commit()?;
    check_external_cancel(check_cancelled)?;
    if remaining().is_zero() {
        return Err(SwitchError::retryable_busy(wait_error()));
    }
    if let Some(confirm_ready) = &request.confirm_ready_before_commit
        && !confirm_ready()
    {
        gate.check_pre_commit()?;
        let _ = gate.try_withdraw();
        return Err(SwitchError::withdrawn(Error::LibraryBusy(
            "library switch paused while local work finishes".into(),
        )));
    }
    gate.check_pre_commit()?;
    check_external_cancel(check_cancelled)?;
    if remaining().is_zero() {
        return Err(SwitchError::retryable_busy(wait_error()));
    }

    let mut gate_error = None;
    let update_result = Config::update_tracked(data, |fresh| {
        check_cancelled()?;
        if fresh.library.as_deref() != request.expected_saved_library {
            return Err(Error::LibraryBusy(
                "the saved library changed while waiting".into(),
            ));
        }
        if remaining().is_zero() {
            gate_error = Some(SwitchError::retryable_busy(wait_error()));
            return Err(Error::Service {
                code: "cancelled",
                message: "library switch timed out before commit".into(),
            });
        }
        if let Err(err) = gate.enter_commit() {
            gate_error = Some(err);
            return Err(Error::Service {
                code: "cancelled",
                message: "library switch cancelled".into(),
            });
        }
        fresh.library = Some(saved_path.clone());
        Ok(())
    });
    let (saved_config, sync_err) = match update_result {
        Ok((cfg, (), sync_err)) => (cfg, sync_err),
        Err(err) => {
            if let Some(gate_err) = gate_error {
                return Err(gate_err);
            }
            if err.code() == "cancelled" {
                return Err(SwitchError::cancelled(err));
            }
            return Err(SwitchError::refused(err));
        }
    };
    drop(startup);
    drop(app_lock);
    if let Some(sync_err) = sync_err {
        return Err(SwitchError::after_commit(sync_err));
    }

    let had_agent = held.is_some();
    if let Some(mut client) = held {
        let pid = held_pid.expect("pid captured before commit");
        let shutdown_budget = remaining();
        if shutdown_budget.is_zero() {
            return Err(SwitchError::after_commit(Error::LibraryBusy(
                "library saved, but the previous BroScribe Agent did not stop before the timeout"
                    .into(),
            )));
        }
        client.set_timeout(shutdown_budget.min(SHUTDOWN_TIMEOUT));
        client
            .call(Call::Shutdown)
            .map_err(call_error)
            .map_err(SwitchError::after_commit)?;
        drop(client);
        if !wait_exit(deps.process, pid, remaining()) {
            return Err(SwitchError::after_commit(Error::LibraryBusy(
                "library saved, but the previous BroScribe Agent did not stop before the timeout"
                    .into(),
            )));
        }
        let probe_budget = remaining();
        if probe_budget.is_zero() {
            return Err(SwitchError::after_commit(Error::LibraryBusy(
                "library saved, but BroScribe Agent did not open it before the timeout".into(),
            )));
        }
        if connect_daemon(data, probe_budget.min(Duration::from_secs(1)))
            .map_err(SwitchError::after_commit)?
            .is_none()
        {
            deps.autostart.start().map_err(SwitchError::after_commit)?;
        }
        loop {
            let status_budget = remaining();
            if status_budget.is_zero() {
                return Err(SwitchError::after_commit(Error::LibraryBusy(
                    "library saved, but BroScribe Agent did not open it before the timeout".into(),
                )));
            }
            if optional_status(data, status_budget.min(ANSWER_TIMEOUT))
                .map_err(SwitchError::after_commit)?
                .and_then(|state| state["library"].as_str().map(PathBuf::from))
                .and_then(|path| path.canonicalize().ok())
                .is_some_and(|path| path == new_path)
            {
                break;
            }
            let sleep_budget = remaining();
            if sleep_budget.is_zero() {
                return Err(SwitchError::after_commit(Error::LibraryBusy(
                    "library saved, but BroScribe Agent did not open it before the timeout".into(),
                )));
            }
            std::thread::sleep(POLL.min(sleep_budget));
        }
    }

    Ok(SwitchOutcome {
        library_folder: saved_path,
        config: saved_config.into_effective(data),
        agent_switched: had_agent,
        had_app,
    })
}

fn is_retryable_io(err: &Error) -> bool {
    matches!(
        err,
        Error::Io { source, .. }
            if matches!(source.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock)
    )
}

fn is_retryable_call_timeout(err: &CallError) -> bool {
    matches!(
        err,
        CallError::NotSent(io)
            if matches!(io.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock)
    ) || matches!(err, CallError::Uncertain { .. })
}

fn connect_daemon(data_dir: &Path, timeout: Duration) -> Result<Option<Client>> {
    Client::connect_daemon(&Endpoint::new(data_dir), timeout)
        .map_err(|e| Error::io("connecting to daemon", e))
}

fn optional_status(data_dir: &Path, timeout: Duration) -> Result<Option<Value>> {
    if timeout.is_zero() {
        return Ok(None);
    }
    let Some(mut client) = connect_daemon(data_dir, timeout)? else {
        return Ok(None);
    };
    match client.call(Call::Status) {
        Ok(value) => Ok(Some(value)),
        Err(CallError::NotSent(_)) => Ok(None),
        Err(error) => Err(call_error(error)),
    }
}

fn wait_exit(probe: &dyn ProcessProbe, pid: u32, wait: Duration) -> bool {
    let deadline = Instant::now() + wait;
    while probe.is_alive(pid) {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(EXIT_POLL);
    }
    true
}

fn jobs_busy(state: &Value) -> bool {
    !state["jobs"]["running"].is_null()
        || state["jobs"]["waiting"]
            .as_u64()
            .is_some_and(|waiting| waiting > 0)
        || state["jobs"]["deferred"]
            .as_u64()
            .is_some_and(|deferred| deferred > 0)
}

fn active_install_hold(state: &Value) -> bool {
    let install = &state["install"];
    if install.is_null() {
        return false;
    }
    // A damaged install-admission record is reported with `fence: 0`; let it
    // proceed to `LibrarySwitchAcquire` so the agent returns
    // `update_admission_damaged` instead of polling as temporarily busy.
    install["fence"].as_u64() != Some(0)
}

fn library_switch_busy(state: &Value) -> bool {
    !state["recording"].is_null() || active_install_hold(state) || jobs_busy(state)
}

fn call_error(error: CallError) -> Error {
    match error {
        CallError::Remote(remote) => match remote.code.as_str() {
            IpcError::UNSUPPORTED_VERSION => Error::Service {
                code: "helper_outdated",
                message: format!(
                    "BroScribe Agent speaks an older protocol; update and restart it ({})",
                    remote.message
                ),
            },
            IpcError::SHUTTING_DOWN => Error::Service {
                code: IpcError::SHUTTING_DOWN,
                message: remote.message,
            },
            IpcError::BUSY => Error::Service {
                code: IpcError::BUSY,
                message: remote.message,
            },
            IpcError::IN_PROGRESS => Error::Service {
                code: IpcError::IN_PROGRESS,
                message: remote.message,
            },
            IpcError::RECORDING_ACTIVE => Error::Service {
                code: IpcError::RECORDING_ACTIVE,
                message: remote.message,
            },
            IpcError::INSTALLING => Error::Service {
                code: IpcError::INSTALLING,
                message: remote.message,
            },
            IpcError::ADMISSION_LOST => Error::Service {
                code: IpcError::ADMISSION_LOST,
                message: remote.message,
            },
            IpcError::ADMISSION_DAMAGED => Error::Service {
                code: IpcError::ADMISSION_DAMAGED,
                message: remote.message,
            },
            _ => remote.into_core(),
        },
        other => Error::Internal(other.to_string()),
    }
}

#[cfg(any(test, feature = "test-support"))]
pub mod test_support {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use broscribe_ipc::{AgentPing, Call, IpcError, Request, Response};
    use serde_json::json;

    use crate::ipc::Listener;

    /// Spawns a local IPC fake agent serving `Ping`, `Status`,
    /// `LibrarySwitchAcquire` and `Shutdown` on `data_dir`'s daemon endpoint.
    pub fn spawn_fake_switch_agent(
        data_dir: PathBuf,
        library: PathBuf,
        pid: u32,
        busy_once: bool,
        calls: Arc<Mutex<Vec<String>>>,
        alive: Arc<AtomicBool>,
    ) -> std::thread::JoinHandle<()> {
        spawn_fake_switch_agent_with_busy(
            data_dir,
            library,
            pid,
            Arc::new(AtomicUsize::new(usize::from(busy_once))),
            calls,
            alive,
        )
    }

    /// Controls for [`spawn_fake_switch_agent_controlled`].
    #[derive(Clone, Default)]
    pub struct FakeSwitchAgentControls {
        /// Number of `LibrarySwitchAcquire` calls that return `BUSY` before succeeding.
        pub remaining_busy: Arc<AtomicUsize>,
        /// When `true`, `Status` reports a durable external installer hold and
        /// `LibrarySwitchAcquire` returns `update_installing`.
        pub external_install: Arc<AtomicBool>,
        /// Optional `(acquired, release)` pair: sets `acquired = true` inside
        /// a granted `LibrarySwitchAcquire` and waits for `release == true`
        /// before sending the grant reply (mirroring real daemon state timing).
        pub hold_after_acquire: Option<(Arc<AtomicBool>, Arc<AtomicBool>)>,
    }

    /// Like [`spawn_fake_switch_agent`], with a shared atomic counter of how
    /// many `LibrarySwitchAcquire` calls return `BUSY` before succeeding.
    pub fn spawn_fake_switch_agent_with_busy(
        data_dir: PathBuf,
        library: PathBuf,
        pid: u32,
        remaining_busy: Arc<AtomicUsize>,
        calls: Arc<Mutex<Vec<String>>>,
        alive: Arc<AtomicBool>,
    ) -> std::thread::JoinHandle<()> {
        spawn_fake_switch_agent_controlled(
            data_dir,
            library,
            pid,
            FakeSwitchAgentControls {
                remaining_busy,
                ..Default::default()
            },
            calls,
            alive,
        )
    }

    /// Spawns a local IPC fake agent with configurable busy/install/acquire
    /// hold controls for deterministic UI and switch-lifecycle tests.
    pub fn spawn_fake_switch_agent_controlled(
        data_dir: PathBuf,
        library: PathBuf,
        pid: u32,
        controls: FakeSwitchAgentControls,
        calls: Arc<Mutex<Vec<String>>>,
        alive: Arc<AtomicBool>,
    ) -> std::thread::JoinHandle<()> {
        let ready = Arc::new(AtomicBool::new(false));
        let ready_bg = Arc::clone(&ready);
        let handle = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let mut listener = Listener::bind(&data_dir).unwrap();
                ready_bg.store(true, Ordering::Release);
                let stopping = Arc::new(AtomicBool::new(false));
                loop {
                    if stopping.load(Ordering::Acquire) {
                        break;
                    }
                    let conn =
                        match tokio::time::timeout(Duration::from_millis(20), listener.accept())
                            .await
                        {
                            Ok(Ok(conn)) => conn,
                            Ok(Err(_)) => break,
                            Err(_) => continue,
                        };
                    let lib = library.clone();
                    let calls = Arc::clone(&calls);
                    let controls = controls.clone();
                    let stopping = Arc::clone(&stopping);
                    tokio::spawn(async move {
                        let (mut reader, mut writer) = conn.into_split();
                        while let Ok(Some(line)) = reader.read_line().await {
                            let req = Request::parse(&line).unwrap();
                            let method = req.call.method().to_owned();
                            calls.lock().unwrap().push(method);
                            let resp = match req.call {
                                Call::Ping => {
                                    let mut ping = AgentPing::normal(None, false);
                                    ping.pid = pid;
                                    Response::ok(req.id, serde_json::to_value(ping).unwrap())
                                }
                                Call::Status => {
                                    let install =
                                        if controls.external_install.load(Ordering::Acquire) {
                                            json!({ "fence": 9, "durable": true })
                                        } else {
                                            serde_json::Value::Null
                                        };
                                    Response::ok(
                                        req.id,
                                        json!({
                                            "library": lib,
                                            "recording": null,
                                            "install": install,
                                            "jobs": { "running": null, "waiting": 0, "deferred": 0 }
                                        }),
                                    )
                                }
                                Call::LibrarySwitchAcquire => {
                                    if controls.external_install.load(Ordering::Acquire) {
                                        Response::err(
                                            req.id,
                                            IpcError::new(
                                                IpcError::INSTALLING,
                                                "update installing".to_owned(),
                                            ),
                                        )
                                    } else if controls
                                        .remaining_busy
                                        .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                                            n.checked_sub(1)
                                        })
                                        .is_ok()
                                    {
                                        Response::err(
                                            req.id,
                                            IpcError::new(IpcError::BUSY, "busy once".to_owned()),
                                        )
                                    } else {
                                        if let Some((acquired, release)) =
                                            &controls.hold_after_acquire
                                        {
                                            acquired.store(true, Ordering::Release);
                                            let deadline = Instant::now() + Duration::from_secs(15);
                                            while !release.load(Ordering::Acquire)
                                                && Instant::now() < deadline
                                            {
                                                tokio::time::sleep(Duration::from_millis(5)).await;
                                            }
                                        }
                                        Response::ok(req.id, json!({ "fence": 1 }))
                                    }
                                }
                                Call::Shutdown => {
                                    let _ = writer
                                        .write_line(
                                            Response::ok(req.id, json!({})).to_line().unwrap(),
                                        )
                                        .await;
                                    stopping.store(true, Ordering::Release);
                                    return;
                                }
                                other => Response::err(
                                    req.id,
                                    IpcError::new(
                                        IpcError::INVALID_REQUEST,
                                        format!("unexpected call {}", other.method()),
                                    ),
                                ),
                            };
                            if writer.write_line(resp.to_line().unwrap()).await.is_err() {
                                return;
                            }
                        }
                    });
                }
                drop(listener);
                alive.store(false, Ordering::Release);
            });
        });
        let deadline = Instant::now() + Duration::from_secs(15);
        while !ready.load(Ordering::Acquire) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(ready.load(Ordering::Acquire), "fake agent started");
        handle
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::spawn_fake_switch_agent;
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    use broscribe_platform::fakes::{FakeAgentInstanceProbe, FakeAutostart, FakeProcessProbe};

    struct ScriptedAutostart {
        status: AgentServiceStatus,
        on_start: Arc<dyn Fn() -> Result<()> + Send + Sync>,
    }

    impl Autostart for ScriptedAutostart {
        fn is_enabled(&self) -> Result<bool> {
            Ok(self.status != AgentServiceStatus::NotInstalled)
        }
        fn set_enabled(&self, _enabled: bool) -> Result<()> {
            Ok(())
        }
        fn agent_status(&self) -> Result<AgentServiceStatus> {
            Ok(self.status)
        }
        fn start(&self) -> Result<()> {
            (self.on_start)()
        }
    }

    struct AtomicProbe {
        pid: u32,
        alive: Arc<AtomicBool>,
    }

    impl ProcessProbe for AtomicProbe {
        fn current_pid(&self) -> u32 {
            1
        }
        fn is_alive(&self, pid: u32) -> bool {
            pid == self.pid && self.alive.load(Ordering::Acquire)
        }
    }

    #[test]
    fn running_agent_acquires_restarts_and_verifies_new_root() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let old = Library::open(dir.path().join("lib-a")).unwrap();
        let new_dir = dir.path().join("lib-b");
        std::fs::create_dir_all(&new_dir).unwrap();
        Config::update(&data, |c| {
            c.library = Some(old.root().to_path_buf());
            Ok(())
        })
        .unwrap();

        let calls = Arc::new(Mutex::new(Vec::new()));
        let alive_old = Arc::new(AtomicBool::new(true));
        let old_agent = spawn_fake_switch_agent(
            data.clone(),
            old.root().to_path_buf(),
            42_001,
            true,
            Arc::clone(&calls),
            Arc::clone(&alive_old),
        );

        let restarted_handle: Arc<Mutex<Option<std::thread::JoinHandle<()>>>> =
            Arc::new(Mutex::new(None));
        let alive_new = Arc::new(AtomicBool::new(true));
        let autostart = ScriptedAutostart {
            status: AgentServiceStatus::Running,
            on_start: Arc::new({
                let data = data.clone();
                let calls = Arc::clone(&calls);
                let alive_new = Arc::clone(&alive_new);
                let restarted_handle = Arc::clone(&restarted_handle);
                move || {
                    let saved = Config::load(&data)?.library.unwrap();
                    let handle = spawn_fake_switch_agent(
                        data.clone(),
                        saved,
                        42_002,
                        false,
                        Arc::clone(&calls),
                        Arc::clone(&alive_new),
                    );
                    *restarted_handle.lock().unwrap() = Some(handle);
                    Ok(())
                }
            }),
        };
        let instance = FakeAgentInstanceProbe::default();
        let process = AtomicProbe {
            pid: 42_001,
            alive: Arc::clone(&alive_old),
        };

        let outcome = switch_library(
            SwitchRequest {
                data_dir: &data,
                old_library: old.root(),
                expected_saved_library: Some(old.root()),
                target: &new_dir,
                timeout: Duration::from_secs(15),
                coordinate_app: None,
                phase_gate: None,
                confirm_ready_before_commit: None,
            },
            SwitchDeps {
                autostart: &autostart,
                agent_instance: &instance,
                process: &process,
            },
            &mut || Ok(()),
            &mut |p| Library::open(p),
        )
        .unwrap();

        let expected_saved = plain_verbatim(&new_dir.canonicalize().unwrap());
        assert!(outcome.agent_switched);
        assert_eq!(outcome.library_folder, expected_saved);
        assert_eq!(Config::load(&data).unwrap().library, Some(expected_saved));
        let seen = calls.lock().unwrap().clone();
        assert!(seen.iter().any(|m| m == "library.switch_acquire"));
        assert!(seen.iter().any(|m| m == "daemon.stop"));

        // Shut down the restarted fake agent cleanly.
        if let Some(mut client) = connect_daemon(&data, Duration::from_secs(1)).unwrap() {
            let _ = client.call(Call::Shutdown);
        }
        old_agent.join().unwrap();
        if let Some(h) = restarted_handle.lock().unwrap().take() {
            h.join().unwrap();
        }
    }

    #[test]
    fn partial_failure_reports_config_saved_when_agent_does_not_restart() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let old = Library::open(dir.path().join("lib-a")).unwrap();
        let new_dir = dir.path().join("lib-b");
        std::fs::create_dir_all(&new_dir).unwrap();
        Config::update(&data, |c| {
            c.library = Some(old.root().to_path_buf());
            Ok(())
        })
        .unwrap();

        let calls = Arc::new(Mutex::new(Vec::new()));
        let alive_old = Arc::new(AtomicBool::new(true));
        let old_agent = spawn_fake_switch_agent(
            data.clone(),
            old.root().to_path_buf(),
            43_001,
            false,
            Arc::clone(&calls),
            Arc::clone(&alive_old),
        );
        let autostart = ScriptedAutostart {
            status: AgentServiceStatus::Running,
            on_start: Arc::new(|| Err(Error::Internal("synthetic start failure".into()))),
        };
        let instance = FakeAgentInstanceProbe::default();
        let process = AtomicProbe {
            pid: 43_001,
            alive: Arc::clone(&alive_old),
        };

        let err = switch_library(
            SwitchRequest {
                data_dir: &data,
                old_library: old.root(),
                expected_saved_library: Some(old.root()),
                target: &new_dir,
                timeout: Duration::from_secs(15),
                coordinate_app: None,
                phase_gate: None,
                confirm_ready_before_commit: None,
            },
            SwitchDeps {
                autostart: &autostart,
                agent_instance: &instance,
                process: &process,
            },
            &mut || Ok(()),
            &mut |p| Library::open(p),
        )
        .unwrap_err();

        assert!(err.config_saved);
        assert_eq!(err.kind, SwitchErrorKind::PartialAfterCommit);
        assert_eq!(
            Config::load(&data).unwrap().library,
            Some(plain_verbatim(&new_dir.canonicalize().unwrap()))
        );
        old_agent.join().unwrap();
    }

    #[test]
    fn cancel_mid_wait_leaves_saved_library_unchanged_and_never_stops_agent() {
        use super::test_support::spawn_fake_switch_agent_with_busy;
        use std::sync::atomic::AtomicUsize;

        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let old = Library::open(dir.path().join("lib-a")).unwrap();
        let new_dir = dir.path().join("lib-b");
        std::fs::create_dir_all(&new_dir).unwrap();
        Config::update(&data, |c| {
            c.library = Some(old.root().to_path_buf());
            Ok(())
        })
        .unwrap();

        let calls = Arc::new(Mutex::new(Vec::new()));
        let alive = Arc::new(AtomicBool::new(true));
        let busy = Arc::new(AtomicUsize::new(usize::MAX));
        let agent = spawn_fake_switch_agent_with_busy(
            data.clone(),
            old.root().to_path_buf(),
            44_001,
            Arc::clone(&busy),
            Arc::clone(&calls),
            Arc::clone(&alive),
        );

        let gate = SwitchPhaseGate::new();
        let cancel_gate = gate.clone();
        let calls_watch = Arc::clone(&calls);
        let canceller = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                if calls_watch
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|m| m == "library.switch_acquire")
                {
                    assert!(cancel_gate.try_cancel());
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        });

        let autostart = ScriptedAutostart {
            status: AgentServiceStatus::Running,
            on_start: Arc::new(|| Ok(())),
        };
        let instance = FakeAgentInstanceProbe::default();
        let process = AtomicProbe {
            pid: 44_001,
            alive: Arc::clone(&alive),
        };
        let err = switch_library(
            SwitchRequest {
                data_dir: &data,
                old_library: old.root(),
                expected_saved_library: Some(old.root()),
                target: &new_dir,
                timeout: Duration::from_secs(15),
                coordinate_app: None,
                phase_gate: Some(gate),
                confirm_ready_before_commit: None,
            },
            SwitchDeps {
                autostart: &autostart,
                agent_instance: &instance,
                process: &process,
            },
            &mut || Ok(()),
            &mut |p| Library::open(p),
        )
        .unwrap_err();
        canceller.join().unwrap();

        assert!(!err.config_saved);
        assert_eq!(err.kind, SwitchErrorKind::Cancelled);
        assert_eq!(err.error.code(), "cancelled");
        assert_eq!(
            Config::load(&data).unwrap().library,
            Some(old.root().to_path_buf())
        );
        let seen = calls.lock().unwrap().clone();
        assert!(seen.iter().any(|m| m == "library.switch_acquire"));
        assert!(!seen.iter().any(|m| m == "daemon.stop"));

        if let Some(mut client) = connect_daemon(&data, Duration::from_secs(1)).unwrap() {
            let _ = client.call(Call::Shutdown);
        }
        agent.join().unwrap();
    }

    #[cfg(debug_assertions)]
    #[test]
    fn dir_sync_error_after_config_rename_reports_partial_after_commit() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let old = Library::open(dir.path().join("lib-a")).unwrap();
        let new_dir = dir.path().join("lib-b");
        std::fs::create_dir_all(&new_dir).unwrap();
        Config::update(&data, |c| {
            c.library = Some(old.root().to_path_buf());
            Ok(())
        })
        .unwrap();

        let autostart = FakeAutostart::default();
        let instance = FakeAgentInstanceProbe::default();
        let process = FakeProcessProbe::new(1);
        broscribe_core::fsutil::fail_next_dir_sync_for(Some(broscribe_core::config::CONFIG_FILE));
        let err = switch_library(
            SwitchRequest {
                data_dir: &data,
                old_library: old.root(),
                expected_saved_library: Some(old.root()),
                target: &new_dir,
                timeout: Duration::from_secs(15),
                coordinate_app: None,
                phase_gate: None,
                confirm_ready_before_commit: None,
            },
            SwitchDeps {
                autostart: &autostart,
                agent_instance: &instance,
                process: &process,
            },
            &mut || Ok(()),
            &mut |p| Library::open(p),
        )
        .unwrap_err();

        assert!(err.config_saved);
        assert_eq!(err.kind, SwitchErrorKind::PartialAfterCommit);
        assert_eq!(
            Config::load(&data).unwrap().library,
            Some(plain_verbatim(&new_dir.canonicalize().unwrap()))
        );
    }

    #[test]
    fn admission_timeout_is_retryable_while_saved_library_changed_is_refused() {
        use super::test_support::spawn_fake_switch_agent_with_busy;
        use std::sync::atomic::AtomicUsize;

        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let old = Library::open(dir.path().join("lib-a")).unwrap();
        let new_dir = dir.path().join("lib-b");
        std::fs::create_dir_all(&new_dir).unwrap();
        Config::update(&data, |c| {
            c.library = Some(old.root().to_path_buf());
            Ok(())
        })
        .unwrap();

        let calls = Arc::new(Mutex::new(Vec::new()));
        let alive = Arc::new(AtomicBool::new(true));
        let busy = Arc::new(AtomicUsize::new(usize::MAX));
        let agent = spawn_fake_switch_agent_with_busy(
            data.clone(),
            old.root().to_path_buf(),
            45_001,
            Arc::clone(&busy),
            Arc::clone(&calls),
            Arc::clone(&alive),
        );
        let autostart = ScriptedAutostart {
            status: AgentServiceStatus::Running,
            on_start: Arc::new(|| Ok(())),
        };
        let instance = FakeAgentInstanceProbe::default();
        let process = AtomicProbe {
            pid: 45_001,
            alive: Arc::clone(&alive),
        };

        let timeout_err = switch_library(
            SwitchRequest {
                data_dir: &data,
                old_library: old.root(),
                expected_saved_library: Some(old.root()),
                target: &new_dir,
                timeout: Duration::from_millis(900),
                coordinate_app: None,
                phase_gate: None,
                confirm_ready_before_commit: None,
            },
            SwitchDeps {
                autostart: &autostart,
                agent_instance: &instance,
                process: &process,
            },
            &mut || Ok(()),
            &mut |p| Library::open(p),
        )
        .unwrap_err();
        assert!(!timeout_err.config_saved);
        assert_eq!(timeout_err.kind, SwitchErrorKind::RetryableBusy);

        if let Some(mut client) = connect_daemon(&data, Duration::from_secs(1)).unwrap() {
            let _ = client.call(Call::Shutdown);
        }
        agent.join().unwrap();

        // A changed saved library under the config lock is non-retryable Refused.
        let other = dir.path().join("lib-c");
        std::fs::create_dir_all(&other).unwrap();
        let refused_err = switch_library(
            SwitchRequest {
                data_dir: &data,
                old_library: old.root(),
                expected_saved_library: Some(&other),
                target: &new_dir,
                timeout: Duration::from_secs(15),
                coordinate_app: None,
                phase_gate: None,
                confirm_ready_before_commit: None,
            },
            SwitchDeps {
                autostart: &FakeAutostart::default(),
                agent_instance: &FakeAgentInstanceProbe::default(),
                process: &FakeProcessProbe::new(1),
            },
            &mut || Ok(()),
            &mut |p| Library::open(p),
        )
        .unwrap_err();
        assert!(!refused_err.config_saved);
        assert_eq!(refused_err.kind, SwitchErrorKind::Refused);
    }

    #[test]
    fn library_switch_busy_passes_damaged_admission_fence_zero_to_acquire() {
        use serde_json::json;

        let idle = json!({
            "recording": null,
            "install": null,
            "jobs": { "running": null, "waiting": 0, "deferred": 0 }
        });
        assert!(!library_switch_busy(&idle));

        let damaged = json!({
            "recording": null,
            "install": { "fence": 0, "durable": true },
            "jobs": { "running": null, "waiting": 0, "deferred": 0 }
        });
        assert!(
            !library_switch_busy(&damaged),
            "damaged admission (fence 0) must reach LibrarySwitchAcquire for authoritative refusal"
        );

        let active = json!({
            "recording": null,
            "install": { "fence": 1, "durable": true },
            "jobs": { "running": null, "waiting": 0, "deferred": 0 }
        });
        assert!(library_switch_busy(&active));
    }

    #[test]
    fn budget_expiry_while_waiting_for_config_lock_aborts_before_commit() {
        use broscribe_core::config::CONFIG_LOCK_FILE;

        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let old = Library::open(dir.path().join("lib-a")).unwrap();
        let new_dir = dir.path().join("lib-b");
        std::fs::create_dir_all(&new_dir).unwrap();
        Config::update(&data, |c| {
            c.library = Some(old.root().to_path_buf());
            Ok(())
        })
        .unwrap();

        let config_lock = std::fs::OpenOptions::new()
            .write(true)
            .open(data.join(CONFIG_LOCK_FILE))
            .unwrap();
        config_lock.try_lock().unwrap();
        let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
        let holder = std::thread::spawn(move || {
            let _ = entered_rx.recv_timeout(Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(800));
            config_lock.unlock().unwrap();
        });

        let gate = SwitchPhaseGate::new();
        let confirm_gate = gate.clone();
        let err = switch_library(
            SwitchRequest {
                data_dir: &data,
                old_library: old.root(),
                expected_saved_library: Some(old.root()),
                target: &new_dir,
                timeout: Duration::from_millis(600),
                coordinate_app: None,
                phase_gate: Some(gate),
                confirm_ready_before_commit: Some(Arc::new(move || {
                    assert!(confirm_gate.try_enter_commit());
                    let _ = entered_tx.send(());
                    true
                })),
            },
            SwitchDeps {
                autostart: &FakeAutostart::default(),
                agent_instance: &FakeAgentInstanceProbe::default(),
                process: &FakeProcessProbe::new(1),
            },
            &mut || Ok(()),
            &mut |p| Library::open(p),
        )
        .unwrap_err();
        holder.join().unwrap();

        assert!(
            !err.config_saved,
            "must not save config after budget expiry"
        );
        assert_eq!(err.kind, SwitchErrorKind::RetryableBusy);
        assert_eq!(
            Config::load(&data).unwrap().library,
            Some(old.root().to_path_buf())
        );
    }
}
