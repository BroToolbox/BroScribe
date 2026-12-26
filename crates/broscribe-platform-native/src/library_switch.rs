//! Coordinated library switching shared by the CLI and desktop Settings.
//!
//! Acquires agent switch admission (or fences offline agent startup), checks
//! standalone queue leases, opens and validates the target folder, revalidates
//! the saved library under the config lock before writing, then stops and
//! restarts a previously running agent and verifies it opened the new root.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use broscribe_core::config::Config;
use broscribe_core::lock::{AppInstanceLock, DaemonStartupLock};
use broscribe_core::queue::Queue;
use broscribe_core::{Error, Library, Result};
use broscribe_ipc::{AgentPing, Call, IpcError};
use broscribe_platform::shell::HandoffRequest;
use broscribe_platform::{
    AgentInstanceProbe, AgentServiceStatus, Autostart, InstanceChannel, ProcessProbe,
};
use serde_json::Value;

use crate::ipc::{ANSWER_TIMEOUT, CallError, Client, Endpoint};

const POLL: Duration = Duration::from_millis(250);
const EXIT_POLL: Duration = Duration::from_millis(50);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(30);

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
}

/// Result of a completed library switch (before any UI relaunch/handoff).
#[derive(Debug)]
pub struct SwitchOutcome {
    pub library_folder: PathBuf,
    pub config: Config,
    pub agent_switched: bool,
    pub had_app: bool,
}

/// Failure during a library switch, distinguishing partial outcomes where
/// `config.toml` already points to the new library.
#[derive(Debug)]
pub struct SwitchError {
    pub error: Error,
    pub config_saved: bool,
}

impl SwitchError {
    fn before_commit(error: Error) -> Self {
        Self {
            error,
            config_saved: false,
        }
    }

    fn after_commit(error: Error) -> Self {
        Self {
            error,
            config_saved: true,
        }
    }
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
    let deadline = Instant::now() + request.timeout;
    let remaining = || deadline.saturating_duration_since(Instant::now());
    let wait_error = || {
        Error::LibraryBusy("the app or agent did not become idle before the switch timeout".into())
    };

    let (held, app_lock, startup, had_app) = loop {
        check_cancelled().map_err(SwitchError::before_commit)?;
        if remaining().is_zero() {
            return Err(SwitchError::before_commit(wait_error()));
        }
        let (app_lock, had_app) = if let Some(channel) = request.coordinate_app {
            let app_lock =
                AppInstanceLock::try_acquire(data).map_err(SwitchError::before_commit)?;
            if app_lock.is_none() {
                match channel
                    .request(
                        HandoffRequest::LibrarySwitchStatus,
                        remaining().min(Duration::from_secs(2)),
                    )
                    .map_err(SwitchError::before_commit)?
                    .as_str()
                {
                    "ready" => {}
                    "busy" => {
                        std::thread::sleep(POLL.min(remaining()));
                        continue;
                    }
                    _ => {
                        return Err(SwitchError::before_commit(Error::Unsupported(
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

        let mut held = connect_daemon(data, remaining().min(Duration::from_secs(2)))
            .map_err(SwitchError::before_commit)?;
        let mut startup = None;
        if let Some(client) = &mut held {
            let state = client
                .call(Call::Status)
                .map_err(call_error)
                .map_err(SwitchError::before_commit)?;
            let busy = library_switch_busy(&state);
            let service = deps
                .autostart
                .agent_status()
                .map_err(SwitchError::before_commit)?;
            if busy || service == AgentServiceStatus::NotInstalled {
                if !busy {
                    return Err(SwitchError::before_commit(Error::Unsupported(
                        "install BroScribe Agent before switching a manually launched agent".into(),
                    )));
                }
                std::thread::sleep(POLL.min(remaining()));
                continue;
            }
            let agent_library = state["library"].as_str().ok_or_else(|| {
                SwitchError::before_commit(Error::Internal(
                    "agent did not report its library".into(),
                ))
            })?;
            if Path::new(agent_library).canonicalize().ok() != old.canonicalize().ok() {
                return Err(SwitchError::before_commit(Error::InvalidInput(
                    "the running agent uses a different library than this profile".into(),
                )));
            }
            match client.call(Call::LibrarySwitchAcquire) {
                Ok(_) => {}
                Err(CallError::Remote(e))
                    if matches!(
                        e.code.as_str(),
                        IpcError::RECORDING_ACTIVE
                            | IpcError::BUSY
                            | IpcError::INSTALLING
                            | "installing"
                            | "dictation_busy"
                    ) =>
                {
                    std::thread::sleep(POLL.min(remaining()));
                    continue;
                }
                Err(e) => return Err(SwitchError::before_commit(call_error(e))),
            }
            let after = client
                .call(Call::Status)
                .map_err(call_error)
                .map_err(SwitchError::before_commit)?;
            if jobs_busy(&after) {
                drop(held);
                std::thread::sleep(POLL.min(remaining()));
                continue;
            }
        } else {
            startup = Some(loop {
                check_cancelled().map_err(SwitchError::before_commit)?;
                if remaining().is_zero() {
                    return Err(SwitchError::before_commit(Error::Service {
                        code: IpcError::BUSY,
                        message: "timed out waiting for the profile's agent startup lock".into(),
                    }));
                }
                if let Some(guard) =
                    DaemonStartupLock::try_acquire(data).map_err(SwitchError::before_commit)?
                {
                    break guard;
                }
                std::thread::sleep(POLL.min(remaining()));
            });
            if deps
                .agent_instance
                .is_held(data)
                .map_err(|e| Error::io("checking the BroScribe Agent instance lock", e))
                .map_err(SwitchError::before_commit)?
            {
                return Err(SwitchError::before_commit(Error::Service {
                    code: "agent_unreachable",
                    message: "an agent holds this profile's instance lock without a reachable endpoint; the library folder was not changed".into(),
                }));
            }
        }
        // Also include jobs leased by a standalone worker.
        if let Some(queue) = Queue::open_existing(old).map_err(SwitchError::before_commit)?
            && queue
                .snapshot()
                .map_err(SwitchError::before_commit)?
                .jobs
                .iter()
                .any(|job| queue.is_held(job, deps.process))
        {
            drop(held);
            drop(startup);
            std::thread::sleep(POLL.min(remaining()));
            continue;
        }
        break (held, app_lock, startup, had_app);
    };

    let new = open_target(request.target).map_err(SwitchError::before_commit)?;
    let new_path = new
        .root()
        .canonicalize()
        .map_err(|e| Error::io_at(new.root(), e))
        .map_err(SwitchError::before_commit)?;
    let (saved_config, ()) = Config::update(data, |fresh| {
        check_cancelled()?;
        if fresh.library.as_deref() != request.expected_saved_library {
            return Err(Error::LibraryBusy(
                "the saved library changed while waiting".into(),
            ));
        }
        fresh.library = Some(new_path.clone());
        Ok(())
    })
    .map_err(SwitchError::before_commit)?;
    drop(startup);
    drop(app_lock);

    let had_agent = held.is_some();
    if let Some(mut client) = held {
        let pid = ping_pid(&mut client).map_err(SwitchError::after_commit)?;
        client.set_timeout(
            remaining()
                .min(SHUTDOWN_TIMEOUT)
                .max(Duration::from_secs(2)),
        );
        client
            .call(Call::Shutdown)
            .map_err(call_error)
            .map_err(SwitchError::after_commit)?;
        drop(client);
        if !wait_exit(deps.process, pid, remaining()) {
            return Err(SwitchError::after_commit(Error::LibraryBusy(
                "library saved, but the previous agent did not stop before the timeout".into(),
            )));
        }
        if connect_daemon(data, Duration::from_secs(1))
            .map_err(SwitchError::after_commit)?
            .is_none()
        {
            deps.autostart.start().map_err(SwitchError::after_commit)?;
        }
        while !optional_status(data, remaining().min(ANSWER_TIMEOUT))
            .map_err(SwitchError::after_commit)?
            .and_then(|state| state["library"].as_str().map(PathBuf::from))
            .and_then(|path| path.canonicalize().ok())
            .is_some_and(|path| path == new_path)
        {
            if remaining().is_zero() {
                return Err(SwitchError::after_commit(Error::LibraryBusy(
                    "library saved, but BroScribe Agent did not open it before the timeout".into(),
                )));
            }
            std::thread::sleep(POLL.min(remaining()));
        }
    }

    Ok(SwitchOutcome {
        library_folder: new_path,
        config: saved_config.into_effective(data),
        agent_switched: had_agent,
        had_app,
    })
}

fn connect_daemon(data_dir: &Path, timeout: Duration) -> Result<Option<Client>> {
    Client::connect_daemon(&Endpoint::new(data_dir), timeout)
        .map_err(|e| Error::io("connecting to daemon", e))
}

fn ping_pid(client: &mut Client) -> Result<u32> {
    let ping = AgentPing::from_value(client.call(Call::Ping).map_err(call_error)?)
        .map_err(IpcError::into_core)?;
    Ok(ping.pid)
}

fn optional_status(data_dir: &Path, timeout: Duration) -> Result<Option<Value>> {
    let Some(mut client) = connect_daemon(data_dir, timeout.max(Duration::from_millis(100)))?
    else {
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

fn library_switch_busy(state: &Value) -> bool {
    !state["recording"].is_null() || !state["install"].is_null() || jobs_busy(state)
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
                let remaining_busy = Arc::new(AtomicUsize::new(usize::from(busy_once)));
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
                    let remaining_busy = Arc::clone(&remaining_busy);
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
                                Call::Status => Response::ok(
                                    req.id,
                                    json!({
                                        "library": lib,
                                        "recording": null,
                                        "install": null,
                                        "jobs": { "running": null, "waiting": 0, "deferred": 0 }
                                    }),
                                ),
                                Call::LibrarySwitchAcquire => {
                                    if remaining_busy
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
        let deadline = Instant::now() + Duration::from_secs(3);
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
                timeout: Duration::from_secs(5),
                coordinate_app: None,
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

        assert!(outcome.agent_switched);
        assert_eq!(outcome.library_folder, new_dir.canonicalize().unwrap());
        assert_eq!(
            Config::load(&data).unwrap().library,
            Some(new_dir.canonicalize().unwrap())
        );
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
                timeout: Duration::from_secs(3),
                coordinate_app: None,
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
        assert_eq!(
            Config::load(&data).unwrap().library,
            Some(new_dir.canonicalize().unwrap())
        );
        old_agent.join().unwrap();
    }

    #[test]
    fn cancel_before_commit_leaves_saved_library_unchanged() {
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
        let err = switch_library(
            SwitchRequest {
                data_dir: &data,
                old_library: old.root(),
                expected_saved_library: Some(old.root()),
                target: &new_dir,
                timeout: Duration::from_secs(2),
                coordinate_app: None,
            },
            SwitchDeps {
                autostart: &autostart,
                agent_instance: &instance,
                process: &process,
            },
            &mut || {
                Err(Error::Service {
                    code: "cancelled",
                    message: "cancelled".into(),
                })
            },
            &mut |p| Library::open(p),
        )
        .unwrap_err();

        assert!(!err.config_saved);
        assert_eq!(err.error.code(), "cancelled");
        assert_eq!(
            Config::load(&data).unwrap().library,
            Some(old.root().to_path_buf())
        );
    }
}
