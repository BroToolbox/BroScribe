//! The `broscribe` command line. A library so tests run commands in process
//! with injected dependencies (fake models, temporary folders); `main.rs` only
//! wires the native platform.
//!
//! Output contract: command results go to `out` (human text, or one JSON
//! document under `--json`); progress and notes go to stderr. Errors are a
//! line on `err`, or `{"error":{"code","message"}}` on `out` under `--json`;
//! the exit code is 1 for command errors and 2 for usage errors.

use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use broscribe_core::config::{Config, Profile};
use broscribe_core::{Error, Library, Result};
use broscribe_models::llm::SearchPaths;
use broscribe_models::{ExecutionContext, ModelProvider, ModelSet, SpeakerEmbedder, Vad};
use broscribe_platform::paths::{ENV_DATA_DIR, ENV_LIBRARY, resolve_paths_from};
use broscribe_platform::{
    AppPaths, DecoderChain, MicCapture, ProcessProbe, ResolvedPaths, SecretStore,
};

mod args;
mod cli;
mod cmd;
pub mod mcp;
mod query;

pub use cmd::update::UpdateDeps;

/// Every static top-level CLI command paired with its immediate subcommands
/// (sorted, excluding clap's synthetic `"help"`). Used by `broscribe-app`
/// tests to keep the failure log's operation allowlist aligned with the CLI.
#[cfg(any(test, feature = "test-support"))]
pub fn cli_operations() -> Vec<(String, Vec<String>)> {
    use clap::CommandFactory as _;

    let mut ops: Vec<(String, Vec<String>)> = cli::Cli::command()
        .get_subcommands()
        .filter(|cmd| cmd.get_name() != "help")
        .map(|cmd| {
            let mut subs: Vec<String> = cmd
                .get_subcommands()
                .filter(|sub| sub.get_name() != "help")
                .map(|sub| sub.get_name().to_owned())
                .collect();
            subs.sort();
            (cmd.get_name().to_owned(), subs)
        })
        .collect();
    ops.sort_by(|a, b| a.0.cmp(&b.0));
    ops
}

/// Everything a command needs from the outside world.
pub struct Deps {
    pub paths: Box<dyn AppPaths>,
    pub models: Box<dyn ModelProvider>,
    pub decoder: DecoderChain,
    pub process: Box<dyn ProcessProbe>,
    /// Microphone for `audio devices`, `setup voice --mic` and `setup try`.
    pub mic: Box<dyn MicCapture>,
    /// API keys of enabled providers (remote text embedding).
    pub secrets: std::sync::Arc<dyn SecretStore>,
    /// Explicit integration sign-in only; never used by background refresh.
    pub browser: std::sync::Arc<dyn broscribe_platform::BrowserLauncher>,
    pub autostart: Box<dyn broscribe_platform::Autostart>,
    pub agent_instance: Box<dyn broscribe_platform::AgentInstanceProbe>,
    /// This CLI, the home folder and the agent CLIs (`agents`, `mcp enable`).
    pub agents: AgentEnv,
    /// Process-tree containment and TLS trust of every provider, agent-CLI
    /// probe, model list and model download the commands run.
    pub execution: ExecutionContext,
    /// Native installation verification and injectable release transport.
    pub updates: UpdateDeps,
    /// The wall clock commands read "now" from (relative dates and the
    /// continuations bound to them).
    pub clock: WallClock,
    /// Optional override for `daemon stop` wait budgets (tests); `None` uses
    /// the production default (`15 s`). When `Some`, `daemon stop` also zeroes
    /// `LOGIN_MANAGER_TIMEOUT` so tests with instant fake autostart managers
    /// do not reserve the production login-manager query timeout.
    pub daemon_stop_wait: Option<std::time::Duration>,
}

impl Deps {
    /// Isolated fake dependencies rooted at `root` for in-process CLI tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn fake(root: &Path) -> Self {
        use broscribe_models::fakes::FakeModelProvider;
        use broscribe_platform::fakes::{
            FakeAgentInstanceProbe, FakeAutostart, FakeBrowserLauncher, FakeMicCapture, FakePaths,
            FakeProcessProbe, FakeProcessTreeControl, FakeSecretStore, FakeTrustStore,
        };
        use broscribe_updates::{BodySink, Cancel, FetchOutcome, FetchRequest, Transport};

        struct EmptyUpdateTransport;
        impl Transport for EmptyUpdateTransport {
            fn fetch_with(
                &self,
                request: &FetchRequest<'_>,
                _sink: &mut dyn BodySink,
                _cancel: &Cancel,
            ) -> Result<FetchOutcome> {
                if request.url == broscribe_core::config::RELEASE_FEED {
                    return Err(Error::NotFound(
                        "the latest release has no update envelope".into(),
                    ));
                }
                if request.url == broscribe_core::config::NIGHTLY_RELEASE_FEED {
                    return Err(Error::NotFound(
                        "the nightly pre-release has no update envelope".into(),
                    ));
                }
                Err(Error::Service {
                    code: broscribe_updates::codes::TRANSFER_FAILED,
                    message: "the server answered 404".into(),
                })
            }
        }

        Self {
            paths: Box::new(FakePaths::new(root)),
            models: Box::new(FakeModelProvider::default()),
            decoder: DecoderChain::default(),
            process: Box::new(FakeProcessProbe::new(std::process::id())),
            mic: Box::new(FakeMicCapture::new(16_000)),
            secrets: std::sync::Arc::new(FakeSecretStore::default()),
            browser: std::sync::Arc::new(FakeBrowserLauncher::default()),
            autostart: Box::new(FakeAutostart::default()),
            agent_instance: Box::new(FakeAgentInstanceProbe::default()),
            agents: AgentEnv::isolated(root),
            execution: ExecutionContext::new(
                std::sync::Arc::new(FakeProcessTreeControl::default()),
                std::sync::Arc::new(FakeTrustStore::default()),
            ),
            updates: UpdateDeps::with_transport(
                std::sync::Arc::new(broscribe_platform::update::FakeUpdatePlatform::new(
                    root.join("install"),
                    "synthetic-test-target",
                )),
                std::sync::Arc::new(EmptyUpdateTransport),
            ),
            clock: system_clock(),
            daemon_stop_wait: None,
        }
    }
}

/// A per-`Deps` wall clock: the system's, or one a test controls. Never
/// process-global time or environment changes.
#[derive(Clone, Default)]
pub enum WallClock {
    #[default]
    System,
    Custom(std::sync::Arc<dyn Fn() -> chrono::DateTime<chrono::Utc> + Send + Sync>),
}

impl WallClock {
    /// A clock the caller controls (tests: fixed or stepped instants).
    pub fn custom(
        now: std::sync::Arc<dyn Fn() -> chrono::DateTime<chrono::Utc> + Send + Sync>,
    ) -> Self {
        WallClock::Custom(now)
    }

    pub fn now(&self) -> chrono::DateTime<chrono::Utc> {
        match self {
            WallClock::System => chrono::Utc::now(),
            WallClock::Custom(now) => now(),
        }
    }
}

/// The system wall clock (production `Deps`).
pub fn system_clock() -> WallClock {
    WallClock::System
}

/// Environment source offered to vendor agent CLIs; only the allow-listed
/// subset (`llm::process::child_env`) reaches child processes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgentVars {
    /// Read from the current process only when a vendor command runs.
    Process,
    /// Explicit environment for tests (an empty list never inherits host vars).
    Explicit(Vec<(OsString, OsString)>),
}

/// What `agents …` and `mcp enable|disable|status` work with. Injected so
/// tests use a temporary home, fake agent executables and an empty
/// environment, never the user's real registrations.
#[derive(Clone)]
pub struct AgentEnv {
    /// This CLI's canonical path: what the link, the skill and MCP
    /// registrations record.
    pub cli: PathBuf,
    /// Home folder (`~/.local/bin`, `~/.agents/skills`, `~/.claude/skills`);
    /// `None` when unknown (those commands then fail).
    pub home: Option<PathBuf>,
    /// Where `claude`, `codex` and `gemini` are looked for, and the agent
    /// CLIs of `providers list|test|models`.
    pub search: SearchPaths,
    /// Environment offered to agent CLIs; only the allow-listed part
    /// (`llm::process::child_env`) reaches them.
    pub vars: AgentVars,
    /// Facts of the running installation for About and durable CLI, skill
    /// and MCP registration. Tests inject their own installation facts.
    pub about: std::sync::Arc<dyn broscribe_platform::about::PlatformAboutReader>,
    pub uninstall: std::sync::Arc<dyn broscribe_platform::uninstall::DesktopUninstall>,
    /// Directory links of agent skill folders (symlinks; junctions on
    /// Windows).
    pub links: std::sync::Arc<dyn broscribe_platform::DirLink>,
    /// How long `app permissions` waits for the running desktop app.
    pub handoff_timeout: std::time::Duration,
}

impl AgentEnv {
    /// The running process: `cli` canonicalized (on Windows without the
    /// `\\?\` prefix when the plain path means the same file:
    /// [`broscribe_platform::plain_verbatim`]), `HOME`, the usual agent
    /// install folders and lazy process environment access.
    pub fn from_process(cli: PathBuf) -> Self {
        Self {
            cli: std::fs::canonicalize(&cli)
                .map(|c| broscribe_platform::plain_verbatim(&c))
                .unwrap_or(cli),
            home: std::env::home_dir(),
            search: SearchPaths::from_env(),
            vars: AgentVars::Process,
            uninstall: std::sync::Arc::new(broscribe_platform_native::uninstall::NativeUninstall),
            links: broscribe_platform_native::NativePlatform::dir_link(),
            handoff_timeout: broscribe_platform::shell::HANDOFF_TIMEOUT,
            about: broscribe_platform_native::NativePlatform::about_reader(env!(
                "CARGO_PKG_VERSION"
            )),
        }
    }

    /// Nothing outside `root`: home `root/home`, CLI `root/bin/broscribe`, no
    /// agent search folders and an empty environment (tests).
    #[cfg(any(test, feature = "test-support"))]
    pub fn isolated(root: &Path) -> Self {
        use broscribe_platform::about::{
            FakeAboutReader, InspectedInstallation, Packaging, SealState, SignatureFacts,
            SignatureKind, collect_about,
        };
        Self {
            cli: root.join("bin").join("broscribe"),
            home: Some(root.join("home")),
            search: SearchPaths::default(),
            vars: AgentVars::Explicit(Vec::new()),
            uninstall: std::sync::Arc::new(
                broscribe_platform::uninstall::FakeDesktopUninstall::default(),
            ),
            links: std::sync::Arc::new(broscribe_platform::fakes::FakeDirLink::default()),
            handoff_timeout: broscribe_platform::shell::HANDOFF_TIMEOUT,
            about: std::sync::Arc::new(FakeAboutReader::new(collect_about(
                env!("CARGO_PKG_VERSION"),
                InspectedInstallation {
                    packaging: Packaging::Unbundled,
                    resources: None,
                    location_notes: Vec::new(),
                    bundle: None,
                    signature: SignatureFacts::without_notarization(
                        SignatureKind::Unknown {
                            reason: "synthetic fixture".into(),
                        },
                        SealState::NotChecked,
                    ),
                    translated: None,
                },
            ))),
        }
    }
}

/// A model provider built on first use: commands that need no models keep
/// working when the model registry cannot be read (`doctor` reports it),
/// and those that do get the error then. A failed build is retried on the
/// next use.
pub struct LazyModels<P, F> {
    make: F,
    cell: OnceLock<P>,
}

impl<P, F> LazyModels<P, F>
where
    P: ModelProvider,
    F: Fn() -> Result<P> + Send + Sync,
{
    pub fn new(make: F) -> Self {
        Self {
            make,
            cell: OnceLock::new(),
        }
    }

    fn get(&self) -> Result<&P> {
        if let Some(p) = self.cell.get() {
            return Ok(p);
        }
        let p = (self.make)()?;
        Ok(self.cell.get_or_init(|| p))
    }
}

impl<P, F> ModelProvider for LazyModels<P, F>
where
    P: ModelProvider,
    F: Fn() -> Result<P> + Send + Sync,
{
    fn load(&self, profile: &Profile) -> Result<ModelSet> {
        self.get()?.load(profile)
    }

    fn load_ephemeral(&self, profile: &Profile) -> Result<broscribe_models::EphemeralModels> {
        self.get()?.load_ephemeral(profile)
    }

    fn load_vad(&self, model_id: &str) -> Result<Box<dyn Vad + Send>> {
        self.get()?.load_vad(model_id)
    }

    fn load_asr(&self, model_id: &str) -> Result<Box<dyn broscribe_models::Asr + Send>> {
        self.get()?.load_asr(model_id)
    }

    fn load_embedder(&self, model_id: &str) -> Result<Box<dyn SpeakerEmbedder + Send>> {
        self.get()?.load_embedder(model_id)
    }
}

/// Whether `run_inner` honours process `BROSCRIBE_DATA_DIR` / `BROSCRIBE_LIBRARY`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EnvSelectors {
    /// Production default: read process `BROSCRIBE_DATA_DIR` and `BROSCRIBE_LIBRARY`.
    Process,
    /// Isolated test mode: ignore ambient process selectors and resolve strictly
    /// through `deps.paths` so a developer's shell environment cannot hijack
    /// in-process tests.
    Ignore,
}

/// Runs one command; returns the process exit code. Command output goes to
/// `out`; under `--json`, errors are also printed to `out` as
/// `{"error":{"code","message"}}`, otherwise to `err`. Progress and notices
/// from other threads reach `err` while the command is still running, so it
/// must be shareable with the thread that writes them.
pub fn run(
    args: Vec<OsString>,
    deps: &Deps,
    out: &mut (dyn Write + Send),
    err: &mut (dyn Write + Send),
) -> i32 {
    run_inner(args, deps, None, None, EnvSelectors::Process, out, err)
}

/// Fast path for plain `broscribe version` / `--version` / `-V` invocations so
/// they avoid constructing platform adapters, scanning `PATH`, or parsing the
/// full CLI grammar. Returns `None` for any other flags (e.g. `--library`) or
/// when `version` subcommand runs with `BROSCRIBE_DATA_DIR`/`BROSCRIBE_LIBRARY`
/// set so normal env-var validation still runs.
pub fn try_fast_version(args: &[OsString], out: &mut dyn Write) -> Option<i32> {
    let version = env!("CARGO_PKG_VERSION");
    let rest = args.get(1..)?;
    let (as_json, is_subcommand) = match rest {
        [a] if a == "--version" || a == "-V" => (false, false),
        [a] if a == "version" => (false, true),
        [a, b] if (a == "version" && b == "--json") || (a == "--json" && b == "version") => {
            (true, true)
        }
        _ => return None,
    };
    if is_subcommand
        && (std::env::var_os("BROSCRIBE_DATA_DIR").is_some()
            || std::env::var_os("BROSCRIBE_LIBRARY").is_some())
    {
        return None;
    }
    let res = if as_json {
        writeln!(out, "{{\"version\":\"{version}\"}}")
    } else {
        writeln!(out, "broscribe {version}")
    };
    Some(if res.is_ok() { 0 } else { 1 })
}

/// Runs one command in process while ignoring ambient `BROSCRIBE_DATA_DIR` and
/// `BROSCRIBE_LIBRARY` environment variables so tests stay isolated to
/// `deps.paths`.
#[doc(hidden)]
pub fn run_isolated(
    args: Vec<OsString>,
    deps: &Deps,
    out: &mut (dyn Write + Send),
    err: &mut (dyn Write + Send),
) -> i32 {
    run_inner(args, deps, None, None, EnvSelectors::Ignore, out, err)
}

/// Runs one command with `input` supplying stdin (used by integration tests to
/// exercise `--*-stdin` commands in process without spawning a child binary).
/// Ignores ambient `BROSCRIBE_DATA_DIR` and `BROSCRIBE_LIBRARY` so tests stay
/// isolated to `deps.paths`.
#[doc(hidden)]
pub fn run_with_input(
    args: Vec<OsString>,
    deps: &Deps,
    input: Option<String>,
    out: &mut (dyn Write + Send),
    err: &mut (dyn Write + Send),
) -> i32 {
    run_inner(args, deps, input, None, EnvSelectors::Ignore, out, err)
}

/// Runs one command with `input` and an injectable cooperative cancellation flag
/// (used by integration tests to deterministically test pre-publication cancel).
#[doc(hidden)]
pub fn run_with_input_and_cancel(
    args: Vec<OsString>,
    deps: &Deps,
    input: Option<String>,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    out: &mut (dyn Write + Send),
    err: &mut (dyn Write + Send),
) -> i32 {
    run_inner(
        args,
        deps,
        input,
        Some(cancel),
        EnvSelectors::Ignore,
        out,
        err,
    )
}

/// A parsed CLI invocation ready for [`run_parsed`], allowing the binary
/// entrypoint to finish `--help` / `--version` / usage errors before building
/// platform adapters.
pub struct ParsedCli(cli::Cli);

impl ParsedCli {
    /// Whether `--json` was requested for this command.
    pub fn json(&self) -> bool {
        self.0.json
    }
}

/// Parses `args`, writing help/version text or usage errors immediately and
/// returning `Err(exit_code)` when no command needs to run.
pub fn parse_args(
    args: Vec<OsString>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> std::result::Result<ParsedCli, i32> {
    match cli::parse(args) {
        cli::Parsed::Run(cli) => Ok(ParsedCli(cli)),
        cli::Parsed::Display(text) => {
            let _ = write!(out, "{text}");
            Err(0)
        }
        cli::Parsed::Usage(usage) => {
            if usage.json {
                write_error(out, err, true, &Error::InvalidInput(usage.message));
            } else {
                let _ = write!(err, "{}", usage.rendered);
            }
            Err(2)
        }
    }
}

/// Runs a command already parsed by [`parse_args`]; returns the process exit
/// code.
pub fn run_parsed(
    parsed: ParsedCli,
    deps: &Deps,
    out: &mut (dyn Write + Send),
    err: &mut (dyn Write + Send),
) -> i32 {
    run_parsed_inner(parsed.0, deps, None, None, EnvSelectors::Process, out, err)
}

fn run_inner(
    args: Vec<OsString>,
    deps: &Deps,
    input: Option<String>,
    request_cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    env_selectors: EnvSelectors,
    out: &mut (dyn Write + Send),
    err: &mut (dyn Write + Send),
) -> i32 {
    let cli = match parse_args(args, out, err) {
        Ok(parsed) => parsed.0,
        Err(code) => return code,
    };
    run_parsed_inner(cli, deps, input, request_cancel, env_selectors, out, err)
}

fn run_parsed_inner(
    cli: cli::Cli,
    deps: &Deps,
    input: Option<String>,
    request_cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    env_selectors: EnvSelectors,
    out: &mut (dyn Write + Send),
    err: &mut (dyn Write + Send),
) -> i32 {
    let json = cli.json;
    // A proposed-policy check names no path, also when it fails before it
    // runs (SET-01).
    let before_command = |error: Error| {
        if cmd::retention::is_policy_preview(&cli.command) {
            cmd::retention::preview_admission_error(error)
        } else {
            error
        }
    };
    let (profile_override, library_override) = match env_selectors {
        EnvSelectors::Process => (
            std::env::var_os(ENV_DATA_DIR).filter(|p| !p.is_empty()),
            std::env::var_os(ENV_LIBRARY).filter(|p| !p.is_empty()),
        ),
        EnvSelectors::Ignore => (None, None),
    };
    use cli::UpdateCmd::{Install, Recover, Rollback};
    if let cli::Command::Update {
        action: Install { .. } | Rollback { .. } | Recover,
    } = &cli.command
        && let Err(error) = cmd::update::check_path_selectors(
            deps.paths.as_ref(),
            profile_override.as_deref().map(Path::new),
            cli.library.as_deref(),
            library_override.as_deref().map(Path::new),
        )
    {
        write_error(out, err, json, &error);
        return 1;
    }
    let mut paths = match resolve_paths_from(deps.paths.as_ref(), |name| match name {
        ENV_DATA_DIR => profile_override.clone(),
        ENV_LIBRARY => library_override.clone(),
        _ => None,
    }) {
        Ok(paths) => paths,
        Err(error) => {
            write_error(out, err, json, &before_command(error));
            return 1;
        }
    };
    // This owner outlives Ctx's scoped threads and MCP's runtime teardown.
    // Control commands acquire their own observation/exclusive lease.
    let admission = if matches!(
        &cli.command,
        cli::Command::Maintenance { .. } | cli::Command::Uninstall(_)
    ) {
        None
    } else {
        match broscribe_core::maintenance::ModeLease::acquire_with_claims(
            &paths.data_dir,
            broscribe_core::maintenance::ModeLease::DEFAULT_WAIT,
            Some(&deps.paths.profile_claims()),
        ) {
            Ok(lease) => {
                if lease.mode() == broscribe_core::maintenance::Mode::Maintenance
                    && !cmd::maintenance::allowed(&cli.command)
                {
                    write_error(out, err, json, &cmd::maintenance::denied());
                    return 1;
                }
                Some(lease)
            }
            Err(error) => {
                write_error(out, err, json, &before_command(error));
                return 1;
            }
        }
    };
    if admission.is_some() {
        paths.cache_dir =
            broscribe_core::maintenance::profile_storage(&paths.data_dir, &paths.cache_dir);
    }
    Ctx::scoped(
        deps,
        json,
        cli.library,
        paths,
        admission.as_ref(),
        out,
        err,
        |ctx| {
            ctx.env_selectors = env_selectors;
            ctx.request_input = input;
            ctx.request_cancel = request_cancel;
            match cmd::dispatch(ctx, cli.command) {
                Ok(()) => ctx.exit_code.unwrap_or(0),
                Err(e) => {
                    write_error(ctx.out, ctx.err, json, &e);
                    1
                }
            }
        },
    )
}

/// Maintenance also inspects the native default when an override selects
/// another profile. Check the raw path before resolving it against the cwd.
fn relative_default_data_dir(paths: &dyn AppPaths) -> Option<String> {
    let path = paths.data_dir();
    let source = paths.default_data_dir_source();
    (!path.is_absolute()).then(|| {
        format!(
            "The default data folder ({}) from {source} is relative. Correct {source} so the default data folder is absolute",
            path.display(),
        )
    })
}

/// Where the library folder came from (`doctor` reports it).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LibrarySource {
    Flag,
    Env,
    Config,
    Default,
}

impl LibrarySource {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            LibrarySource::Flag => "--library",
            LibrarySource::Env => ENV_LIBRARY,
            LibrarySource::Config => "config",
            LibrarySource::Default => "default",
        }
    }
}

/// `lib` bound to the profile of `paths`, whose cache folder is already the
/// profile's own ([`broscribe_core::maintenance::profile_storage`]).
pub(crate) fn library_on_profile(deps: &Deps, paths: &ResolvedPaths, lib: Library) -> Library {
    lib.with_cleanup_profile(&paths.data_dir)
        .with_playback_cache(&broscribe_platform::stable_path(&paths.cache_dir))
        .with_managed_media_roots([
            paths.data_dir.clone(),
            paths.cache_dir.clone(),
            deps.paths.data_dir(),
            deps.paths.cache_dir(),
        ])
}

/// One command invocation: dependencies, resolved folders and output streams.
pub(crate) struct Ctx<'a> {
    pub deps: &'a Deps,
    pub json: bool,
    /// A reported partial result can still carry a failing process status.
    pub exit_code: Option<i32>,
    pub library_flag: Option<PathBuf>,
    pub paths: ResolvedPaths,
    pub admission: Option<&'a broscribe_core::maintenance::ModeLease>,
    pub(crate) env_selectors: EnvSelectors,
    pub out: &'a mut (dyn Write + Send),
    /// The invocation's error stream; writes first deliver the notes queued
    /// before them, so lines keep the order they were produced in.
    pub err: &'a mut (dyn Write + Send),
    /// MCP supplies the input a CLI command would otherwise read from stdin.
    pub(crate) request_input: Option<String>,
    /// All tools on a connection operate on its original library.
    pub(crate) request_library: Option<PathBuf>,
    /// Cancellation belongs to a single MCP invocation.
    pub(crate) request_cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// That request's own cancellation, seen before its dropped handler
    /// raises `request_cancel`.
    pub(crate) request_token: Option<mcp::Cancel>,
    pub(crate) request_progress: Option<tokio::sync::watch::Sender<Option<(f64, f64)>>>,
    pub(crate) request_edit_history:
        Option<std::sync::Arc<std::sync::Mutex<cmd::identity_review::EditHistory>>>,
    /// When `true`, [`Self::emit_json`] captures the JSON value directly
    /// instead of serialising it to `out` (MCP command adapters).
    pub(crate) capture_json: bool,
    pub(crate) captured_json: Option<serde_json::Value>,
    notes: Notes<'a>,
}

impl Ctx<'_> {
    /// Runs `command` with the invocation's context. Background notes are
    /// written to `err` by a pump thread, started when a command first asks
    /// for them, while the command itself may be blocked; every queued note
    /// is written before this returns.
    #[expect(
        clippy::too_many_arguments,
        reason = "The borrowed admission must outlive the context and its joined threads; control commands deliberately have none."
    )]
    pub(crate) fn scoped<R>(
        deps: &Deps,
        json: bool,
        library_flag: Option<PathBuf>,
        paths: ResolvedPaths,
        admission: Option<&broscribe_core::maintenance::ModeLease>,
        out: &mut (dyn Write + Send),
        err: &mut (dyn Write + Send),
        command: impl FnOnce(&mut Ctx<'_>) -> R,
    ) -> R {
        let stream = ErrStream {
            writer: std::sync::Mutex::new(err),
            notes: BackgroundNotes::new(),
        };
        std::thread::scope(|scope| {
            let pump = std::sync::Once::new();
            let start_pump = || pump.call_once(|| stream.start_pump(scope));
            // Dropped after the context, also when the command panics: the
            // pump writes what is queued and ends, so the scope can join it.
            let _close = CloseNotes(&stream);
            let mut err = &stream;
            let mut ctx = Ctx {
                deps,
                json,
                exit_code: None,
                library_flag,
                paths,
                admission,
                env_selectors: EnvSelectors::Process,
                out,
                err: &mut err,
                request_input: None,
                request_library: None,
                request_cancel: None,
                request_token: None,
                request_progress: None,
                request_edit_history: None,
                capture_json: false,
                captured_json: None,
                notes: Notes {
                    queue: &stream.notes,
                    start_pump: &start_pump,
                },
            };
            command(&mut ctx)
        })
    }
}

impl Ctx<'_> {
    pub(crate) fn check_request_cancelled(&self) -> Result<()> {
        use std::sync::atomic::Ordering;
        if self
            .request_cancel
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::SeqCst))
        {
            return Err(mcp::cancelled());
        }
        self.request_token
            .as_ref()
            .map_or(Ok(()), mcp::Cancel::check)
    }

    /// Whether `flag` was raised or this request cancelled, for work that
    /// stops itself.
    pub(crate) fn stop_check(
        &self,
        flag: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> std::sync::Arc<dyn Fn() -> bool + Send + Sync> {
        let (flag, req_cancel, token) = (
            flag.clone(),
            self.request_cancel.clone(),
            self.request_token.clone(),
        );
        std::sync::Arc::new(move || {
            flag.load(std::sync::atomic::Ordering::SeqCst)
                || req_cancel
                    .as_ref()
                    .is_some_and(|c| c.load(std::sync::atomic::Ordering::SeqCst))
                || token.as_ref().is_some_and(mcp::Cancel::is_cancelled)
        })
    }

    pub(crate) fn input_json<T: serde::de::DeserializeOwned>(&self, command: &str) -> Result<T> {
        match self.request_input.as_deref() {
            Some(input) => serde_json::from_str(input).map_err(|e| {
                Error::InvalidInput(if self.request_cancel.is_some() {
                    format!("{command} input: {e}")
                } else {
                    format!("{command} input on stdin: {e}")
                })
            }),
            None if self.request_cancel.is_some() => {
                Err(Error::Internal(format!("missing MCP input for {command}")))
            }
            None => query::read_stdin(command),
        }
    }

    pub(crate) fn input_whole(&self, command: &str) -> Result<String> {
        match self.request_input.as_deref() {
            Some(input) => Ok(input.to_owned()),
            None if self.request_cancel.is_some() => {
                Err(Error::Internal(format!("missing MCP input for {command}")))
            }
            None => query::read_stdin_whole(command),
        }
    }

    pub(crate) fn input_text(&self, command: &str) -> Result<String> {
        query::checked_instructions(self.input_whole(command)?)
    }

    pub(crate) fn input_title(&self, command: &str) -> Result<String> {
        query::checked_title(&self.input_whole(command)?)
    }

    pub(crate) fn input_bytes(&self, what: &str, limit: u64) -> Result<Vec<u8>> {
        use std::io::Read as _;
        let mut bytes = Vec::new();
        match self.request_input.as_deref() {
            Some(input) => {
                input
                    .as_bytes()
                    .take(limit + 1)
                    .read_to_end(&mut bytes)
                    .map_err(|e| Error::io(format!("reading the {what} from stdin"), e))?;
            }
            None if self.request_cancel.is_some() => {
                return Err(Error::Internal(format!("missing MCP input for {what}")));
            }
            None => {
                std::io::stdin()
                    .lock()
                    .take(limit + 1)
                    .read_to_end(&mut bytes)
                    .map_err(|e| Error::io(format!("reading the {what} from stdin"), e))?;
            }
        }
        if bytes.len() as u64 > limit {
            return Err(Error::InvalidInput(format!(
                "the {what} is larger than {limit} bytes"
            )));
        }
        Ok(bytes)
    }

    pub fn data_dir(&self) -> &Path {
        &self.paths.data_dir
    }

    /// Effective configuration with any retired built-in model IDs migrated in
    /// memory (respecting user `models.toml` overrides), backed by a shared
    /// byte-validated [`broscribe_core::config::ConfigCache`].
    pub fn config(&self) -> Result<Config> {
        Ok((*shared_config_cache().load_effective(self.data_dir())?).clone())
    }

    /// Raw on-disk configuration before in-memory model migrations (used by
    /// commands that report or persist retired-model transitions).
    pub fn raw_config(&self) -> Result<Config> {
        Config::load(self.data_dir())
    }

    /// Library folder by precedence: `--library`, `BROSCRIBE_LIBRARY`, config
    /// `library`, platform default.
    pub fn library_path(&self, config: &Config) -> (PathBuf, LibrarySource) {
        let (path, source) = self.configured_library_path(config);
        match &self.request_library {
            Some(root) if root != &path => (root.clone(), LibrarySource::Flag),
            _ => (path, source),
        }
    }

    pub(crate) fn configured_library_path(&self, config: &Config) -> (PathBuf, LibrarySource) {
        if let Some(p) = &self.library_flag {
            (p.clone(), LibrarySource::Flag)
        } else if let Some(p) = &self.paths.library_from_env {
            (p.clone(), LibrarySource::Env)
        } else if let Some(p) = &config.library {
            (p.clone(), LibrarySource::Config)
        } else {
            (
                self.paths.default_library_dir.clone(),
                LibrarySource::Default,
            )
        }
    }

    /// The selected library folder resolved once to its canonical path, so
    /// planning digests and printed `--library` hints share the same base.
    pub(crate) fn resolved_library_path(&self, config: &Config) -> (PathBuf, LibrarySource) {
        let (path, source) = self.library_path(config);
        (
            broscribe_platform::plain_verbatim(&broscribe_platform::stable_path(&path)),
            source,
        )
    }

    /// Explicit initialization paths (import and setup) may create the library.
    pub fn create_library(&self, config: &Config) -> Result<Library> {
        Library::open(self.resolved_library_path(config).0)
            .map(|lib| library_on_profile(self.deps, &self.paths, lib))
    }

    /// Commands on an existing library never create a folder on a wrong path.
    /// Missing libraries report `not_found`, including for write operations.
    pub fn library_existing(&self, config: &Config) -> Result<Library> {
        Library::open_existing(self.resolved_library_path(config).0)
            .map(|lib| library_on_profile(self.deps, &self.paths, lib))
    }

    /// Attempt the one-time Review backfill when writes are admitted.
    pub(crate) fn try_review_index_upgrade(&self, lib: &Library) -> Result<()> {
        if self
            .admission
            .is_some_and(|lease| lease.mode() == broscribe_core::maintenance::Mode::Maintenance)
        {
            return self.check_request_cancelled();
        }
        broscribe_core::index::Index::try_upgrade_review_evidence(lib, || {
            self.check_request_cancelled()
        })
    }

    /// Emits `value` as JSON: captures it directly when `capture_json` is
    /// enabled (avoiding a serialise/parse round-trip), else writes compact
    /// JSON to `out`.
    pub(crate) fn emit_json(&mut self, value: serde_json::Value) -> Result<()> {
        if self.capture_json && self.captured_json.is_none() {
            self.captured_json = Some(value);
            Ok(())
        } else {
            print_json(self.out, &value)
        }
    }

    /// Prints `value` under `--json`, else runs `human` on the output stream.
    pub fn emit(
        &mut self,
        value: serde_json::Value,
        human: impl FnOnce(&mut dyn Write) -> std::io::Result<()>,
    ) -> Result<()> {
        self.emit_lazy(|| value, human)
    }

    /// Like [`Self::emit`], constructing the JSON value only when `--json` is active.
    pub fn emit_lazy(
        &mut self,
        value: impl FnOnce() -> serde_json::Value,
        human: impl FnOnce(&mut dyn Write) -> std::io::Result<()>,
    ) -> Result<()> {
        if self.json {
            self.emit_json(value())
        } else {
            human(self.out).map_err(|e| Error::io("writing output", e))
        }
    }

    /// Like [`Self::emit_lazy`], for JSON builders that return [`Result`].
    pub fn emit_try_lazy(
        &mut self,
        value: impl FnOnce() -> Result<serde_json::Value>,
        human: impl FnOnce(&mut dyn Write) -> std::io::Result<()>,
    ) -> Result<()> {
        if self.json {
            let v = value()?;
            self.emit_json(v)
        } else {
            human(self.out).map_err(|e| Error::io("writing output", e))
        }
    }

    /// Background callbacks cannot borrow the invocation's output stream;
    /// what they push is written to it while the command runs.
    pub(crate) fn background_notes(&self) -> BackgroundNotes {
        self.notes.progress().clone()
    }

    /// Pipeline notices share the per-invocation error-stream queue.
    pub(crate) fn pipeline_progress(&self) -> &dyn broscribe_pipeline::ProgressSink {
        self.notes.progress()
    }

    /// One line of progress or notes on the error stream.
    pub fn note(&mut self, line: impl std::fmt::Display) {
        let _ = writeln!(self.err, "{line}");
    }
}

/// The invocation's background notes and the pump that writes them.
pub(crate) struct Notes<'a> {
    queue: &'a BackgroundNotes,
    start_pump: &'a (dyn Fn() + 'a),
}

impl<'a> Notes<'a> {
    /// The queue, with its pump running: it outlives borrows of the context,
    /// so commands can hold it beside `ctx.out`/`ctx.err`.
    pub(crate) fn progress(&self) -> &'a BackgroundNotes {
        (self.start_pump)();
        self.queue
    }
}

/// Notes waiting for the error stream. Producers wait while it is full and
/// the pump runs (backpressure, never a dropped line).
const QUEUED_NOTES: usize = 64;

/// Per-invocation notes from any thread, written to the injected error
/// stream while the command runs. Callbacks never write to process-global
/// stdout/stderr. Notes pushed after the invocation ended have no stream to
/// reach and are discarded.
#[derive(Clone)]
pub(crate) struct BackgroundNotes(std::sync::Arc<NoteQueue>);

struct NoteQueue {
    state: std::sync::Mutex<PendingNotes>,
    /// Signalled whenever lines are added or taken, or the queue closes.
    changed: std::sync::Condvar,
}

struct PendingNotes {
    lines: std::collections::VecDeque<String>,
    /// A pump drains the queue, so a full queue makes producers wait.
    pumped: bool,
    closed: bool,
}

impl BackgroundNotes {
    fn new() -> Self {
        Self(std::sync::Arc::new(NoteQueue {
            state: std::sync::Mutex::new(PendingNotes {
                lines: std::collections::VecDeque::new(),
                pumped: false,
                closed: false,
            }),
            changed: std::sync::Condvar::new(),
        }))
    }

    fn state(&self) -> std::sync::MutexGuard<'_, PendingNotes> {
        self.0.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn push(&self, line: String) {
        let mut notes = self.state();
        while notes.pumped && !notes.closed && notes.lines.len() >= QUEUED_NOTES {
            notes = self
                .0
                .changed
                .wait(notes)
                .unwrap_or_else(|e| e.into_inner());
        }
        if notes.closed {
            return;
        }
        notes.lines.push_back(line);
        self.0.changed.notify_all();
    }

    /// Every queued line, oldest first; `close` also refuses later ones.
    fn take(&self, close: bool) -> std::collections::VecDeque<String> {
        let mut notes = self.state();
        notes.closed |= close;
        let lines = std::mem::take(&mut notes.lines);
        self.0.changed.notify_all();
        lines
    }

    /// Waits for lines; `false` once the queue is closed and empty.
    fn wait_for_lines(&self) -> bool {
        let mut notes = self.state();
        while notes.lines.is_empty() && !notes.closed {
            notes = self
                .0
                .changed
                .wait(notes)
                .unwrap_or_else(|e| e.into_inner());
        }
        !notes.lines.is_empty()
    }

    fn set_pumped(&self) {
        self.state().pumped = true;
    }
}

impl broscribe_pipeline::ProgressSink for BackgroundNotes {
    fn say(&self, line: std::fmt::Arguments<'_>) {
        self.push(line.to_string());
    }
}

/// The invocation's error stream, shared by the command's thread and the
/// notes pump. Lock order: `writer`, then the note queue.
struct ErrStream<'w> {
    writer: std::sync::Mutex<&'w mut (dyn Write + Send)>,
    notes: BackgroundNotes,
}

impl<'w> ErrStream<'w> {
    /// The writer, after the notes queued before this call. A failed write
    /// (a closed stream) is not the producer's failure: the note is dropped
    /// and the work goes on.
    fn locked(&self, close: bool) -> std::sync::MutexGuard<'_, &'w mut (dyn Write + Send)> {
        let mut writer = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        for line in self.notes.take(close) {
            let _ = writeln!(writer, "{line}");
        }
        writer
    }

    /// Writes notes as they come, until the queue is closed and empty.
    fn pump(&self) {
        while self.notes.wait_for_lines() {
            drop(self.locked(false));
        }
    }

    /// Start before exposing the queue to any callback. Like other required
    /// scoped workers, failure to create the thread aborts this invocation;
    /// it must not silently turn a bounded live stream into an unbounded log.
    fn start_pump<'scope>(&'scope self, scope: &'scope std::thread::Scope<'scope, '_>) {
        scope.spawn(|| self.pump());
        self.notes.set_pumped();
    }
}

impl Write for &ErrStream<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.locked(false).write(buf)
    }

    fn write_all(&mut self, buf: &[u8]) -> std::io::Result<()> {
        self.locked(false).write_all(buf)
    }

    /// One formatted write (a `writeln!` line) is never split by a note.
    fn write_fmt(&mut self, args: std::fmt::Arguments<'_>) -> std::io::Result<()> {
        self.locked(false).write_fmt(args)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.locked(false).flush()
    }
}

/// Closes the notes when the invocation ends: what is queued is written,
/// later notes are refused and the pump ends.
struct CloseNotes<'s, 'w>(&'s ErrStream<'w>);

impl Drop for CloseNotes<'_, '_> {
    fn drop(&mut self) {
        let _ = self.0.locked(true).flush();
    }
}

/// Shared fail-closed byte-keyed config cache used by both CLI commands and MCP
/// admission so repeated lookups within one long-lived process skip TOML parsing
/// while still reacting immediately to any file change or permission failure.
pub(crate) fn shared_config_cache() -> &'static broscribe_core::config::ConfigCache {
    static CACHE: broscribe_core::config::ConfigCache = broscribe_core::config::ConfigCache::new();
    &CACHE
}

/// Writes `value` as one compact JSON document and a newline without
/// materializing an intermediate full-document `String`.
pub fn print_json(out: &mut dyn Write, value: &serde_json::Value) -> Result<()> {
    let mut buf = std::io::BufWriter::with_capacity(64 * 1024, out);
    serde_json::to_writer(&mut buf, value).map_err(|e| {
        if e.is_io() {
            Error::io("writing output", e.into())
        } else {
            Error::Internal(e.to_string())
        }
    })?;
    buf.write_all(b"\n")
        .and_then(|()| buf.flush())
        .map_err(|e| Error::io("writing output", e))
}

/// Stable error code/message; `account_exists` also names the existing account handle.
pub fn error_envelope(e: &Error) -> serde_json::Value {
    let mut value = serde_json::json!({ "error": { "code": e.code(), "message": e.to_string() } });
    if let Error::AccountExists { account_id } = e {
        value["error"]["account_id"] = serde_json::json!(account_id);
    }
    value
}

/// Reports `e`: the JSON envelope on `out` under `--json`, else a line on `err`.
pub fn write_error(out: &mut dyn Write, err: &mut dyn Write, json: bool, e: &Error) {
    if json {
        let _ = print_json(out, &error_envelope(e));
    } else {
        let _ = writeln!(err, "error: {e}");
    }
}

/// Serialises a result type for `--json`.
pub(crate) fn to_value<T: serde::Serialize>(v: &T) -> Result<serde_json::Value> {
    serde_json::to_value(v).map_err(|e| Error::Internal(format!("serialising output: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use broscribe_platform::fakes::{FakePaths, FakeProcessProbe};

    pub(crate) fn deps() -> Deps {
        Deps {
            process: Box::new(FakeProcessProbe::new(1)),
            ..Deps::fake(Path::new("/nonexistent/broscribe-test"))
        }
    }

    fn run_args(args: &[&str]) -> (i32, String, String) {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let args = std::iter::once("broscribe")
            .chain(args.iter().copied())
            .map(OsString::from)
            .collect();
        let root = tempfile::tempdir().unwrap();
        let mut deps = deps();
        deps.paths = Box::new(FakePaths::new(root.path()));
        let code = run_isolated(args, &deps, &mut out, &mut err);
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }

    #[test]
    fn version_plain_and_json() {
        let (code, out, _) = run_args(&["version"]);
        assert_eq!(code, 0);
        assert_eq!(
            out.trim(),
            format!("broscribe {}", env!("CARGO_PKG_VERSION"))
        );
        let (code, out, _) = run_args(&["--json", "version"]);
        assert_eq!(code, 0);
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["version"], env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn usage_errors() {
        let (code, out, err) = run_args(&["nope"]);
        assert_eq!(code, 2);
        assert!(out.is_empty() && !err.is_empty());
        let (code, out, _) = run_args(&["--json", "nope"]);
        assert_eq!(code, 2);
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["error"]["code"], "invalid_input");
    }

    #[test]
    fn envelope_uses_stable_code() {
        let v = error_envelope(&Error::LibraryBusy("/lib".into()));
        assert_eq!(v["error"]["code"], "library_busy");
        assert!(v["error"]["message"].as_str().unwrap().contains("/lib"));
    }

    #[test]
    fn print_json_is_compact_single_line() {
        let payload = serde_json::json!({
            "meeting_id": "m-000001",
            "tags": ["product", "roadmap"],
            "nested": { "count": 2, "ok": true }
        });
        let mut out = Vec::new();
        print_json(&mut out, &payload).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.ends_with('\n'));
        assert_eq!(text.lines().count(), 1);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&text).unwrap(),
            payload
        );
    }

    #[test]
    fn ctx_emit_json_captures_directly_without_writing_out() {
        let root = tempfile::tempdir().unwrap();
        let mut deps = deps();
        deps.paths = Box::new(FakePaths::new(root.path()));
        let paths =
            broscribe_platform::paths::resolve_paths_from(deps.paths.as_ref(), |_| None).unwrap();
        let expected = serde_json::json!({"ok": true, "items": [1, 2, 3]});
        let mut out = Vec::new();
        let mut err = std::io::sink();
        let captured = Ctx::scoped(&deps, true, None, paths, None, &mut out, &mut err, |ctx| {
            ctx.capture_json = true;
            ctx.emit(expected.clone(), |_| Ok(())).unwrap();
            ctx.captured_json.take()
        });
        assert_eq!(captured, Some(expected));
        assert!(
            out.is_empty(),
            "captured JSON must not serialize into `out`"
        );
    }

    #[test]
    fn parse_args_handles_help_and_usage_errors_without_deps() {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let res = parse_args(
            vec!["broscribe".into(), "--help".into()],
            &mut out,
            &mut err,
        );
        assert!(matches!(res, Err(0)));
        assert!(!out.is_empty() && err.is_empty());

        let mut out = Vec::new();
        let mut err = Vec::new();
        let res = parse_args(
            vec!["broscribe".into(), "--json".into(), "nope".into()],
            &mut out,
            &mut err,
        );
        assert!(matches!(res, Err(2)));
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v["error"]["code"], "invalid_input");

        let mut out = Vec::new();
        let mut err = Vec::new();
        let parsed = parse_args(
            vec!["broscribe".into(), "--json".into(), "version".into()],
            &mut out,
            &mut err,
        )
        .expect("valid command parses");
        assert!(parsed.json());
    }
}
