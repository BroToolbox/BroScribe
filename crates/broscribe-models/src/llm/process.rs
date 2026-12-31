//! Child processes for agent CLIs (design §8.4, plan M2 §9.7, §10.5): a fresh
//! mode-0700 temp dir as cwd, mode-0600 files, an environment allow-list, and
//! descendants that never outlive the call: every child is the root of a tree
//! contained by the context's platform control (a process group on Unix, a
//! Job Object on Windows), and when it exits, times out, is cancelled or
//! stops reading its prompt, the whole tree is killed, then it is reaped.

use std::ffi::{OsStr, OsString};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use broscribe_core::{Error, Result};
use broscribe_platform::{ProcessTreeHandle, TreeExit, wait_tree};

use crate::execution::ExecutionContext;

/// Environment variables passed to agent CLIs (needed for the vendor's own
/// login), plus [`ENV_ALLOW_WINDOWS`] on Windows; everything else, including
/// `CLAUDECODE`, `CLAUDE_CODE_*`, other `CODEX_*` and `BROSCRIBE_*`, is
/// dropped.
pub const ENV_ALLOW: [&str; 10] = [
    "HOME",
    "PATH",
    "LANG",
    "TMPDIR",
    "USER",
    "LOGNAME",
    "SHELL",
    "SECURITYSESSIONID",
    // Vendor login locations; BroScribe never reads them.
    "CODEX_HOME",
    "CLAUDE_CONFIG_DIR",
];

/// Further variables passed on Windows. A `.cmd` shim needs cmd.exe's own
/// environment (`SystemRoot`, `ComSpec`, `PATHEXT`) to start `node`, and a
/// native CLI finds its login under the profile folders. None holds a
/// secret; vendor tokens and API keys stay dropped as on Unix.
pub const ENV_ALLOW_WINDOWS: [&str; 18] = [
    "SystemRoot",
    "SystemDrive",
    "windir",
    "ComSpec",
    "PATHEXT",
    "USERPROFILE",
    "APPDATA",
    "LOCALAPPDATA",
    "TEMP",
    "TMP",
    "USERNAME",
    "HOMEDRIVE",
    "HOMEPATH",
    "ProgramData",
    "ProgramFiles",
    "NUMBER_OF_PROCESSORS",
    "PROCESSOR_ARCHITECTURE",
    "OS",
];

/// Largest stdout accepted from a child (also the cap on a reply file);
/// anything larger fails the call cleanly instead of growing unbounded.
pub(super) const MAX_STDOUT: usize = 32 << 20;
/// Substring of the inference error returned when child stdout exceeds [`MAX_STDOUT`].
pub(super) const STDOUT_TOO_LARGE: &str = "wrote more than ";
/// Substring of the inference error returned when a child exits or closes stdin
/// before consuming the whole prompt.
pub const PROMPT_NOT_READ: &str = "exited without reading the whole prompt";
/// Bytes of stderr kept: reported only for `--version` / `--help` failures,
/// and searched for a registry `reported_model` stderr header (only the
/// validated model name is kept; stderr itself is never logged).
const STDERR_HEAD: usize = 4096;
/// Time given to the output readers after the child exits (grandchildren may
/// still hold the pipes).
const DRAIN_GRACE: Duration = Duration::from_secs(5);
/// Bounded time given to drain stdout after a transcript CLI times out so an
/// already-written refusal or oversize reply survives without stalling.
const TIMEOUT_DRAIN_GRACE: Duration = Duration::from_millis(500);
/// How often a call that both watches a cancel flag and writes a prompt
/// checks the two.
const RELAY_POLL: Duration = Duration::from_millis(20);

/// Whether `name` is passed to agent CLIs. With `windows`, names match
/// [`ENV_ALLOW`] and [`ENV_ALLOW_WINDOWS`] ignoring ASCII case (Windows
/// spells `PATH` as `Path`); otherwise exactly, against [`ENV_ALLOW`] only.
fn env_allowed(name: &OsStr, windows: bool) -> bool {
    let Some(name) = name.to_str() else {
        return false;
    };
    if !windows {
        return ENV_ALLOW.contains(&name) || name.starts_with("XDG_");
    }
    ENV_ALLOW
        .iter()
        .chain(&ENV_ALLOW_WINDOWS)
        .any(|allowed| allowed.eq_ignore_ascii_case(name))
        || name
            .get(..4)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("XDG_"))
}

/// The allow-listed subset of `vars`, with `extra_path` dirs added to `PATH`
/// (GUI apps do not inherit the shell `PATH`; scripts need e.g. `node`), for
/// this platform; see [`child_env_with`].
pub fn child_env(
    vars: impl IntoIterator<Item = (OsString, OsString)>,
    extra_path: &[PathBuf],
) -> Vec<(OsString, OsString)> {
    child_env_with(vars, extra_path, cfg!(windows))
}

/// [`child_env`] with Windows' rules chosen explicitly (tests cover both on
/// every OS). With `windows`, the extra names of [`ENV_ALLOW_WINDOWS`] pass,
/// names and the `PATH` key match ignoring ASCII case, and the variable keeps
/// its original spelling.
pub fn child_env_with(
    vars: impl IntoIterator<Item = (OsString, OsString)>,
    extra_path: &[PathBuf],
    windows: bool,
) -> Vec<(OsString, OsString)> {
    let mut out: Vec<(OsString, OsString)> = vars
        .into_iter()
        .filter(|(k, _)| env_allowed(k, windows))
        .collect();
    if !extra_path.is_empty() {
        let is_path = |k: &OsStr| {
            if windows {
                k.eq_ignore_ascii_case("PATH")
            } else {
                k == "PATH"
            }
        };
        let (key, current) = match out.iter().position(|(k, _)| is_path(k)) {
            Some(i) => {
                let (k, v) = out.remove(i);
                (k, Some(v))
            }
            None => (OsString::from("PATH"), None),
        };
        let mut dirs: Vec<PathBuf> = extra_path.to_vec();
        if let Some(p) = &current {
            for d in std::env::split_paths(p) {
                if !dirs.contains(&d) {
                    dirs.push(d);
                }
            }
        }
        if let Ok(joined) = std::env::join_paths(dirs) {
            out.push((key, joined));
        }
    }
    out
}

/// A private temp dir, removed on drop.
pub struct Sandbox {
    dir: tempfile::TempDir,
}

impl Sandbox {
    pub fn new() -> Result<Self> {
        let mut b = tempfile::Builder::new();
        b.prefix("broscribe-llm-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            b.permissions(std::fs::Permissions::from_mode(0o700));
        }
        let dir = b
            .tempdir()
            .map_err(|e| Error::io("creating a temp dir for an LLM call", e))?;
        restrict(dir.path(), 0o700)?;
        Ok(Self { dir })
    }

    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    /// Creates `name` with mode 0600 (never an existing file) and writes `bytes`.
    pub fn write_private(&self, name: &str, bytes: &[u8]) -> Result<PathBuf> {
        let path = self.dir.path().join(name);
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&path).map_err(|e| Error::io_at(&path, e))?;
        restrict(&path, 0o600)?;
        f.write_all(bytes)
            .and_then(|()| f.flush())
            .map_err(|e| Error::io_at(&path, e))?;
        Ok(path)
    }

    /// Removes the dir now, reporting failures (drop ignores them).
    pub fn close(self) -> Result<()> {
        let path = self.dir.path().to_path_buf();
        self.dir.close().map_err(|e| Error::io_at(&path, e))
    }
}

/// Sets `mode` explicitly (the umask applies at creation).
fn restrict(path: &Path, mode: u32) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
            .map_err(|e| Error::io_at(path, e))?;
    }
    #[cfg(not(unix))]
    let _ = (path, mode);
    Ok(())
}

/// Whether `path` is a file the current user may execute.
pub fn is_executable(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    let executable = {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    };
    #[cfg(not(unix))]
    let executable = true;
    meta.is_file() && executable
}

enum Drained {
    Stdout { buf: Vec<u8>, overflow: bool },
    Stderr { head: Vec<u8>, total: usize },
}

pub struct RunOutput {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr_bytes: usize,
    /// At most the first 4 KiB of stderr, lossily decoded. May echo the
    /// prompt: never put it in errors or logs.
    pub stderr_head: String,
}

pub struct RunSpec<'a> {
    pub program: &'a Path,
    pub args: &'a [String],
    pub cwd: &'a Path,
    pub env: &'a [(OsString, OsString)],
    /// Written to stdin, then closed; `None` gives the child an empty stdin.
    pub stdin: Option<&'a [u8]>,
    pub timeout: Duration,
}

/// Runs the child as the root of a contained process tree with a cleared
/// environment. When it exits (or on timeout) the rest of its tree is killed
/// before it is reaped. A timeout returns `Error::Inference`, and so does a
/// prompt the child did not read in full, even when it exited successfully;
/// a child that stops reading its prompt is stopped at once rather than at
/// the timeout.
pub fn run(spec: &RunSpec<'_>, execution: &ExecutionContext) -> Result<RunOutput> {
    run_inner(spec, None, execution, None, |_| Ok(()))
}

pub(super) struct DispatchBudget<'a> {
    pub provider_id: &'a str,
    pub limit_tokens: usize,
    pub known_tokens: Option<usize>,
    pub max_output_tokens: Option<usize>,
    pub prompt: &'a str,
    pub schema_tokens: usize,
}

pub(super) struct PromptApproval<'a> {
    pub provider: Option<&'a crate::outbound::OutboundProvider>,
    pub model: Option<&'a str>,
    pub scope: Option<&'a crate::outbound::RequestScope<'a>>,
    /// The file that carries the prompt, when stdin does not.
    pub prompt_file: Option<&'a Path>,
    /// Optional final-dispatch budget check for transcript prompts (checked
    /// after `outbound.rs` resolves the real authorized ending and before
    /// modifying the prompt file or spawning the child process).
    pub budget: Option<DispatchBudget<'a>>,
}

impl PromptApproval<'_> {
    pub(super) fn handoff<T>(&self, send: impl FnOnce(&str) -> Result<T>) -> Result<T> {
        crate::outbound::provider_dispatch(self.provider, self.model, self.scope, send)
    }
}

pub(super) fn run_authorized(
    spec: &RunSpec<'_>,
    execution: &ExecutionContext,
    approval: &PromptApproval<'_>,
    check_failure: impl FnOnce(&[u8]) -> Result<()>,
) -> Result<RunOutput> {
    run_inner(
        spec,
        approval.scope.and_then(|scope| scope.cancellation()),
        execution,
        Some(approval),
        check_failure,
    )
}

fn run_inner(
    spec: &RunSpec<'_>,
    cancel: Option<&AtomicBool>,
    execution: &ExecutionContext,
    approval: Option<&PromptApproval<'_>>,
    check_failure: impl FnOnce(&[u8]) -> Result<()>,
) -> Result<RunOutput> {
    let name = spec
        .program
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut cmd = Command::new(spec.program);
    cmd.args(spec.args)
        .current_dir(spec.cwd)
        .env_clear()
        .envs(spec.env.iter().map(|(k, v)| (k, v)))
        .stdin(if spec.stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let tree = execution.process_tree();
    tree.prepare(&mut cmd)?;
    let mut spawn = || {
        cmd.spawn()
            .map_err(|e| Error::io(format!("starting {name}"), e))
    };
    // The provider can act at startup, even before reading a piped prompt, so
    // the prompt is completed before the start.
    let mut stdin_bytes = spec.stdin.map(<[u8]>::to_vec);
    let mut child = match approval {
        Some(approval) => approval.handoff(|ending| {
            if let Some(b) = &approval.budget
                && !super::budget::PromptBudget::fits_dispatched_request(
                    b.limit_tokens,
                    b.max_output_tokens,
                    b.prompt,
                    ending,
                    b.schema_tokens,
                )
            {
                return Err(super::budget::context_limit_error(
                    b.provider_id,
                    b.known_tokens,
                ));
            }
            if let Some(file) = approval.prompt_file.filter(|_| !ending.is_empty()) {
                std::fs::OpenOptions::new()
                    .append(true)
                    .open(file)
                    .and_then(|mut file| file.write_all(ending.as_bytes()))
                    .map_err(|e| Error::io_at(file, e))?;
            }
            if let Some(bytes) = &mut stdin_bytes {
                bytes.extend_from_slice(ending.as_bytes());
            }
            spawn()
        }),
        None => spawn(),
    }?;
    let mut handle = match tree.attach(&child) {
        Ok(handle) => handle,
        Err(e) => {
            // Not contained: stop and reap the child before anything runs
            // (on Windows it is still suspended).
            let _ = child.kill();
            let _ = child.wait();
            return Err(e);
        }
    };

    let (tx, rx) = mpsc::channel::<Drained>();
    let mut stdout = child.stdout.take().expect("piped stdout");
    let tx_out = tx.clone();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 64 * 1024];
        let mut overflow = false;
        loop {
            match stdout.read(&mut chunk) {
                Ok(0) => break,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => break,
                // Keep draining so the child is not blocked on a full pipe.
                Ok(n) if buf.len() + n > MAX_STDOUT => overflow = true,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        }
        let _ = tx_out.send(Drained::Stdout { buf, overflow });
    });
    let mut stderr = child.stderr.take().expect("piped stderr");
    std::thread::spawn(move || {
        let mut head = Vec::new();
        let mut total = 0usize;
        let mut chunk = [0u8; 16 * 1024];
        loop {
            match stderr.read(&mut chunk) {
                Ok(0) => break,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => break,
                Ok(n) => {
                    total += n;
                    let room = STDERR_HEAD.saturating_sub(head.len());
                    head.extend_from_slice(&chunk[..n.min(room)]);
                }
            }
        }
        let _ = tx.send(Drained::Stderr { head, total });
    });
    // A child that never reads stdin must not block us: write on a detached
    // thread (a descendant that escaped containment could keep the pipe
    // open), report whether every byte was delivered, and stop the wait at
    // once when the write fails.
    let stdin_failed = Arc::new(AtomicBool::new(false));
    let delivered = match (stdin_bytes, child.stdin.take()) {
        (Some(bytes), Some(mut stdin)) => {
            let failed = Arc::clone(&stdin_failed);
            let (done_tx, done_rx) = mpsc::channel::<bool>();
            // Spawn and containment can take time. Until this handoff the
            // prompt is still ours, even if the child has started.
            if let Some(scope) = approval.and_then(|approval| approval.scope)
                && let Err(cancelled) = scope.check_cancelled()
            {
                drop(stdin);
                wait_tree(handle.as_mut(), &mut child, Some(Instant::now()), cancel)?;
                return Err(cancelled);
            }
            std::thread::spawn(move || {
                let ok = stdin.write_all(&bytes).and_then(|()| stdin.flush()).is_ok();
                drop(stdin);
                if !ok {
                    failed.store(true, Ordering::Release);
                }
                let _ = done_tx.send(ok);
            });
            Some(done_rx)
        }
        _ => None,
    };

    // Whatever ends the wait, nothing the child started outlives the call:
    // `wait_tree` kills the remaining tree, then reaps the leader.
    let deadline = Instant::now() + spec.timeout;
    let stdin_watch = delivered.is_some().then_some(&*stdin_failed);
    let exit = match (cancel, stdin_watch) {
        (None, None) => wait_tree(handle.as_mut(), &mut child, Some(deadline), None),
        (Some(stop), None) | (None, Some(stop)) => {
            wait_tree(handle.as_mut(), &mut child, Some(deadline), Some(stop))
        }
        (Some(cancel), Some(stdin_failed)) => {
            wait_until_either(handle.as_mut(), &mut child, deadline, cancel, stdin_failed)
        }
    }
    .map_err(|e| Error::Inference(format!("waiting for {name} failed ({})", e.code())))?;
    let dictation = approval
        .and_then(|a| a.scope)
        .filter(|s| matches!(s, crate::outbound::RequestScope::Dictation { .. }));
    let timeout = || {
        Error::Inference(format!(
            "{name} timed out after {} s and was stopped",
            spec.timeout.as_secs()
        ))
    };
    let is_transcript = matches!(
        approval.and_then(|a| a.scope),
        Some(crate::outbound::RequestScope::Transcript { .. })
    );
    if let Some(scope) = dictation {
        scope.check_cancelled()?;
    }
    let timed_out = exit == TreeExit::TimedOut;
    if (exit == TreeExit::Cancelled || timed_out)
        && cancel.is_some_and(|c| c.load(Ordering::Acquire))
    {
        return Err(Error::Inference(format!(
            "{name} was cancelled and stopped"
        )));
    }
    if timed_out && !is_transcript && dictation.is_none() {
        return Err(timeout());
    }

    // Only inspect bounded output for failure signals when the command times out.
    let mut out = None;
    let mut err = None;
    let drain_deadline = Instant::now()
        + if timed_out && is_transcript {
            TIMEOUT_DRAIN_GRACE
        } else {
            DRAIN_GRACE
        };
    while out.is_none() || (!timed_out && err.is_none()) {
        if dictation.is_some() {
            match receive_until(&rx, drain_deadline, dictation)? {
                Some(Drained::Stdout { buf, overflow }) => out = Some((buf, overflow)),
                Some(Drained::Stderr { head, total }) => err = Some((head, total)),
                None => break, // Processes outside the tree can keep the pipes open.
            }
            continue;
        }
        if timed_out && cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
            return Err(Error::Inference(format!(
                "{name} was cancelled and stopped"
            )));
        }
        let left = drain_deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        let wait = if timed_out && cancel.is_some() {
            left.min(RELAY_POLL)
        } else {
            left
        };
        match rx.recv_timeout(wait) {
            Ok(Drained::Stdout { buf, overflow }) => out = Some((buf, overflow)),
            Ok(Drained::Stderr { head, total }) => err = Some((head, total)),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if !timed_out || cancel.is_none() {
                    // Processes outside the tree keep the pipes open.
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    let delivered = match (exit, delivered, dictation) {
        (TreeExit::TimedOut, _, _) => false,
        (_, None, _) => true,
        (_, Some(done), None) => done.recv_timeout(DRAIN_GRACE).unwrap_or(false),
        (_, Some(done), Some(_)) => {
            receive_until(&done, drain_deadline, dictation)?.unwrap_or(false)
        }
    };
    let (TreeExit::Exited(status), true) = (exit, delivered) else {
        if let Some(scope) = dictation {
            scope.check_cancelled()?;
        }
        if timed_out && cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
            return Err(Error::Inference(format!(
                "{name} was cancelled and stopped"
            )));
        }
        if is_transcript && matches!(out, Some((_, true))) {
            return Err(Error::Inference(format!(
                "{name} {STDOUT_TOO_LARGE}{} MiB",
                MAX_STDOUT >> 20
            )));
        }
        if let Some(scope) = dictation {
            // A reply file is independent of missing or over-limit stdout.
            let failure = check_failure(match &out {
                Some((stdout, false)) => stdout,
                _ => &[],
            });
            scope.check_cancelled()?;
            failure?;
        } else if !matches!(out, Some((_, true))) {
            check_failure(out.as_ref().map_or(&[][..], |(buf, _)| buf.as_slice()))?;
        }
        if timed_out {
            return Err(timeout());
        }
        return Err(Error::Inference(format!("{name} {PROMPT_NOT_READ}")));
    };
    if let Some(scope) = dictation
        && !matches!(&out, Some((_, false)))
    {
        let failure = check_failure(&[]);
        scope.check_cancelled()?;
        failure?;
    }
    let Some((stdout, overflow)) = out else {
        return Err(Error::Inference(format!(
            "{name} exited but its output did not close"
        )));
    };
    if overflow {
        return Err(Error::Inference(format!(
            "{name} {STDOUT_TOO_LARGE}{} MiB",
            MAX_STDOUT >> 20
        )));
    }
    let (head, total) = err.unwrap_or_default();
    Ok(RunOutput {
        status,
        stdout,
        stderr_bytes: total,
        stderr_head: String::from_utf8_lossy(&head).into_owned(),
    })
}

// A cancelled dictation must unwind and remove its private files within
// the daemon's grace period, even when a pipe never closes.
fn receive_until<T>(
    rx: &mpsc::Receiver<T>,
    deadline: Instant,
    dictation: Option<&crate::outbound::RequestScope<'_>>,
) -> Result<Option<T>> {
    let Some(scope) = dictation else {
        return Ok(rx
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .ok());
    };
    scope.check_cancelled()?;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let message = rx.recv_timeout(left.min(RELAY_POLL));
        scope.check_cancelled()?;
        match message {
            Err(mpsc::RecvTimeoutError::Timeout) if Instant::now() < deadline => continue,
            other => return Ok(other.ok()),
        }
    }
}

/// [`wait_tree`] stopped by whichever of `cancel` and `stdin_failed` is set
/// first: a scoped relay folds both into the one flag `wait_tree` watches and
/// ends with the wait.
fn wait_until_either(
    handle: &mut dyn ProcessTreeHandle,
    child: &mut std::process::Child,
    deadline: Instant,
    cancel: &AtomicBool,
    stdin_failed: &AtomicBool,
) -> Result<TreeExit> {
    let stop = AtomicBool::new(false);
    let finished = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let relay = scope.spawn(|| {
            while !finished.load(Ordering::Acquire) {
                if cancel.load(Ordering::Acquire) || stdin_failed.load(Ordering::Acquire) {
                    stop.store(true, Ordering::Release);
                    return;
                }
                std::thread::park_timeout(RELAY_POLL);
            }
        });
        let exit = wait_tree(handle, child, Some(deadline), Some(&stop));
        finished.store(true, Ordering::Release);
        relay.thread().unpark();
        exit
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_allow_list() {
        let vars: Vec<(OsString, OsString)> = [
            ("HOME", "/h"),
            ("PATH", "/usr/bin"),
            ("LANG", "en_US.UTF-8"),
            ("TMPDIR", "/t"),
            ("USER", "u"),
            ("LOGNAME", "u"),
            ("SHELL", "/bin/zsh"),
            ("SECURITYSESSIONID", "1"),
            ("XDG_CONFIG_HOME", "/x"),
            ("CODEX_HOME", "/c"),
            ("CLAUDE_CONFIG_DIR", "/cc"),
            ("CLAUDECODE", "1"),
            ("CLAUDE_CODE_ENTRYPOINT", "cli"),
            ("CODEX_SANDBOX", "seatbelt"),
            ("BROSCRIBE_MODEL_MIRROR", "/m"),
            ("OPENAI_API_KEY", "sk-test"),
            ("AWS_SECRET_ACCESS_KEY", "x"),
        ]
        .into_iter()
        .map(|(k, v)| (k.into(), v.into()))
        .collect();
        let env = child_env(vars, &[]);
        let names: Vec<&str> = env.iter().map(|(k, _)| k.to_str().unwrap()).collect();
        for kept in [
            "HOME",
            "PATH",
            "LANG",
            "TMPDIR",
            "USER",
            "LOGNAME",
            "SHELL",
            "SECURITYSESSIONID",
            "XDG_CONFIG_HOME",
            "CODEX_HOME",
            "CLAUDE_CONFIG_DIR",
        ] {
            assert!(names.contains(&kept), "{kept} dropped");
        }
        for dropped in [
            "CLAUDECODE",
            "CLAUDE_CODE_ENTRYPOINT",
            "CODEX_SANDBOX",
            "BROSCRIBE_MODEL_MIRROR",
            "OPENAI_API_KEY",
            "AWS_SECRET_ACCESS_KEY",
        ] {
            assert!(!names.contains(&dropped), "{dropped} kept");
        }
    }

    #[test]
    fn extra_path_goes_first_without_duplicates() {
        let env = child_env(
            [(
                "PATH".into(),
                std::env::join_paths(["/usr/bin", "/opt/x"]).unwrap(),
            )],
            &[PathBuf::from("/opt/x"), PathBuf::from("/a")],
        );
        let path = env.iter().find(|(k, _)| k == "PATH").unwrap().1.clone();
        assert_eq!(
            std::env::split_paths(&path).collect::<Vec<_>>(),
            [
                PathBuf::from("/opt/x"),
                PathBuf::from("/a"),
                PathBuf::from("/usr/bin")
            ]
        );
    }

    fn vars(pairs: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).into(), (*v).into()))
            .collect()
    }

    fn names(env: &[(OsString, OsString)]) -> Vec<&str> {
        env.iter().map(|(k, _)| k.to_str().unwrap()).collect()
    }

    /// Names no mode passes, whatever their case.
    const NEVER_PASSED: [&str; 7] = [
        "CLAUDECODE",
        "claudecode",
        "CLAUDE_CODE_ENTRYPOINT",
        "CODEX_SANDBOX",
        "BROSCRIBE_MODEL_MIRROR",
        "Broscribe_Data_Dir",
        "OPENAI_API_KEY",
    ];

    #[test]
    fn windows_mode_keeps_the_path_spelling_and_merges_it() {
        let input = vars(&[
            ("Path", "/usr/bin"),
            ("SystemRoot", "/w"),
            ("appdata", "/r"),
            ("ComSpec", "/w/cmd.exe"),
        ]);
        let env = child_env_with(input, &[PathBuf::from("/a")], true);
        let kept = names(&env);
        assert!(!kept.contains(&"PATH"), "{kept:?}");
        for name in ["SystemRoot", "appdata", "ComSpec"] {
            assert!(kept.contains(&name), "{name} dropped");
        }
        let path = &env.iter().find(|(k, _)| k == "Path").unwrap().1;
        assert_eq!(
            std::env::split_paths(path).collect::<Vec<_>>(),
            [PathBuf::from("/a"), PathBuf::from("/usr/bin")]
        );

        // Without a `Path` of any spelling, the merged one is `PATH`.
        let env = child_env_with(vars(&[("SystemRoot", "/w")]), &[PathBuf::from("/a")], true);
        assert_eq!(names(&env), ["SystemRoot", "PATH"]);
    }

    #[test]
    fn windows_names_pass_only_in_windows_mode() {
        let mut pairs: Vec<(&str, &str)> = ENV_ALLOW_WINDOWS.iter().map(|n| (*n, "v")).collect();
        pairs.push(("Path", "/usr/bin"));
        let env = child_env_with(vars(&pairs), &[], false);
        assert!(env.is_empty(), "{:?}", names(&env));

        let env = child_env_with(vars(&pairs), &[], true);
        let kept = names(&env);
        for name in ENV_ALLOW_WINDOWS.iter().chain(&["Path"]) {
            assert!(kept.contains(name), "{name} dropped");
        }
    }

    #[test]
    fn agent_and_secret_variables_are_dropped_in_both_modes() {
        let pairs: Vec<(&str, &str)> = NEVER_PASSED.iter().map(|n| (*n, "v")).collect();
        for windows in [false, true] {
            let env = child_env_with(vars(&pairs), &[], windows);
            assert!(env.is_empty(), "windows={windows}: {:?}", names(&env));
        }
    }

    #[test]
    fn sandbox_modes_and_cleanup() {
        let sb = Sandbox::new().unwrap();
        let dir = sb.path().to_path_buf();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
                0o700
            );
        }
        let f = sb.write_private("p.txt", b"x").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&f).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        assert!(f.is_file());
        assert!(
            sb.write_private("p.txt", b"y").is_err(),
            "never reuses a file"
        );
        sb.close().unwrap();
        assert!(!dir.exists());
    }

    #[cfg(unix)]
    fn path_only() -> Vec<(OsString, OsString)> {
        child_env([("PATH".into(), "/usr/bin:/bin".into())], &[])
    }

    #[cfg(unix)]
    fn sh(script: &str) -> Vec<String> {
        vec!["-c".to_string(), script.to_string()]
    }

    /// `(prepared, attached, killed)` trees of the synthetic control.
    #[cfg(unix)]
    fn counts(tree: &broscribe_platform::fakes::FakeProcessTreeControl) -> (usize, usize, usize) {
        (
            tree.prepared.load(Ordering::SeqCst),
            tree.attached.load(Ordering::SeqCst),
            tree.kills(),
        )
    }

    #[cfg(unix)]
    #[test]
    fn stdin_child_does_not_start_if_consent_is_revoked_while_waiting_for_library() {
        use broscribe_core::config::{Config, ProviderConfig};
        use broscribe_core::schema::{Meeting, Source, now};
        use broscribe_core::{Library, MeetingId};

        use crate::llm::registry::ProviderRegistry;
        use crate::outbound::{AutoApproval, OutboundProvider, RequestScope, Selection};

        let data = tempfile::tempdir().unwrap();
        let registry = ProviderRegistry::builtin().unwrap();
        let entry = registry.require("codex-cli").unwrap();
        let mut config = Config::default();
        config.providers.insert(
            entry.id.clone(),
            ProviderConfig {
                enabled: true,
                consented_at: Some(now()),
                ..ProviderConfig::default()
            },
        );
        config.save(data.path()).unwrap();
        let provider =
            OutboundProvider::capture(data.path(), &config, entry, Selection::Explicit, None)
                .unwrap();

        let library = Library::open(data.path().join("library")).unwrap();
        let snapshot = Meeting::new(MeetingId::random(), Source::Import, now());
        library
            .write(|tx| {
                tx.create_meeting_dir(&snapshot)?;
                tx.save_meeting(&snapshot)
            })
            .unwrap();
        let scope = RequestScope::Transcript {
            library: &library,
            snapshot: &snapshot,
            job: None,
            auto: AutoApproval::Manual,
            cancelled: None,
            from_word_list: false,
        };
        let approval = PromptApproval {
            provider: Some(&provider),
            model: None,
            scope: Some(&scope),
            prompt_file: None,
            budget: None,
        };
        let (tree, execution) = crate::execution::test_context();
        let marker = data.path().join("started");
        let args = sh(": > started; exec /bin/cat >/dev/null");
        let spec = RunSpec {
            program: Path::new("/bin/sh"),
            args: &args,
            cwd: data.path(),
            env: &[],
            stdin: Some(b"synthetic transcript"),
            timeout: Duration::from_secs(5),
        };

        let result = std::thread::scope(|threads| {
            let child = library
                .admit(|| {
                    let child =
                        threads.spawn(|| run_authorized(&spec, &execution, &approval, |_| Ok(())));
                    let deadline = Instant::now() + Duration::from_secs(2);
                    while tree.prepared.load(Ordering::SeqCst) == 0 {
                        assert!(Instant::now() < deadline, "command setup never started");
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    // Give a prematurely launched command time to reach its
                    // first instruction while the library writer is held.
                    let deadline = Instant::now() + Duration::from_millis(150);
                    while !marker.exists() && Instant::now() < deadline {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    config.providers.remove(&entry.id);
                    config.save(data.path())?;
                    Ok(child)
                })
                .unwrap();
            child.join().unwrap()
        });
        assert!(matches!(result, Err(Error::ConsentRequired(message))
            if message == broscribe_core::publication::PROVIDER_APPROVAL_CHANGED));
        assert!(!marker.exists(), "CLI started before consent was rechecked");
        assert_eq!(counts(&tree), (1, 0, 0));
    }

    #[cfg(unix)]
    #[test]
    fn success_returns_the_final_stdout_and_still_contains_the_tree() {
        let (tree, execution) = crate::execution::test_context();
        let sb = Sandbox::new().unwrap();
        let args = sh("cat; printf '|%s' \"$BROSCRIBE_X\"");
        let out = run(
            &RunSpec {
                program: Path::new("/bin/sh"),
                args: &args,
                cwd: sb.path(),
                env: &child_env(
                    [
                        ("BROSCRIBE_X".into(), "leak".into()),
                        ("PATH".into(), "/usr/bin:/bin".into()),
                    ],
                    &[],
                ),
                stdin: Some(b"hello"),
                timeout: Duration::from_secs(10),
            },
            &execution,
        )
        .unwrap();
        assert!(out.status.success());
        assert_eq!(
            out.stdout, b"hello|",
            "stdin delivered, environment cleared"
        );
        assert_eq!(
            counts(&tree),
            (1, 1, 1),
            "a normal exit still kills what is left of the tree before reaping"
        );
    }

    #[cfg(unix)]
    #[test]
    fn timeout_and_cancel_stop_the_tree() {
        for (cancelled, stdin) in [
            (false, None),
            (true, None),
            // Cancel while a prompt was delivered: both flags are watched.
            (true, Some(&b"short prompt"[..])),
        ] {
            let (tree, execution) = crate::execution::test_context();
            let sb = Sandbox::new().unwrap();
            let args = sh("exec sleep 30");
            let env = path_only();
            let cancel = AtomicBool::new(false);
            let spec = RunSpec {
                program: Path::new("/bin/sh"),
                args: &args,
                cwd: sb.path(),
                env: &env,
                stdin,
                timeout: Duration::from_millis(if cancelled { 30_000 } else { 100 }),
            };
            let started = Instant::now();
            let err = std::thread::scope(|s| {
                if cancelled {
                    s.spawn(|| {
                        std::thread::sleep(Duration::from_millis(50));
                        cancel.store(true, Ordering::Release);
                    });
                }
                run_inner(&spec, Some(&cancel), &execution, None, |_| Ok(()))
                    .err()
                    .expect("stopped")
            });
            assert_eq!(err.code(), "inference");
            let expected = if cancelled { "cancelled" } else { "timed out" };
            assert!(err.to_string().contains(expected), "{err}");
            assert!(started.elapsed() < Duration::from_secs(10));
            assert_eq!(counts(&tree), (1, 1, 1));
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_child_that_stops_reading_its_prompt_is_stopped_before_the_timeout() {
        // Closes stdin and keeps running: the write fails long before 30 s.
        let prompt = vec![b'p'; 4 << 20];
        for watch_cancel in [false, true] {
            let (tree, execution) = crate::execution::test_context();
            let sb = Sandbox::new().unwrap();
            let args = sh("exec 0<&-; exec sleep 30");
            let env = path_only();
            let spec = RunSpec {
                program: Path::new("/bin/sh"),
                args: &args,
                cwd: sb.path(),
                env: &env,
                stdin: Some(&prompt),
                timeout: Duration::from_secs(30),
            };
            let started = Instant::now();
            let cancel = AtomicBool::new(false);
            let err = if watch_cancel {
                run_inner(&spec, Some(&cancel), &execution, None, |_| Ok(()))
            } else {
                run(&spec, &execution)
            }
            .err()
            .expect("an unread prompt is a failure");
            assert_eq!(err.code(), "inference");
            assert!(err.to_string().contains("prompt"), "{err}");
            assert!(started.elapsed() < Duration::from_secs(10));
            assert_eq!(counts(&tree), (1, 1, 1));
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_prompt_the_child_did_not_read_fails_even_with_valid_output() {
        let (tree, execution) = crate::execution::test_context();
        let sb = Sandbox::new().unwrap();
        // Reads one byte of a prompt far larger than a pipe buffer, then
        // answers with valid JSON and exits successfully.
        let args = sh("head -c 1 >/dev/null; printf '{\"summary\":\"x\"}'");
        let prompt = vec![b'p'; 4 << 20];
        let err = run(
            &RunSpec {
                program: Path::new("/bin/sh"),
                args: &args,
                cwd: sb.path(),
                env: &path_only(),
                stdin: Some(&prompt),
                timeout: Duration::from_secs(10),
            },
            &execution,
        )
        .err()
        .expect("an unread prompt is a failure");
        assert!(err.to_string().contains("prompt"), "{err}");
        assert_eq!(err.code(), "inference");
        assert_eq!(counts(&tree), (1, 1, 1));
    }

    #[cfg(unix)]
    #[test]
    fn a_child_whose_tree_cannot_be_attached_is_stopped_and_reaped() {
        let (tree, execution) = crate::execution::test_context();
        tree.fail_attach.store(true, Ordering::SeqCst);
        let sb = Sandbox::new().unwrap();
        let marker = sb.path().join("late");
        // Block on piped stdin until EOF: `run()` holds the write-end open
        // while attaching the tree and must kill+reap the child before dropping
        // the pipe. If it failed to kill the child, dropping stdin would send
        // immediate EOF and let the child write `marker`.
        let args = sh(&format!(
            "read -r _ || true; echo late > '{}'",
            marker.display()
        ));
        let err = run(
            &RunSpec {
                program: Path::new("/bin/sh"),
                args: &args,
                cwd: sb.path(),
                env: &path_only(),
                stdin: Some(b"hold"),
                timeout: Duration::from_secs(10),
            },
            &execution,
        )
        .err()
        .expect("an uncontained child is refused");
        assert_eq!(err.code(), "internal", "{err}");
        assert_eq!(counts(&tree), (1, 0, 0));
        std::thread::sleep(Duration::from_millis(150));
        assert!(!marker.exists(), "the uncontained child kept running");
    }
}
