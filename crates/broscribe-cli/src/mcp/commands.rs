//! Typed MCP adapters for the JSON commands shared with the CLI. There is
//! no arbitrary command runner: each tool constructs one allowed operation.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use rmcp::handler::server::router::tool::ToolRoute;
use rmcp::handler::server::tool::ToolCallContext;
use tokio::sync::OwnedSemaphorePermit;

use super::*;
use crate::cli::*;

mod input;
mod read;
mod session;
mod write;

fn partition_text_edits(
    entries: Vec<input::TranscriptTextEditEntry>,
) -> (Vec<Value>, Vec<input::Fingerprint>) {
    let mut edits = Vec::new();
    let mut restore = Vec::new();
    for entry in entries {
        match entry.text {
            Some(text) => edits.push(json!({ "fingerprint": entry.fingerprint, "text": text })),
            None => restore.push(entry.fingerprint),
        }
    }
    (edits, restore)
}

struct CancelCommand(Arc<AtomicBool>);

impl Drop for CancelCommand {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

pub(super) struct CommandJob {
    library: PathBuf,
    command: Command,
    input: Option<String>,
    cancel: Cancel,
    cancel_flag: Arc<AtomicBool>,
    progress: tokio::sync::watch::Sender<Option<(f64, f64)>>,
    edit_history: Arc<Mutex<crate::cmd::identity_review::EditHistory>>,
    text_models: Arc<TextModelCache>,
    pub(super) reply: Option<oneshot::Sender<Result<Value>>>,
    _permit: OwnedSemaphorePermit,
}

impl CommandJob {
    pub(super) fn run_with_reply(
        self,
        deps: &Deps,
        paths: ResolvedPaths,
        runtime_mode: ServerRuntime,
        reply: Arc<Mutex<Option<oneshot::Sender<Result<Value>>>>>,
    ) {
        let Self {
            library,
            command,
            input,
            cancel,
            cancel_flag,
            progress,
            edit_history,
            text_models,
            reply: _inline_reply,
            _permit,
        } = self;
        let result = (|| {
            cancel.check()?;
            enabled_config(&paths.data_dir)?;
            let mut out = Vec::new();
            let mut err = std::io::sink();
            let captured =
                crate::Ctx::scoped(deps, true, None, paths, None, &mut out, &mut err, |ctx| {
                    ctx.env_selectors = runtime_mode.env_selectors();
                    ctx.request_input = input;
                    ctx.request_library = Some(library);
                    ctx.request_cancel = Some(cancel_flag);
                    ctx.request_progress = Some(progress);
                    ctx.request_edit_history = Some(edit_history);
                    ctx.request_text_models = Some(text_models);
                    ctx.request_token = Some(cancel);
                    ctx.capture_json = true;
                    ctx.check_request_cancelled()?;
                    crate::cmd::dispatch(ctx, command)?;
                    Ok::<_, Error>(ctx.captured_json.take())
                })?;
            match captured {
                Some(value) if out.iter().all(u8::is_ascii_whitespace) => Ok(value),
                Some(_) => Err(Error::Internal(
                    "command wrote multiple JSON results".into(),
                )),
                None => serde_json::from_slice(&out).map_err(|e| {
                    Error::Internal(format!("command did not return a JSON result: {e}"))
                }),
            }
        })();
        if let Some(tx) = reply.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = tx.send(result);
        }
    }
}

/// Keep excluded command capabilities outside the tool dispatcher, even
/// if an adapter's name or parameters change.
fn check_command(command: &Command) -> Result<()> {
    let excluded = matches!(
        command,
        Command::Uninstall(_)
            | Command::Visual { .. }
            | Command::Delete { .. }
            | Command::Record {
                action: RecordCmd::Discard { .. } | RecordCmd::ResolveJournal { .. }
            }
            | Command::Retention { .. }
            | Command::Update { .. }
            | Command::Bench { .. }
            | Command::Maintenance {
                action: MaintenanceCmd::Enable | MaintenanceCmd::Disable
            }
            | Command::Mcp {
                action: Some(
                    McpCmd::Enable
                        | McpCmd::Disable
                        | McpCmd::Register { .. }
                        | McpCmd::Unregister { .. }
                        | McpCmd::Tools {
                            action: Some(McpToolsCmd::Set { .. })
                        }
                ) | None
            }
            | Command::Agents {
                action: AgentsCmd::Install | AgentsCmd::Uninstall | AgentsCmd::Refresh
            }
            | Command::Daemon {
                action: DaemonCmd::Uninstall { .. }
            }
            | Command::Queue {
                action: QueueCmd::Work { .. } | QueueCmd::DiscardSetup { .. } | QueueCmd::Prune(_)
            }
            | Command::People {
                action: Some(
                    PeopleCmd::Merge { .. }
                        | PeopleCmd::Add(PeopleAddArgs {
                            notes_file: Some(_),
                            ..
                        })
                        | PeopleCmd::Edit(PeopleEditArgs {
                            notes_file: Some(_),
                            ..
                        })
                )
            }
            | Command::Speakers {
                action: SpeakersCmd::Evidence { .. }
                    | SpeakersCmd::Merge { .. }
                    | SpeakersCmd::Unmerge { .. }
                    | SpeakersCmd::NotSame { .. }
            }
            | Command::Identity {
                action: IdentityCmd::ReResolve { dry_run: false, .. }
                    | IdentityCmd::Calibrate { .. }
            }
            | Command::Calendar {
                action: CalendarCmd::Policy { .. }
            }
            | Command::Detect {
                action: DetectCmd::Policy { .. }
            }
            | Command::Enrich { action: None, .. }
            | Command::Transcript {
                action: Some(TranscriptCmd::Translate { .. }),
                ..
            }
            | Command::Templates {
                action: TemplatesCmd::Delete { .. }
                    | TemplatesCmd::Reset { .. }
                    | TemplatesCmd::Run { .. }
            }
            | Command::Providers {
                action: ProvidersCmd::Add { .. }
                    | ProvidersCmd::Remove { .. }
                    | ProvidersCmd::Enable { .. }
                    | ProvidersCmd::SetKey { .. }
                    | ProvidersCmd::DeleteKey { .. }
            }
            | Command::Integrations {
                action: IntegrationsCmd::Login {
                    integration: IntegrationArg::Google | IntegrationArg::MicrosoftGraph,
                    ..
                } | IntegrationsCmd::Logout { .. }
                    | IntegrationsCmd::AddAccount { .. }
                    | IntegrationsCmd::ReconnectAccount { .. }
                    | IntegrationsCmd::GrantAccount { .. }
                    | IntegrationsCmd::RemoveAccount { .. }
                    | IntegrationsCmd::Setup {
                        client_secret_stdin: true,
                        ..
                    }
                    | IntegrationsCmd::Setup {
                        clear_client_secret: true,
                        ..
                    }
            }
            | Command::Library {
                action: LibraryCmd::Switch { .. }
            }
            | Command::Settings {
                action: SettingsCmd::LibraryFolder { path: Some(_) }
                    | SettingsCmd::ManualActionsOnDelete { value: Some(_) }
                    | SettingsCmd::ImportHandling {
                        value: Some(HandlingArg::Move)
                    }
                    | SettingsCmd::ConsentReminder {
                        value: Some(OnOff::Off)
                    }
                    | SettingsCmd::VisualExclusions { .. }
                    | SettingsCmd::VisualContext {
                        dictation: Some(_),
                        ..
                    }
                    | SettingsCmd::VisualContext {
                        meetings: Some(_),
                        ..
                    }
                    | SettingsCmd::DictationRetention {
                        action: Some(DictationRetentionCmd::Set { .. })
                    },
            }
            | Command::Models {
                action: ModelsCmd::Pull {
                    allow_unverified_license: true,
                    ..
                } | ModelsCmd::Use {
                    allow_unverified_license: true,
                    ..
                } | ModelsCmd::Remove { .. },
            }
    ) || match command {
        Command::Dictate { action } => !matches!(action, DictateCmd::Status),
        Command::Import(args) => {
            matches!(args.handling, Some(HandlingArg::Move))
                || args.action.is_some()
                || args.out.is_some()
                || args.transcribe_only
                || args.manifest.is_some()
                || args.spec_stdin
                || args.enrich
        }
        Command::Library {
            action: LibraryCmd::Repair { only, .. },
        } => only.iter().any(|scope| *scope != RepairScopeArg::Index),
        Command::Setup { action, args } => {
            args.allow_unverified_license
                || args.spec_stdin
                || args.words_file.is_some()
                || args.people_file.is_some()
                || args.enroll_me.is_some()
                || match action.as_deref() {
                    Some(SetupCmd::MeetingApps {
                        policy: Some(_), ..
                    }) => true,
                    Some(SetupCmd::Voice(args)) => {
                        args.delete_enrollment
                            || args.from_file.is_some()
                            || args.confirm_file.is_some()
                    }
                    Some(SetupCmd::Try(args)) => args.from_file.is_some(),
                    _ => false,
                }
        }
        _ => false,
    };
    if excluded {
        return Err(Error::Unsupported(
            "That operation is unavailable through MCP.".into(),
        ));
    }
    if matches!(
        command,
        Command::Settings {
            action: SettingsCmd::AutomaticSummaries {
                recorded: Some(OnOff::On),
                ..
            }
        }
    ) {
        return Err(Error::Unsupported(
            "Only the user can turn on automatic summaries of recorded meetings, in Settings > \
             Summaries and AI or with `broscribe settings automatic-summaries --recorded on`."
                .into(),
        ));
    }
    Ok(())
}

type FixedCommand = (&'static str, &'static str, fn() -> Command);

fn fixed_routes(
    mut router: ToolRouter<Server>,
    write: bool,
    specs: &[FixedCommand],
) -> ToolRouter<Server> {
    for &(name, description, build) in specs {
        let tool = rmcp::model::Tool::new(
            name,
            description,
            rmcp::handler::server::common::schema_for_empty_input(),
        );
        router.add_route(ToolRoute::new_dyn(
            tool,
            move |context: ToolCallContext<'_, Server>| {
                let command = build();
                Box::pin(async move {
                    let result = context
                        .service
                        .run_command(&context.request_context, command, None, write)
                        .await;
                    Ok(reply_value(result).into())
                })
            },
        ));
    }
    router
}

fn param_route<P>(
    name: &'static str,
    description: &'static str,
    write: bool,
    build: impl Fn(P) -> (Command, Option<String>) + Send + Sync + 'static,
) -> ToolRoute<Server>
where
    P: serde::de::DeserializeOwned + JsonSchema + 'static,
{
    let schema = rmcp::handler::server::common::schema_for_input::<P>().unwrap_or_else(|e| {
        panic!(
            "Invalid input schema for `{}`: {e}",
            std::any::type_name::<P>()
        )
    });
    let tool = rmcp::model::Tool::new(name, description, schema);
    ToolRoute::new_dyn(tool, move |mut context: ToolCallContext<'_, Server>| {
        let parsed = rmcp::handler::server::tool::parse_json_object::<P>(
            context.arguments.take().unwrap_or_default(),
        )
        .map(&build);
        Box::pin(async move {
            let (command, input) = parsed?;
            let result = context
                .service
                .run_command(&context.request_context, command, input, write)
                .await;
            Ok(reply_value(result).into())
        })
    })
}

fn read_route<P>(
    name: &'static str,
    description: &'static str,
    build: impl Fn(P) -> Command + Send + Sync + 'static,
) -> ToolRoute<Server>
where
    P: serde::de::DeserializeOwned + JsonSchema + 'static,
{
    param_route(name, description, false, move |p| (build(p), None))
}

fn write_route<P>(
    name: &'static str,
    description: &'static str,
    build: impl Fn(P) -> Command + Send + Sync + 'static,
) -> ToolRoute<Server>
where
    P: serde::de::DeserializeOwned + JsonSchema + 'static,
{
    param_route(name, description, true, move |p| (build(p), None))
}

fn write_stdin_route<P>(
    name: &'static str,
    description: &'static str,
    build: impl Fn(P) -> (Command, String) + Send + Sync + 'static,
) -> ToolRoute<Server>
where
    P: serde::de::DeserializeOwned + JsonSchema + 'static,
{
    param_route(name, description, true, move |p| {
        let (command, input) = build(p);
        (command, Some(input))
    })
}

impl Server {
    async fn command_read(
        &self,
        ctx: &RequestContext<RoleServer>,
        command: Command,
    ) -> CallToolResult {
        reply_value(self.run_command(ctx, command, None, false).await)
    }

    async fn command_write(
        &self,
        ctx: &RequestContext<RoleServer>,
        command: Command,
    ) -> CallToolResult {
        reply_value(self.run_command(ctx, command, None, true).await)
    }

    async fn command_write_stdin(
        &self,
        ctx: &RequestContext<RoleServer>,
        command: Command,
        input: String,
    ) -> CallToolResult {
        reply_value(self.run_command(ctx, command, Some(input), true).await)
    }

    async fn run_command(
        &self,
        ctx: &RequestContext<RoleServer>,
        command: Command,
        input: Option<String>,
        write: bool,
    ) -> Result<Value> {
        check_command(&command)?;
        if write || !crate::cmd::maintenance::allowed(&command) {
            self.require_normal()?;
        }
        let slots = if write {
            &self.write_slots
        } else {
            &self.command_slots
        };
        until_cancelled(ctx, async {
            let permit = slots.clone().acquire_owned().await
                .map_err(|_| Error::Internal("command slots closed".into()))?;
            let (tx, mut rx) = oneshot::channel();
            let (updates, mut latest) = tokio::sync::watch::channel(None);
            let cancel_flag = CancelCommand(Arc::new(AtomicBool::new(false)));
            let mut progress = Progress::of(ctx, 1);
            progress.phase("starting command").await;
            self.commands.send(Box::new(CommandJob {
                library: self.lib.root().to_owned(),
                command,
                input,
                cancel: Cancel::of(ctx),
                cancel_flag: cancel_flag.0.clone(),
                progress: updates,
                edit_history: self.edit_history.clone(),
                text_models: Arc::clone(&self.text_models),
                reply: Some(tx),
                _permit: permit,
            })).await.map_err(|_| Error::Internal("command worker closed".into()))?;
            let mut last_progress = 0.0;
            loop {
                tokio::select! {
                    biased;
                    result = &mut rx => return result.map_err(|_| Error::Internal("command worker closed".into()))?,
                    changed = latest.changed() => {
                        if changed.is_err() {
                            return rx.await.map_err(|_| Error::Internal("command worker closed".into()))?;
                        }
                        let fraction = *latest.borrow_and_update();
                        if let Some((done, total)) = fraction && done > last_progress {
                            last_progress = done;
                            progress.notify(done, total, "downloading models").await;
                        }
                    }
                }
            }
        }).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loopback;

    #[test]
    fn microphone_enrollment_plans_match_the_capture_duration() {
        for (request, expected) in [
            (json!({"microphone": true}), 30.0),
            (json!({"microphone": true, "seconds": 2.5}), 2.5),
        ] {
            let input: input::EnrollVoiceInput = serde_json::from_value(request).unwrap();
            input.validate().unwrap();
            assert_eq!(input.plan()["plan"]["source"]["seconds"], expected);
            assert_eq!(input.into_voice().seconds, expected);
        }
    }

    fn test_command(args: &[&str]) -> Command {
        let crate::cli::Parsed::Run(cli) = crate::cli::parse(
            ["broscribe"]
                .into_iter()
                .chain(args.iter().copied())
                .map(Into::into)
                .collect(),
        ) else {
            panic!("test command did not parse: {args:?}");
        };
        cli.command
    }

    #[test]
    fn renamed_adapters_cannot_dispatch_excluded_commands_or_arguments() {
        for args in [
            &["delete", "m-000001", "--yes"][..],
            &["record", "discard", "--session", "s-1", "--yes"],
            &[
                "record",
                "resolve-journal",
                "discard",
                "--session",
                "s-1",
                "--yes",
            ],
            &["retention", "apply", "--dry-run"],
            &["retention", "policy", "processed"],
            &["people", "merge", "--spec-stdin"],
            &["people", "merge", "--resume"],
            &["people", "edit", "synthetic", "--notes-file", "./notes.txt"],
            &["speakers", "evidence", "m-000001", "S1"],
            &["speakers", "merge", "m-000001", "S1", "S2"],
            &["speakers", "unmerge", "m-000001", "S1"],
            &["speakers", "not-same", "m-000001", "S1", "S2"],
            &["identity", "re-resolve"],
            &["providers", "enable", "synthetic", "--accept"],
            &["providers", "set-key", "synthetic"],
            &["providers", "delete-key", "synthetic"],
            &["agents", "install"],
            &["agents", "uninstall"],
            &["agents", "refresh"],
            &["daemon", "uninstall"],
            &["dictate", "start"],
            &["dictate", "warmup"],
            &["dictate", "unload"],
            &["dictate", "spelling", "list"],
            &["dictate", "spelling", "import", "test.tsv"],
            &["dictate", "spelling", "import", "test.tsv", "--spec-stdin"],
            &["dictate", "spelling", "undo-import", "batch"],
            &["dictate", "spelling", "preview", "m-000001"],
            &["dictate", "spelling", "apply", "m-000001", "--spec-stdin"],
            &["dictate", "spelling", "add", "--spec-stdin"],
            &["dictate", "spelling", "remove", "--spec-stdin"],
            &["dictate", "recents", "list"],
            &["dictate", "recents", "last"],
            &[
                "dictate",
                "recents",
                "draft",
                "d-0123456789abcdef",
                "--meeting",
                "m-000001",
            ],
            &["dictate", "recents", "retranscribe", "d-0123456789abcdef"],
            &["dictate", "recents", "delete", "d-0123456789abcdef"],
            &["dictate", "recents", "clear"],
            &["mcp"],
            &["mcp", "enable"],
            &["mcp", "disable"],
            &["mcp", "register", "claude"],
            &["mcp", "unregister", "claude"],
            &["mcp", "tools", "set", "--preset", "all"],
            &["mcp", "tools", "set", "--tools", "get_meeting"],
            &["mcp", "tools", "set", "--spec-stdin"],
            &["maintenance", "enable"],
            &["maintenance", "disable"],
            &["update", "install", "--yes"],
            &["update", "rollback", "--yes"],
            &["update", "release-key", "generate", "--label", "synthetic"],
            &["integrations", "login", "google"],
            &["uninstall", "--dry-run"],
            &["uninstall", "--yes"],
            &["integrations", "login", "microsoft-graph"],
            &["integrations", "logout", "google"],
            &["integrations", "logout", "google", "--revoke-at-google"],
            &["integrations", "add-account", "google"],
            &["integrations", "setup", "google", "--client-secret-stdin"],
            &["integrations", "setup", "google", "--clear-client-secret"],
            &["detect", "policy", "zoom", "auto"],
            &["calendar", "policy", "synthetic", "ask"],
            &["setup", "voice", "--delete-enrollment"],
            &[
                "setup",
                "voice",
                "--from-file",
                "./synthetic.wav",
                "--check-recording",
            ],
            &["setup", "--pull-models", "--allow-unverified-license"],
            &["setup", "--words-file", "./words.txt"],
            &["setup", "--people-file", "./people.csv"],
            &["setup", "--spec-stdin", "--non-interactive"],
            &["templates", "delete", "synthetic"],
            &["templates", "reset", "synthetic"],
            &["templates", "run", "m-000001", "synthetic"],
            &["enrich", "m-000001"],
            &["transcript", "translate", "m-000001", "--to", "pt-BR"],
            &["transcript", "translate", "m-000001", "--to=es", "--queue"],
            &["queue", "work"],
            &["library", "repair", "--only", "deletions", "--yes"],
            &["library", "switch", "./elsewhere"],
            &["settings", "library-folder", "./elsewhere"],
            &["import", "./synthetic.wav", "--handling", "move"],
            &["import", "--manifest", "./synthetic.json"],
            &["import", "--spec-stdin"],
            &["import", "./synthetic.wav", "--enrich"],
            &["settings", "import-handling", "move"],
            &["settings", "consent-reminder", "off"],
            &["settings", "visual-context", "--dictation", "on"],
            &["settings", "visual-context", "--meetings", "off"],
            &["settings", "visual-exclusions"],
            &["settings", "visual-exclusions", "--list-apps"],
            &["settings", "visual-exclusions", "--spec-stdin"],
            &["visual", "search", "--query-stdin"],
            &["visual", "draft", "--spec-stdin"],
            &["visual", "draft", "--spec-stdin", "--confirm"],
            &["visual", "copies", "m-000001"],
            &["settings", "automatic-summaries", "--recorded", "on"],
            &[
                "settings",
                "dictation-retention",
                "set",
                "--keep-audio",
                "never",
            ],
            &["models", "pull", "synthetic", "--allow-unverified-license"],
            &["models", "remove", "synthetic", "--yes"],
            &[
                "providers",
                "add",
                "--name",
                "Synthetic",
                "--base-url",
                "https://api.example.invalid/v1",
                "--model",
                "m",
            ],
            &["providers", "remove", "openai-http-0123456789ab"],
        ] {
            assert!(check_command(&test_command(args)).is_err(), "{args:?}");
        }
    }

    /// Runs `command` for a request cancelled at its last check: its token
    /// reads as cancelled from the first time it is asked while the library
    /// or the settings are locked, or a verified download waits to be
    /// installed. Its handler is never dropped.
    fn run_cancelled_at_its_last_check(
        deps: &Deps,
        root: &Path,
        command: Command,
    ) -> Result<Value> {
        let locks = [
            root.join("library").join(broscribe_core::paths::LOCK_FILE),
            root.join("data")
                .join(broscribe_core::config::CONFIG_LOCK_FILE),
        ];
        let held = |path: &PathBuf| {
            std::fs::File::open(path)
                .is_ok_and(|file| matches!(file.try_lock(), Err(std::fs::TryLockError::WouldBlock)))
        };
        let staged = installed_vad(&root.join("data")).join(".partial/.verified");
        let cancelled = AtomicBool::new(false);
        let slots = Arc::new(tokio::sync::Semaphore::new(1));
        let (tx, mut rx) = oneshot::channel();
        let job = CommandJob {
            library: root.join("library"),
            command,
            input: None,
            cancel: Cancel(Arc::new(move || {
                let now = locks.iter().any(held) || staged.is_file();
                cancelled.fetch_or(now, Ordering::SeqCst) || now
            })),
            cancel_flag: Arc::default(),
            progress: tokio::sync::watch::channel(None).0,
            edit_history: Arc::default(),
            text_models: Arc::default(),
            reply: None,
            _permit: slots.try_acquire_owned().unwrap(),
        };
        let paths = ServerRuntime::Test.resolve_paths(deps, &root.join("data"))?;
        let reply = Arc::new(Mutex::new(Some(tx)));
        job.run_with_reply(deps, paths, ServerRuntime::Test, reply);
        rx.try_recv().unwrap()
    }

    #[test]
    fn a_setup_or_model_change_cancelled_at_its_last_check_saves_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let (data, library) = (root.join("data"), root.join("library"));
        let mut deps = super::super::tests::deps(root);
        deps.decoder = broscribe_platform::DecoderChain::new(vec![Box::new(
            broscribe_platform::symphonia_decoder::SymphoniaDecoder::new(),
        )]);
        let meeting = super::super::tests::seed(&library);
        Config::update(&data, |config| {
            config.mcp.enabled = Some(true);
            Ok(())
        })
        .unwrap();
        let _server = install_active_models(&data);

        let setup = |args| Command::Setup { action: None, args };
        let step = |action| Command::Setup {
            action: Some(Box::new(action)),
            args: SetupArgs::default(),
        };
        let use_model = |role: &str, id: &str| Command::Models {
            action: ModelsCmd::Use {
                role: role.into(),
                id: id.into(),
                allow_unverified_license: false,
                require_installed: false,
                expect_search: None,
                preselect_asr_from: None,
                preselect_languages: Vec::new(),
            },
        };
        let mut saved = Vec::new();
        for (tool, command) in [
            (
                "import_contacts",
                setup(SetupArgs {
                    contacts: Some(vec![SetupContact {
                        name: Some("Ana Example".into()),
                        emails: Vec::new(),
                    }]),
                    ..Default::default()
                }),
            ),
            (
                "set_self_person",
                setup(SetupArgs {
                    name: Some("Pia Invented".into()),
                    ..Default::default()
                }),
            ),
            (
                "add_words",
                setup(SetupArgs {
                    words: Some(vec!["Synthetic".into()]),
                    ..Default::default()
                }),
            ),
            (
                "configure_model_profile",
                setup(SetupArgs {
                    pull_models: true,
                    ..Default::default()
                }),
            ),
            (
                "pull_model",
                Command::Models {
                    action: ModelsCmd::Pull {
                        id: Config::default().profile.vad,
                        allow_unverified_license: false,
                        expect_license: None,
                        force: true,
                        cancel_on_stdin_eof: false,
                        pause_on_stdin_eof: false,
                    },
                },
            ),
            (
                "enroll_voice",
                step(SetupCmd::Voice(VoiceArgs {
                    from: Some(meeting.to_string()),
                    speaker: Some("S1".into()),
                    name: Some("Pia Invented".into()),
                    ..Default::default()
                })),
            ),
            (
                "try_setup_transcription",
                step(SetupCmd::Try(TryArgs {
                    model_example: false,
                    asr_only: false,
                    seconds: 1.0,
                    from_file: None,
                    device: None,
                    lang: None,
                    save_as_meeting: true,
                    session: None,
                })),
            ),
            (
                "use_model: speaker_embedding",
                use_model("speaker_embedding", "wespeaker-resnet34-lm"),
            ),
            (
                "use_model: text_embedding",
                use_model("text_embedding", "off"),
            ),
        ] {
            let state = || {
                (
                    super::super::tests::library_files(&library),
                    super::super::tests::library_files(&installed_vad(&data)),
                    std::fs::read(Config::path(&data)).unwrap(),
                )
            };
            let before = state();
            let result = run_cancelled_at_its_last_check(&deps, root, command);
            let code = result.as_ref().err().map(Error::code);
            if code != Some(CANCELLED) || state() != before {
                saved.push((tool, result));
            }
        }
        assert!(
            saved.is_empty(),
            "went on after its cancellation: {saved:?}"
        );
    }

    fn installed_vad(data: &Path) -> PathBuf {
        data.join("models").join(Config::default().profile.vad)
    }

    /// Lists the active profile's models as installed, as tiny synthetic
    /// files that a loopback server offers for download.
    fn install_active_models(data: &Path) -> loopback::Server {
        use std::io::{Read as _, Write as _};
        let body = b"synthetic model bytes";
        let server = loopback::Server::start(move |mut stream, _| {
            let _ = stream.read(&mut [0; 4096]);
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(body);
        });
        let port = server.addr.port();
        let sha256 = broscribe_core::schema::sha256_hex(body);
        let profile = Config::default().profile;
        let mut registry = String::new();
        for (id, roles) in [
            (&profile.vad, "\"vad\""),
            (&profile.asr, "\"asr\", \"live\""),
            (&profile.diarization, "\"diarization\""),
            (&profile.speaker_embedding, "\"speaker_embedding\""),
        ] {
            registry.push_str(&format!(
                "[[model]]\nid = \"{id}\"\nroles = [{roles}]\nruntime = \"onnx\"\n\
                 languages = [\"*\"]\nlicense = \"MIT\"\nlicense_verified = true\n\
                 accepts_hotwords = false\n[[model.files]]\n\
                 url = \"http://127.0.0.1:{port}/{id}.onnx\"\nsha256 = \"{sha256}\"\n\
                 bytes = {}\narchive = false\n\n",
                body.len()
            ));
            let store = broscribe_models::ModelStore::new(data);
            let file = format!("{id}.onnx");
            let marker = json!({
                "id": id,
                "sources": [{ "file": file, "sha256": sha256 }],
                "files": [{ "path": file, "bytes": body.len(), "sha256": sha256 }],
            });
            store
                .mark_verified(&serde_json::from_value(marker).unwrap())
                .unwrap();
            std::fs::write(store.model_dir(id).unwrap().join(file), body).unwrap();
        }
        let registry_file = broscribe_models::registry::USER_REGISTRY_FILE;
        std::fs::write(data.join(registry_file), registry).unwrap();
        server
    }

    #[test]
    fn typed_guard_rejects_a_confirmation_file_without_a_recording_file() {
        let command = Command::Setup {
            action: Some(Box::new(SetupCmd::Voice(VoiceArgs {
                confirm_file: Some(PathBuf::from("synthetic.wav")),
                ..Default::default()
            }))),
            args: SetupArgs::default(),
        };
        assert!(check_command(&command).is_err());
    }

    #[test]
    fn typed_guard_preserves_supported_counterparts() {
        for args in [
            &["providers", "disable", "synthetic"][..],
            &["integrations", "login", "system-calendar"],
            &[
                "integrations",
                "setup",
                "google",
                "--client-id",
                "synthetic",
            ],
            &["people", "forget", "synthetic", "--yes"],
            &["people", "edit", "synthetic", "--name", "Synthetic Person"],
            &["people", "edit", "synthetic", "--spec-stdin"],
            &["import", "./synthetic.wav", "--dry-run"],
            &["identity", "re-resolve", "--dry-run"],
            &["library", "repair", "--only", "index", "--yes"],
            &["dictate", "status"],
            &["mcp", "status"],
            &["mcp", "tools"],
            &["mcp", "tools", "show"],
            &["agents", "status"],
        ] {
            assert!(check_command(&test_command(args)).is_ok(), "{args:?}");
        }
    }
}
