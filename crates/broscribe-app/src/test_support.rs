//! Native synthetic CLI fixtures for the app's tests.
//!
//! A fixture is written once per platform so every generic test runs
//! natively: on Unix a `/bin/sh` script; on Windows a `.cmd` file (CRLF,
//! `@echo off`, `exit /b`) that hands its logical argv, one argument per
//! process-local environment variable, to one inline line of the built-in
//! Windows PowerShell. Inline commands need no execution-policy change. The
//! PowerShell prelude gives each body byte-exact stdin, stdout and stderr
//! and the same argv views a shell script has, so both bodies say the same
//! thing:
//!
//! | `/bin/sh`                          | PowerShell body                     |
//! |------------------------------------|-------------------------------------|
//! | `"$*"`                             | `$all`                              |
//! | `"$4"`, `"$4 $5"`                  | `(fx_arg 4)`, `(fx_words 4,5)`      |
//! | `printf '%s' text` / `echo text`   | `fx_print <s>` / `fx_echo <s>`      |
//! | `printf '\377\376'`                | `fx_bytes 255,254`                  |
//! | the same `>&2`                     | `fx_eprint`, `fx_eecho`, `fx_ebytes`|
//! | `cat file`                         | `fx_cat <path>`                     |
//! | `cat`                              | `fx_copy_stdin`                     |
//! | `cat > file` / `cat >> file`       | `fx_save_stdin` / `fx_append_stdin` |
//! | `cat > /dev/null`                  | `fx_drain_stdin`                    |
//! | `printf text >> file`              | `fx_append <path> <s>`              |
//! | `touch file`, `[ -f file ]`        | `fx_touch <path>`, `(fx_exists <p>)`|
//! | `case "$*" in *pat*)`              | `$all -clike '*pat*'`               |
//!
//! Every path and every text with a double quote or a non-ASCII character
//! goes into a body through [`ps_path`] / [`ps_str`]: the body travels in
//! one double-quoted `cmd.exe` argument, so it never holds a raw `"`, and
//! the `.cmd` file stays ASCII. `%` is escaped for `cmd.exe` here.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use broscribe_platform::{HostPlatform, HotkeyPermissions, SettingsPane, SystemSettingsOpener};

/// Fixture setup and cleanup must never follow the caller's profile or library.
pub(crate) fn test_paths(root: &Path) -> broscribe_platform::ResolvedPaths {
    let paths = broscribe_platform::fakes::FakePaths::new(root);
    broscribe_platform::paths::resolve_paths_from(&paths, |_| None).unwrap()
}

/// Fail the index update after a canonical meeting write, on any platform.
pub(crate) fn reject_meeting_index_updates(library: &broscribe_core::Library) {
    rusqlite::Connection::open(broscribe_core::index::Index::path(library.root()))
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER reject_update BEFORE INSERT ON meetings
             BEGIN SELECT RAISE(FAIL, 'synthetic index failure'); END;",
        )
        .unwrap();
}

pub(crate) fn admission(data_dir: &Path) -> std::sync::Arc<broscribe_core::maintenance::ModeLease> {
    std::sync::Arc::new(
        broscribe_core::maintenance::ModeLease::acquire(data_dir, std::time::Duration::ZERO)
            .unwrap(),
    )
}

/// Synthetic profiles are explicit overrides, even on native test hosts.
pub(crate) fn app_init(
    mut paths: broscribe_platform::ResolvedPaths,
    config: broscribe_core::config::Config,
    library: broscribe_core::Library,
    cli: PathBuf,
) -> crate::state::AppStateInit {
    paths.data_dir_overridden = true;
    let admission = admission(&paths.data_dir);
    crate::state::AppStateInit::new(paths, config, library, cli, admission).unwrap()
}

/// Isolated `TempDir` + `AppState` rooted under `dir/{lib,data,cache}` for activity tests.
pub(crate) fn activity_state(
    cx: &mut gpui::TestAppContext,
) -> (tempfile::TempDir, gpui::Entity<crate::state::AppState>) {
    use gpui::AppContext as _;

    let dir = tempfile::tempdir().unwrap();
    let lib = broscribe_core::Library::open(dir.path().join("lib")).unwrap();
    let data_dir = dir.path().join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    let paths = broscribe_platform::ResolvedPaths {
        data_dir: data_dir.clone(),
        cache_dir: dir.path().join("cache"),
        default_library_dir: dir.path().join("lib"),
        data_dir_overridden: true,
        data_dir_from_env: None,
        library_from_env: None,
    };
    let init = app_init(
        paths,
        broscribe_core::config::Config::default(),
        lib,
        PathBuf::from("/bin/true"),
    );
    let state = cx.new(|cx| crate::state::AppState::new(init, cx));
    (dir, state)
}

/// [`app_init`] backed by an in-process [`crate::jobs::CliRunner`] fake handler.
pub(crate) fn app_init_fake(
    paths: broscribe_platform::ResolvedPaths,
    config: broscribe_core::config::Config,
    library: broscribe_core::Library,
    handler: impl FakeCliFn,
) -> crate::state::AppStateInit {
    let cli = paths.data_dir.join("fake-cli");
    let mut init = app_init(paths, config, library, cli);
    init.cli = init.cli.with_fake(handler);
    init
}

/// Enter Meetings explicitly in fixtures that exercise that route.
pub(crate) fn open_meetings(
    state: &gpui::Entity<crate::state::AppState>,
    cx: &mut gpui::TestAppContext,
) {
    state.update(cx, |state, cx| {
        state.navigate(crate::state::Route::Meetings, cx)
    });
}

pub(crate) fn runner(cli: PathBuf, library: PathBuf) -> crate::jobs::CliRunner {
    let mut paths = test_paths(&library);
    paths.data_dir_overridden = true;
    let admission = std::sync::Arc::new(
        broscribe_core::maintenance::ModeLease::acquire(&paths.data_dir, std::time::Duration::ZERO)
            .unwrap(),
    );
    crate::jobs::CliRunner::new(cli, library, &paths, admission).unwrap()
}

/// A [`crate::jobs::CliRunner`] backed by an in-process fake handler.
pub(crate) fn fake_runner(library: PathBuf, handler: impl FakeCliFn) -> crate::jobs::CliRunner {
    runner(library.join("fake-cli"), library).with_fake(handler)
}

pub(crate) use crate::jobs::{FakeCliFn, cli_result_json, cli_result_raw};

type TransportHandler = Box<
    dyn Fn(broscribe_ipc::Call) -> Result<serde_json::Value, broscribe_ipc::IpcError> + Send + Sync,
>;

/// Reusable test [`crate::daemon::Transport`] for detached, unreachable and
/// recording fakes (specialized stateful scripts keep their own struct).
pub(crate) struct FakeTransport {
    subscribe_err: Option<broscribe_ipc::IpcError>,
    calls: std::sync::Mutex<Vec<broscribe_ipc::Call>>,
    on_call: TransportHandler,
}

impl FakeTransport {
    /// Detached client whose tests expect no RPC calls.
    pub(crate) fn no_calls() -> std::sync::Arc<Self> {
        Self::with_handler(|call| panic!("unexpected daemon call: {call:?}"))
    }

    /// Transport where both `subscribe` and `call` return the given IPC error.
    pub(crate) fn unreachable(code: &str, message: &str) -> std::sync::Arc<Self> {
        let err = broscribe_ipc::IpcError::new(code, message);
        let call_err = err.clone();
        std::sync::Arc::new(Self {
            subscribe_err: Some(err),
            calls: std::sync::Mutex::new(Vec::new()),
            on_call: Box::new(move |_| Err(call_err.clone())),
        })
    }

    /// Detached client that records calls and answers every call with `reply`.
    pub(crate) fn ok(reply: serde_json::Value) -> std::sync::Arc<Self> {
        Self::with_handler(move |_| Ok(reply.clone()))
    }

    /// Client whose `subscribe` fails with `unused` and whose `call` returns `reply`.
    pub(crate) fn silent_ok(reply: serde_json::Value) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            subscribe_err: Some(broscribe_ipc::IpcError::new(
                "unused",
                "events are delivered by the test",
            )),
            calls: std::sync::Mutex::new(Vec::new()),
            on_call: Box::new(move |_| Ok(reply.clone())),
        })
    }

    /// Detached client whose `call` fails with the given IPC error.
    pub(crate) fn err(code: &str, message: &str) -> std::sync::Arc<Self> {
        let err = broscribe_ipc::IpcError::new(code, message);
        Self::with_handler(move |_| Err(err.clone()))
    }

    /// Detached client that records calls and delegates each reply to `handler`.
    pub(crate) fn with_handler(
        handler: impl Fn(broscribe_ipc::Call) -> Result<serde_json::Value, broscribe_ipc::IpcError>
        + Send
        + Sync
        + 'static,
    ) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            subscribe_err: None,
            calls: std::sync::Mutex::new(Vec::new()),
            on_call: Box::new(handler),
        })
    }

    pub(crate) fn calls(&self) -> Vec<broscribe_ipc::Call> {
        self.calls.lock().unwrap().clone()
    }

    pub(crate) fn clear_calls(&self) {
        self.calls.lock().unwrap().clear();
    }
}

impl crate::daemon::Transport for FakeTransport {
    fn subscribe(&self) -> Result<Box<dyn crate::daemon::EventStream>, broscribe_ipc::IpcError> {
        match &self.subscribe_err {
            Some(err) => Err(err.clone()),
            None => unreachable!("detached fake transport does not subscribe"),
        }
    }

    fn call(
        &self,
        call: broscribe_ipc::Call,
    ) -> Result<serde_json::Value, broscribe_ipc::IpcError> {
        self.calls.lock().unwrap().push(call.clone());
        (self.on_call)(call)
    }
}

fn is_teardown_io_error(path: &Path, err: &std::io::Error) -> bool {
    err.kind() == std::io::ErrorKind::NotFound
        || path.parent().is_some_and(|parent| {
            matches!(
                std::fs::metadata(parent),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound
            )
        })
}

/// Append `line` + `\n` to a test log file; see [`append_log_bytes`].
pub(crate) fn append_log_line(path: &Path, line: &str) {
    append_log_bytes(path, line.as_bytes());
}

/// Append raw `bytes` + `\n` to a test log file, ignoring `NotFound` (or a
/// removed parent directory) when the owning test's `TempDir` has already
/// been dropped while a detached task finished. Genuine write/permission
/// errors while the fixture directory still exists panic immediately.
pub(crate) fn append_log_bytes(path: &Path, bytes: &[u8]) {
    use std::io::Write as _;
    let mut f = match std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        Ok(f) => f,
        Err(err) if is_teardown_io_error(path, &err) => return,
        Err(err) => panic!("failed to open test log {}: {err}", path.display()),
    };
    if let Err(err) = f.write_all(bytes).and_then(|()| f.write_all(b"\n")) {
        if is_teardown_io_error(path, &err) {
            return;
        }
        panic!("failed to write test log {}: {err}", path.display());
    }
}
/// The file a fixture written at `stem` is run from: `stem` on Unix,
/// `stem.cmd` on Windows (Windows runs a script by its extension).
pub(crate) fn native_cli_path(stem: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let mut path = stem.as_os_str().to_owned();
        path.push(".cmd");
        PathBuf::from(path)
    }
    #[cfg(not(windows))]
    {
        stem.to_path_buf()
    }
}

/// Writes a synthetic CLI at [`native_cli_path`]`(stem)` and returns that
/// path. `sh` is everything after `#!/bin/sh\n` of the Unix script (written
/// verbatim); `ps` is the one-line PowerShell body of the
/// Windows fixture, which ends with exit code 0 unless it exits itself.
pub(crate) fn write_cli(stem: &Path, sh: &str, ps: &str) -> PathBuf {
    let path = native_cli_path(stem);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    #[cfg(unix)]
    {
        let _ = ps;
        broscribe_platform::fakes::write_script(&path, format!("#!/bin/sh\n{sh}"));
    }
    #[cfg(windows)]
    {
        let _ = sh;
        std::fs::write(&path, windows_cmd(ps)).unwrap();
    }
    path
}

/// The PowerShell helpers every Windows body runs after (one line).
#[cfg(windows)]
const PS_PRELUDE: &str = concat!(
    "$ErrorActionPreference='Stop';",
    "$n=[int]$env:BROSCRIBE_FIXTURE_ARGC;",
    "$argv=[string[]]@(for($i=1;$i -le $n;$i++){[string][Environment]::GetEnvironmentVariable('BROSCRIBE_FIXTURE_ARG'+$i)});",
    "$all=$argv -join ' ';",
    "$fx_utf8=New-Object System.Text.UTF8Encoding $false;",
    "$fx_in=[Console]::OpenStandardInput();",
    "$fx_out=[Console]::OpenStandardOutput();",
    "$fx_err=[Console]::OpenStandardError();",
    "function fx_arg([int]$k){if($k -ge 1 -and $k -le $argv.Count){$argv[$k-1]}else{''}};",
    "function fx_words([int[]]$k){@(foreach($j in $k){fx_arg $j}) -join ' '};",
    "function fx_write($s,[byte[]]$b){$s.Write($b,0,$b.Length);$s.Flush()};",
    "function fx_bytes([byte[]]$b){fx_write $fx_out $b};",
    "function fx_ebytes([byte[]]$b){fx_write $fx_err $b};",
    "function fx_print([string]$t){fx_write $fx_out ($fx_utf8.GetBytes($t))};",
    "function fx_echo([string]$t){fx_print ($t+[char]10)};",
    "function fx_eprint([string]$t){fx_write $fx_err ($fx_utf8.GetBytes($t))};",
    "function fx_eecho([string]$t){fx_eprint ($t+[char]10)};",
    "function fx_cat([string]$p){fx_write $fx_out ([IO.File]::ReadAllBytes($p))};",
    "function fx_copy_stdin{$fx_in.CopyTo($fx_out);$fx_out.Flush()};",
    "function fx_drain_stdin{$fx_in.CopyTo([IO.Stream]::Null)};",
    "function fx_to_file([string]$p,$m){$f=New-Object IO.FileStream $p,$m,([IO.FileAccess]::Write);try{$fx_in.CopyTo($f)}finally{$f.Close()}};",
    "function fx_save_stdin([string]$p){fx_to_file $p ([IO.FileMode]::Create)};",
    "function fx_append_stdin([string]$p){fx_to_file $p ([IO.FileMode]::Append)};",
    "function fx_append([string]$p,[string]$t){[IO.File]::AppendAllText($p,$t,$fx_utf8)};",
    "function fx_touch([string]$p){fx_append $p ''};",
    "function fx_exists([string]$p){[IO.File]::Exists($p)};",
);

/// The `.cmd` file running `body`: its arguments, as `cmd.exe` received
/// them from the caller's quoting, each in a process-local variable, then
/// PowerShell's exit code as its own.
#[cfg(windows)]
fn windows_cmd(body: &str) -> String {
    let body = body.trim().trim_end_matches(';');
    let script = if body.is_empty() {
        format!("{PS_PRELUDE}exit 0")
    } else {
        format!("{PS_PRELUDE}{body};exit 0")
    }
    .replace('%', "%%");
    assert!(
        script.is_ascii() && !script.contains(['"', '\r', '\n']),
        "a Windows fixture body is one ASCII line without a raw double quote \
         (use ps_str/ps_path): {body}"
    );
    let run = format!(
        "\"%SystemRoot%\\System32\\WindowsPowerShell\\v1.0\\powershell.exe\" \
         -NoLogo -NoProfile -NonInteractive -Command \"{script}\""
    );
    // cmd.exe reads at most 8191 characters per line.
    assert!(run.len() < 8000, "Windows fixture body too long: {body}");
    let lines = [
        "@echo off",
        "setlocal DisableDelayedExpansion",
        "set BROSCRIBE_FIXTURE_ARGC=0",
        ":fixture_arg",
        "if [%1]==[] goto fixture_run",
        "set /a BROSCRIBE_FIXTURE_ARGC+=1",
        "set \"BROSCRIBE_FIXTURE_ARG%BROSCRIBE_FIXTURE_ARGC%=%~1\"",
        "shift",
        "goto fixture_arg",
        ":fixture_run",
        &run,
        "exit /b %ERRORLEVEL%",
    ];
    let mut cmd = lines.join("\r\n");
    cmd.push_str("\r\n");
    cmd
}

/// `text` as a PowerShell expression without a raw `"` and in ASCII:
/// quoted runs of plain ASCII, other characters as `[char]` codes.
pub(crate) fn ps_str(text: &str) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut run = String::new();
    for unit in text.encode_utf16() {
        match char::from_u32(u32::from(unit)) {
            Some(c) if (' '..='~').contains(&c) && c != '"' => {
                if c == '\'' {
                    run.push('\'');
                }
                run.push(c);
            }
            _ => {
                if !run.is_empty() {
                    parts.push(format!("'{}'", std::mem::take(&mut run)));
                }
                parts.push(format!("[string][char]{unit}"));
            }
        }
    }
    if !run.is_empty() || parts.is_empty() {
        parts.push(format!("'{run}'"));
    }
    format!("({})", parts.join("+"))
}

/// `path` as a PowerShell expression ([`ps_str`]).
pub(crate) fn ps_path(path: &Path) -> String {
    ps_str(path.to_str().expect("a fixture path is Unicode"))
}

thread_local! {
    /// The buffer [`LogCapture`] fills on this thread, if one is active.
    static CAPTURE: std::cell::RefCell<Option<std::sync::Arc<std::sync::Mutex<Vec<u8>>>>> =
        const { std::cell::RefCell::new(None) };
}

/// What the calling thread logs while the guard of [`LogCapture::start`]
/// lives, as plain text (every level, no colours): for tests that check
/// what reaches the log and what never does.
///
/// One global subscriber, installed once for the test binary, writes each
/// event to the buffer of the thread that emitted it and drops it on any
/// other thread. Its filter is evaluated per event, so `tracing`'s
/// process-wide callsite cache can't hide an event from a capture that
/// started while another test thread first hit the same callsite.
pub(crate) struct LogCapture(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

/// Ends a [`LogCapture`] on its thread when dropped.
pub(crate) struct LogCaptureGuard(Option<std::sync::Arc<std::sync::Mutex<Vec<u8>>>>);

impl Drop for LogCaptureGuard {
    fn drop(&mut self) {
        let previous = self.0.take();
        CAPTURE.with(|capture| *capture.borrow_mut() = previous);
    }
}

/// Writes to the emitting thread's [`CAPTURE`], if any.
struct ThreadWriter;

impl std::io::Write for ThreadWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        CAPTURE.with(|capture| {
            if let Some(buffer) = capture.borrow().as_ref() {
                buffer.lock().unwrap().extend_from_slice(bytes);
            }
        });
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl LogCapture {
    pub(crate) fn start() -> (Self, LogCaptureGuard) {
        static INSTALL: std::sync::Once = std::sync::Once::new();
        INSTALL.call_once(|| {
            use tracing_subscriber::Layer as _;
            use tracing_subscriber::layer::SubscriberExt as _;
            // Asked per event (`sometimes`), never cached per callsite.
            let capturing = tracing_subscriber::filter::dynamic_filter_fn(|_, _| {
                CAPTURE.with(|capture| capture.borrow().is_some())
            })
            .with_callsite_filter(|_| tracing::subscriber::Interest::sometimes());
            let layer = tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_writer(|| ThreadWriter)
                .with_filter(capturing);
            tracing::subscriber::set_global_default(tracing_subscriber::registry().with(layer))
                .expect("no other global subscriber in the app's tests");
        });
        let buffer = std::sync::Arc::default();
        let previous =
            CAPTURE.with(|capture| capture.replace(Some(std::sync::Arc::clone(&buffer))));
        (Self(buffer), LogCaptureGuard(previous))
    }

    pub(crate) fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

/// The bounds of the painted element whose ID is `id`, if any.
pub(crate) fn bounds_of(
    vcx: &mut gpui::VisualTestContext,
    id: &str,
) -> Option<gpui::Bounds<gpui::Pixels>> {
    vcx.update(|window, cx| {
        window.draw(cx).clear(cx);
        gpui::base::test_support::snapshots(window)
            .into_iter()
            .find(|node| {
                node.path()
                    .last()
                    .is_some_and(|last| last.to_string() == id)
            })
            .map(|node| node.bounds())
    })
}

/// Clicks the centre of the painted element `id`.
pub(crate) fn click_id(vcx: &mut gpui::VisualTestContext, id: &str) {
    let bounds = bounds_of(vcx, id).unwrap_or_else(|| panic!("{id} not painted"));
    vcx.simulate_click(bounds.center(), gpui::Modifiers::none());
    vcx.run_until_parked();
}

/// A synthetic profile with `edit` applied and saved, as the app opens it.
pub(crate) fn dictation_state(
    cx: &mut gpui::TestAppContext,
    dir: &Path,
    edit: impl FnOnce(&mut broscribe_core::config::Config),
) -> gpui::Entity<crate::state::AppState> {
    use gpui::AppContext as _;
    let paths = crate::test_support::test_paths(dir);
    let mut config = broscribe_core::config::Config::default();
    config
        .setup
        .completed_steps
        .push(crate::views::setup::ASSISTANT_DONE.into());
    edit(&mut config);
    config.save(&paths.data_dir).unwrap();
    let library = broscribe_core::Library::open(dir.join("lib")).unwrap();
    let cli = native_cli_path(&dir.join("no-such-cli"));
    cx.new(|cx| crate::state::AppState::new(app_init(paths, config, library, cli), cx))
}

/// A synthetic macOS privacy list. Opening or requesting never grants access.
#[derive(Default)]
pub(crate) struct DictationPrivacy {
    pub permissions: Mutex<HotkeyPermissions>,
    pub app: Mutex<Option<PathBuf>>,
    pub requests: Mutex<Vec<SettingsPane>>,
}

impl SystemSettingsOpener for DictationPrivacy {
    fn host_platform(&self) -> HostPlatform {
        HostPlatform::MacOs
    }

    fn supports(&self, pane: SettingsPane) -> bool {
        matches!(
            pane,
            SettingsPane::InputMonitoring | SettingsPane::Accessibility | SettingsPane::Microphone
        )
    }

    fn permission_app(&self) -> Option<PathBuf> {
        self.app.lock().unwrap().clone()
    }

    fn request_and_open(&self, pane: SettingsPane) -> broscribe_platform::Result<()> {
        self.requests.lock().unwrap().push(pane);
        self.open(pane)
    }

    fn open(&self, pane: SettingsPane) -> broscribe_platform::Result<()> {
        assert!(self.supports(pane));
        Ok(())
    }
}

/// Shares a fake hotkey monitor between the controller and the test.
pub(crate) struct SharedMonitor(
    pub Arc<broscribe_platform::fakes::FakeGlobalHotkeyMonitor>,
    pub Arc<DictationPrivacy>,
);

impl broscribe_platform::GlobalHotkeyMonitor for SharedMonitor {
    fn capabilities(&self) -> broscribe_platform::HotkeyCapabilities {
        broscribe_platform::HotkeyCapabilities {
            requires_input_monitoring: true,
            requires_accessibility_for_paste: true,
            ..self.0.capabilities()
        }
    }

    fn permissions(&self) -> broscribe_platform::HotkeyPermissions {
        *self.1.permissions.lock().unwrap()
    }

    fn start(
        &self,
        bindings: broscribe_platform::HotkeyBindings,
        on_event: broscribe_platform::HotkeyCallback,
    ) -> broscribe_platform::Result<(
        Box<dyn broscribe_platform::HotkeySubscription>,
        broscribe_platform::HotkeyRegistrationReport,
    )> {
        self.0.start(bindings, on_event)
    }
}

/// An overlay that can float a popup and may have a camera notch.
#[derive(Default)]
pub(crate) struct FakeOverlay {
    pub panel: bool,
    pub placement: std::cell::Cell<Option<broscribe_platform::overlay::DictationOverlayPlacement>>,
    pub notch: std::cell::Cell<bool>,
    /// What a keyboard request gets; `None` is a panel that becomes key.
    pub focus: std::cell::Cell<Option<broscribe_platform::overlay::OverlayFocus>>,
    /// How often the keyboard was handed back.
    pub returned: std::cell::Cell<usize>,
}

struct FakePresence;
impl broscribe_platform::overlay::OverlayPresence for FakePresence {}

impl broscribe_platform::overlay::RecordingOverlay for FakeOverlay {
    fn capability(&self) -> broscribe_platform::overlay::OverlayCapability {
        if self.panel {
            broscribe_platform::overlay::OverlayCapability::NonactivatingPanel
        } else {
            broscribe_platform::overlay::OverlayCapability::Standard
        }
    }

    fn notch_geometry_at_pointer(&self) -> Option<broscribe_platform::overlay::NotchGeometry> {
        use broscribe_platform::overlay::{NotchGeometry, OverlayRect};
        self.notch.get().then(|| NotchGeometry {
            screen_frame: OverlayRect::new(0., 0., 1512., 982.),
            notch_rect: OverlayRect::new(656., 950., 200., 32.),
            top_inset: 32.,
        })
    }

    fn present_dictation_popup(
        &self,
        _: &dyn broscribe_platform::overlay::HasWindowHandle,
        placement: broscribe_platform::overlay::DictationOverlayPlacement,
    ) -> broscribe_platform::Result<Box<dyn broscribe_platform::overlay::OverlayPresence>> {
        self.placement.set(Some(placement));
        Ok(Box::new(FakePresence))
    }

    fn reposition_dictation_popup(
        &self,
        _: &dyn broscribe_platform::overlay::HasWindowHandle,
        _: broscribe_platform::overlay::DictationOverlayPlacement,
    ) -> broscribe_platform::Result<()> {
        Ok(())
    }

    fn focus_for_user_request(
        &self,
        _: &dyn broscribe_platform::overlay::HasWindowHandle,
    ) -> broscribe_platform::Result<broscribe_platform::overlay::OverlayFocus> {
        Ok(self
            .focus
            .get()
            .unwrap_or(broscribe_platform::overlay::OverlayFocus::Native))
    }

    fn return_user_focus(
        &self,
        _: &dyn broscribe_platform::overlay::HasWindowHandle,
    ) -> broscribe_platform::Result<bool> {
        self.returned.set(self.returned.get() + 1);
        Ok(true)
    }
}

/// The fakes behind a test's dictation controller.
pub(crate) struct DictationFakes {
    pub controller: gpui::Entity<crate::dictation::DictationController>,
    pub privacy: Arc<DictationPrivacy>,
    pub monitor: std::sync::Arc<broscribe_platform::fakes::FakeGlobalHotkeyMonitor>,
    pub output: std::sync::Arc<broscribe_platform::fakes::FakeDictationOutput>,
    pub cues: std::sync::Arc<broscribe_platform::fakes::FakeCuePlayer>,
    pub link: std::sync::Arc<crate::dictation::link::FakeLink>,
}

/// A synthetic app in front, as a shortcut would find it.
pub(crate) fn fake_target() -> broscribe_platform::TargetApp {
    broscribe_platform::TargetApp {
        pid: 4242,
        bundle_id: Some("org.example.notes".into()),
        window_id: Some(7),
        app_name: "Example Notes".into(),
        secure_input: false,
    }
}

/// Attaches a dictation controller on fakes (macOS defaults) to `state`.
pub(crate) fn attach_dictation(
    state: &gpui::Entity<crate::state::AppState>,
    overlay: std::rc::Rc<FakeOverlay>,
    cx: &mut gpui::TestAppContext,
) -> DictationFakes {
    use broscribe_platform::fakes::{FakeCuePlayer, FakeDictationOutput, FakeGlobalHotkeyMonitor};
    use gpui::AppContext as _;
    let monitor = Arc::new(FakeGlobalHotkeyMonitor::default());
    let privacy = Arc::new(DictationPrivacy::default());
    let output = Arc::new(FakeDictationOutput::new(fake_target()));
    let cues = Arc::new(FakeCuePlayer::default());
    let link = Arc::new(crate::dictation::link::FakeLink::default());
    let platform = crate::dictation::DictationPlatform {
        monitor: Box::new(SharedMonitor(monitor.clone(), privacy.clone())),
        settings: privacy.clone(),
        output: output.clone(),
        cues: cues.clone(),
        overlay,
        link: link.clone(),
        host: broscribe_platform::HostPlatform::MacOs,
    };
    let controller =
        cx.new(|cx| crate::dictation::DictationController::new(state.clone(), platform, cx));
    state.update(cx, |state, _| state.attach_dictation(controller.clone()));
    cx.run_until_parked();
    DictationFakes {
        controller,
        privacy,
        monitor,
        output,
        cues,
        link,
    }
}

/// Saves a synthetic dictation to the profile's Recent, as the agent does.
pub(crate) fn save_recent(
    data_dir: &Path,
    text: &str,
    target_app: Option<&str>,
    original: Option<(&str, &str, &str)>,
) -> broscribe_core::dictation::DictationEntry {
    use broscribe_core::dictation::{
        DictationDeliveryRecord, DictationEntry, DictationId, DictationStore,
    };
    let entry = DictationEntry {
        schema_version: DictationEntry::SCHEMA_VERSION,
        id: DictationId::generate(),
        created_at: chrono::Local::now().fixed_offset(),
        target_app: target_app.map(str::to_owned),
        text: text.into(),
        original_text: original.map(|(text, _, _)| text.to_owned()),
        source_language: original.map(|(_, source, _)| source.to_owned()),
        target_language: original.map(|(_, _, target)| target.to_owned()),
        ai_rewritten: false,
        audio_file: None,
        audio_expires_at: None,
        outcome: DictationDeliveryRecord::SavedOnly { reason: None },
    };
    DictationStore::new(data_dir)
        .append(entry, None, chrono::Local::now().fixed_offset())
        .unwrap()
}

/// `models` is on a disk of its own, with less room than the one above it.
pub(crate) struct ModelsVolume;

impl broscribe_platform::SystemInfo for ModelsVolume {
    fn chip(&self) -> String {
        String::new()
    }
    fn memory_bytes(&self) -> u64 {
        16 << 30
    }
    fn free_disk_bytes(&self, path: &std::path::Path) -> broscribe_core::Result<u64> {
        let models = path.ends_with("models");
        Ok(if models { 900_000_000 } else { 10_000_000_000 })
    }
    fn cpu_cores(&self) -> usize {
        4
    }
}
