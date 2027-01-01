//! Read commands and bounded agent event observation.

use super::input::*;
use super::*;

const FIXED_READS: &[FixedCommand] = &[
    (
        "list_activity",
        "Background activity, progress and actions.",
        || Command::Activity { watch: false },
    ),
    (
        "preview_identity_reresolution",
        "Preview speaker re-resolution under the active voice model.",
        || Command::Identity {
            action: IdentityCmd::ReResolve {
                dry_run: true,
                expect_search: None,
                expect_preview: None,
            },
        },
    ),
    (
        "get_recording_status",
        "Active recording session, capture health, preview and reader state.",
        || Command::Record {
            action: RecordCmd::Status,
        },
    ),
    (
        "get_dictation_status",
        "Dictation and worker states, metrics, enabled shortcuts and Recents count; no dictated text or audio.",
        || Command::Dictate {
            action: DictateCmd::Status,
        },
    ),
    (
        "get_daemon_status",
        "Agent status, recordings, permissions and prompts.",
        || Command::Daemon {
            action: DaemonCmd::Status,
        },
    ),
    (
        "list_recording_prompts",
        "Pending meeting detection prompts.",
        || Command::Record {
            action: RecordCmd::Prompts,
        },
    ),
    (
        "get_queue_status",
        "Queued/running jobs, run tokens, progress and failures.",
        || Command::Queue {
            action: QueueCmd::Status,
        },
    ),
    (
        "get_identity_status",
        "Background speaker recheck progress and latest report.",
        || Command::Identity {
            action: IdentityCmd::Status,
        },
    ),
    (
        "get_library_filters",
        "Meeting tags with counts and recorded app IDs.",
        || Command::Library {
            action: LibraryCmd::Filters,
        },
    ),
    (
        "get_library_disk_usage",
        "Library disk use by kind, models and free space per volume.",
        || {
            // Without `meetings`: an assistant gets totals, no titles.
            Command::Library {
                action: LibraryCmd::DiskUsage { meetings: false },
            }
        },
    ),
    (
        "check_library",
        "Check index/library integrity, pending repairs and unreadable files.",
        || Command::Library {
            action: LibraryCmd::Check,
        },
    ),
    (
        "get_about",
        "Build, signing, architecture and licence info.",
        || Command::App {
            action: AppCmd::About,
        },
    ),
    ("get_version", "CLI and MCP version.", || Command::Version),
    (
        "get_maintenance_status",
        "Maintenance mode and agent observation.",
        || Command::Maintenance {
            action: MaintenanceCmd::Status,
        },
    ),
    (
        "get_app_permissions",
        "Desktop app notification and Accessibility permissions.",
        || Command::App {
            action: AppCmd::Permissions { request: None },
        },
    ),
    (
        "get_detection_status",
        "Agent meeting detection and app policies.",
        || Command::Detect {
            action: DetectCmd::Status,
        },
    ),
    (
        "list_audio_devices",
        "Microphones, system default and preferred channels (null for average).",
        || Command::Audio {
            action: AudioCmd::Devices,
        },
    ),
    (
        "get_microphone_pin",
        "Microphone pin and whether it is connected.",
        || Command::Audio {
            action: AudioCmd::PinStatus,
        },
    ),
    (
        "get_audio_check_status",
        "Saved audio checks and the echo choice.",
        || Command::Audio {
            action: AudioCmd::CheckStatus,
        },
    ),
    (
        "list_models",
        "Registered models, local installation state and active roles.",
        || Command::Models {
            action: ModelsCmd::List,
        },
    ),
    (
        "get_setup_model_check",
        "Estimate profile download size, disk space and memory.",
        || Command::Setup {
            action: Some(Box::new(SetupCmd::ModelCheck)),
            args: SetupArgs::default(),
        },
    ),
    (
        "get_voice_enrollment_status",
        "Count and size of kept enrollment readings.",
        || Command::Setup {
            action: Some(Box::new(SetupCmd::VoiceStatus)),
            args: SetupArgs::default(),
        },
    ),
    (
        "get_setup_status",
        "Setup completion, deferral and Accessibility status.",
        || Command::Setup {
            action: None,
            args: SetupArgs {
                non_interactive: true,
                ..Default::default()
            },
        },
    ),
    (
        "get_setup_diagnostics",
        "Check configuration, library, models, enrollment and decoders.",
        || Command::Doctor,
    ),
    (
        "list_providers",
        "Registered providers, availability and consent terms.",
        || Command::Providers {
            action: ProvidersCmd::List,
        },
    ),
    (
        "get_summary_instructions",
        "Saved summary instructions and default template.",
        || Command::Enrich {
            args: EnrichArgs::default(),
            action: Some(EnrichCmd::Instructions {
                action: InstructionsCmd::Show,
            }),
        },
    ),
    (
        "get_agent_tools_status",
        "BroScribe AI tool installation status.",
        || Command::Agents {
            action: AgentsCmd::Status,
        },
    ),
    (
        "get_mcp_status",
        "MCP enablement and registration state.",
        || Command::Mcp {
            action: Some(McpCmd::Status),
        },
    ),
    ("get_text_size", "Configured text size.", || {
        Command::Settings {
            action: SettingsCmd::TextSize { value: None },
        }
    }),
    ("get_theme", "Window theme.", || Command::Settings {
        action: SettingsCmd::Theme { value: None },
    }),
    (
        "get_app_language",
        "App UI language (with `stored` when unrecognized).",
        || Command::Settings {
            action: SettingsCmd::AppLanguage { value: None },
        },
    ),
    (
        "get_speaker_grouping",
        "Grouping thresholds for the active speaker model.",
        || Command::Settings {
            action: SettingsCmd::SpeakerGrouping { preset: None },
        },
    ),
    (
        "get_speaker_naming",
        "Naming thresholds for the active speaker model.",
        || Command::Settings {
            action: SettingsCmd::SpeakerNaming {
                expected_model: None,
                preset: None,
            },
        },
    ),
    (
        "get_library_folder",
        "Effective library folder of this connection.",
        || Command::Settings {
            action: SettingsCmd::LibraryFolder { path: None },
        },
    ),
    (
        "get_default_language",
        "Configured meeting language or auto-detection choice.",
        || Command::Settings {
            action: SettingsCmd::DefaultLanguage { value: None },
        },
    ),
    (
        "get_preferred_languages",
        "Ordered preferred languages.",
        || Command::Settings {
            action: SettingsCmd::PreferredLanguages { languages: None },
        },
    ),
    ("get_word_list", "Saved recognition hint words.", || {
        Command::Settings {
            action: SettingsCmd::WordList,
        }
    }),
    (
        "get_window_settings",
        "Saved Settings pane and window position.",
        || Command::Settings {
            action: SettingsCmd::Window,
        },
    ),
    (
        "get_import_handling",
        "How new imports store their recordings.",
        || Command::Settings {
            action: SettingsCmd::ImportHandling { value: None },
        },
    ),
    (
        "get_consent_reminder",
        "Recording consent reminder setting.",
        || Command::Settings {
            action: SettingsCmd::ConsentReminder { value: None },
        },
    ),
    (
        "get_notification_settings",
        "Notification settings.",
        || Command::Settings {
            action: SettingsCmd::Notifications { action: None },
        },
    ),
    (
        "get_calendar_settings",
        "Whether calendar invitees inform name suggestions.",
        || Command::Settings {
            action: SettingsCmd::Calendar { action: None },
        },
    ),
    (
        "get_automatic_summaries",
        "Automatic summary setting.",
        || Command::Settings {
            action: SettingsCmd::AutomaticSummaries {
                value: None,
                recorded: None,
                expect_providers: None,
            },
        },
    ),
    (
        "preview_index_repair",
        "Preview repair of the derived search index.",
        || Command::Library {
            action: LibraryCmd::Repair {
                only: vec![RepairScopeArg::Index],
                dry_run: true,
                yes: false,
                expect_search: None,
                expect_preview: None,
            },
        },
    ),
    (
        "list_people",
        "Profiles with aliases, emails, company, role, talk time, meeting and voice sample counts.",
        || Command::People { action: None },
    ),
];

impl Server {
    pub(in crate::mcp) fn command_reads() -> ToolRouter<Self> {
        let mut router = fixed_routes(Self::validated_command_reads(), false, FIXED_READS);
        for route in [
            read_route(
                "list_live_speaker_reviews",
                "Pending live speaker name reviews with review keys.",
                |p: OptionalMeetingInput| Command::Speakers {
                    action: SpeakersCmd::LiveReview {
                        meeting: p.meeting_id,
                    },
                },
            ),
            read_route(
                "get_speaker_samples",
                "Best voice sample time ranges for a speaker.",
                |p: SpeakerInput| Command::Speakers {
                    action: SpeakersCmd::Samples {
                        meeting: p.meeting_id,
                        speaker: p.speaker_id,
                    },
                },
            ),
            read_route(
                "list_person_samples",
                "A person's voice sample provenance and ranges (no vectors).",
                |p: PersonInput| Command::People {
                    action: Some(PeopleCmd::Samples { person: p.person }),
                },
            ),
            read_route(
                "get_meeting_passages",
                "Up to five passages from saved data. No audio analysis.",
                |p: MeetingInput| Command::Meeting {
                    action: MeetingCmd::ReviewPassages {
                        meeting: p.meeting_id,
                        check_audio: false,
                        expect: None,
                    },
                },
            ),
            read_route(
                "get_meeting_timeline",
                "A meeting's bookmarks and notes in time order.",
                |p: MeetingInput| Command::Meeting {
                    action: MeetingCmd::Timeline {
                        meeting: p.meeting_id,
                    },
                },
            ),
            read_route(
                "list_meeting_review_notes",
                "A meeting's review notes with stored positions and revisions.",
                |p: MeetingInput| Command::Meeting {
                    action: MeetingCmd::ReviewNotes {
                        meeting: p.meeting_id,
                        dismiss: None,
                        expect: None,
                    },
                },
            ),
            read_route(
                "show_meeting_record",
                "Full CLI meeting record (folder, recording ref, published metadata).",
                |p: MeetingInput| Command::Show {
                    meeting: p.meeting_id,
                },
            ),
            param_route(
                "ask_meeting",
                "Local keyword hits and replies wholly within [from,to) in seconds or HH:MM:SS. Ask in the source language.",
                false,
                |p: QuestionInput| {
                    (
                        Command::Meeting {
                            action: MeetingCmd::Ask {
                                meeting: p.meeting_id,
                                from: p.from,
                                to: p.to,
                            },
                        },
                        Some(p.question),
                    )
                },
            ),
            param_route(
                "find_transcript",
                "Find text or speaker labels in a saved transcript.",
                false,
                |p: FindTranscriptInput| {
                    (
                        Command::Transcript {
                            action: None,
                            args: TranscriptArgs {
                                meeting: Some(p.meeting_id),
                                speaker: p.speaker,
                                from: p.from,
                                to: p.to,
                                offset: None,
                                limit: None,
                                find_stdin: true,
                                words: false,
                                translation: None,
                            },
                        },
                        Some(p.query),
                    )
                },
            ),
            read_route(
                "list_upcoming_calendar_events",
                "Cached upcoming events and recording policies.",
                |args: UpcomingCalendarArgs| Command::Calendar {
                    action: CalendarCmd::Upcoming {
                        include_today: args.include_today.unwrap_or_default(),
                        limit: args
                            .limit
                            .unwrap_or(broscribe_integrations::upcoming::UPCOMING_DEFAULT),
                    },
                },
            ),
            read_route(
                "get_voice_passage",
                "Voice enrollment and confirmation passages.",
                |p: PassageInput| Command::Setup {
                    action: Some(Box::new(SetupCmd::Voice(VoiceArgs {
                        show_passage: true,
                        lang: p.language,
                        ..VoiceArgs::default()
                    }))),
                    args: SetupArgs::default(),
                },
            ),
            read_route(
                "list_provider_models",
                "Models from a consented provider (no meeting data sent).",
                |p: ProviderInput| Command::Providers {
                    action: ProvidersCmd::Models { id: p.id },
                },
            ),
            read_route(
                "get_template_definition",
                "A template’s instructions and baseline.",
                |p: TemplateInputId| Command::Templates {
                    action: TemplatesCmd::Show { id: p.template_id },
                },
            ),
            read_route(
                "get_calendar_status",
                "Calendar integration status (no credentials).",
                |p: IntegrationFilter| Command::Integrations {
                    action: IntegrationsCmd::Status {
                        integration: p.integration,
                    },
                },
            ),
            read_route(
                "list_calendar_accounts",
                "Connected corporate accounts, generations and grants.",
                |p: IntegrationFilter| Command::Integrations {
                    action: IntegrationsCmd::Accounts {
                        integration: p.integration,
                    },
                },
            ),
            read_route(
                "list_calendars",
                "Discover calendars and catalog generation fences.",
                |p: CalendarCatalogInput| Command::Integrations {
                    action: IntegrationsCmd::Calendars {
                        integration: p.integration,
                        account: p.account,
                    },
                },
            ),
            read_route(
                "get_calendar_login_attempt",
                "State of a calendar sign-in attempt.",
                |p: LoginAttemptInput| Command::Integrations {
                    action: IntegrationsCmd::LoginAttempt {
                        integration: p.integration,
                        attempt: p.attempt,
                    },
                },
            ),
            read_route(
                "search_directory",
                "Search connected directories by name/email with generation evidence.",
                |p: DirectoryInput| Command::People {
                    action: Some(PeopleCmd::Lookup {
                        query: Some(p.query),
                        query_stdin: false,
                        integration: p.integration,
                        account: p.account,
                    }),
                },
            ),
            read_route(
                "get_app_setting",
                "Read one desktop, recording or privacy setting.",
                |p: AppSettingInput| match p.setting {
                    ReadAppSetting::VisualContext => Command::Settings {
                        action: SettingsCmd::VisualContext {
                            dictation: None,
                            meetings: None,
                        },
                    },
                    ReadAppSetting::Switch(setting) => setting.command(SwitchArg::Status),
                },
            ),
            read_route(
                "search_people",
                "Find local profiles by name, alias, e-mail, company, role or ID.",
                |p: PeopleQueryInput| Command::People {
                    action: Some(PeopleCmd::List {
                        query: Some(p.query),
                    }),
                },
            ),
        ] {
            router.add_route(route);
        }
        router
    }
}

#[tool_router(router = validated_command_reads)]
impl Server {
    #[tool(
        description = "Dump a running app's redacted accessibility tree (requires Accessibility grant)."
    )]
    async fn dump_reader_structure(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<ReaderDumpInput>,
    ) -> CallToolResult {
        if p.app.is_some() == p.pid.is_some() {
            return reply::<Value>(Err(Error::InvalidInput(
                "supply exactly one of app or pid".into(),
            )));
        }
        self.command_read(
            &ctx,
            Command::Readers {
                action: crate::cmd::readers::ReadersCmd::Dump(crate::cmd::readers::DumpArgs {
                    app: p.app,
                    pid: p.pid,
                    output: None,
                }),
            },
        )
        .await
    }

    #[tool(description = "Check installed models; optionally run synthetic live check.")]
    async fn check_models(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<ModelHealthInput>,
    ) -> CallToolResult {
        if p.profile.is_some() && !p.live {
            return reply::<Value>(Err(Error::InvalidInput("profile requires live".into())));
        }
        self.command_read(
            &ctx,
            Command::Models {
                action: ModelsCmd::Doctor {
                    live: p.live,
                    profile: p.profile,
                },
            },
        )
        .await
    }

    #[tool(
        description = "Preview media in a file, folder or inline manifest (with skipped count)."
    )]
    async fn preview_import(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<ImportInput>,
    ) -> CallToolResult {
        match p.into_args(true) {
            Ok(args) => self.command_read(&ctx, Command::Import(args)).await,
            Err(error) => reply::<Value>(Err(error)),
        }
    }

    #[tool(description = "Library meetings with metadata and optional transcript matches.")]
    async fn list_library_meetings(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<LibraryMeetingsInput>,
    ) -> CallToolResult {
        if p.limit.is_some_and(|n| !(1..=500).contains(&n))
            || p.page_size.is_some_and(|n| !(1..=500).contains(&n))
            || (p.page_size.is_some() && (p.include_transcripts || p.limit.is_some()))
            || (p.cursor.is_some() && p.page_size.is_none())
        {
            return reply::<Value>(Err(Error::InvalidInput(
                "invalid limit, page size, cursor or include_transcripts combination".into(),
            )));
        }
        self.command_read(
            &ctx,
            Command::Meetings(MeetingsArgs {
                include_transcripts: p.include_transcripts,
                order: p.order,
                query: p.query,
                typing: Default::default(),
                person: p.person,
                query_stdin: false,
                tag: p.tag,
                topic: p.topic,
                app: p.app,
                source: p.source,
                needs_names: p.needs_names,
                has_summary: p.has_summary,
                since: p.since,
                until: p.until,
                limit: p.limit.unwrap_or(20),
                page: PageArgs {
                    page_size: p.page_size,
                    cursor: p.cursor,
                },
            }),
        )
        .await
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct DaemonEventsInput {
    /// Max wait in ms, 1–5000 (default 1000).
    wait_ms: Option<u64>,
    /// Max events, 1–100 (default 20).
    limit: Option<usize>,
}

#[tool_router(router = event_reads, vis = "pub(in crate::mcp)")]
impl Server {
    #[tool(description = "Poll a bounded batch of agent events starting with current state.")]
    async fn poll_daemon_events(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<DaemonEventsInput>,
    ) -> CallToolResult {
        let data_dir = self.data_dir.clone();
        let cancel = Cancel::of(&ctx);
        reply_value(
            until_cancelled(
                &ctx,
                self.gated(&ctx, move |lib, _| {
                    use std::time::{Duration, Instant};

                    let limit = p.limit.unwrap_or(20);
                    let wait = p.wait_ms.unwrap_or(1000);
                    if !(1..=100).contains(&limit) || !(1..=5000).contains(&wait) {
                        return Err(Error::InvalidInput(
                            "limit must be 1–100 and wait_ms 1–5000".into(),
                        ));
                    }
                    let (client, _) = agent_on_library(&data_dir, lib.root()).map_err(|error| {
                        if matches!(error, Error::DaemonUnavailable(_)) {
                            Error::DaemonUnavailable("BroScribe Agent is not running".into())
                        } else {
                            error
                        }
                    })?;
                    let mut subscription =
                        client.watch().map_err(crate::cmd::daemon::call_error)?;
                    let deadline = Instant::now() + Duration::from_millis(wait);
                    let mut events = Vec::new();
                    while events.len() < limit {
                        cancel.check()?;
                        let now = Instant::now();
                        if now >= deadline {
                            break;
                        }
                        match subscription
                            .next_event_before(deadline.min(now + Duration::from_millis(100)))
                        {
                            Ok(Some(event)) => {
                                if let broscribe_ipc::Event::State(state) = &event {
                                    check_agent_library(lib.root(), state)?;
                                }
                                events.extend(crate::cmd::daemon::watch_event(&event)?)
                            }
                            Ok(None) => break,
                            Err(error)
                                if matches!(
                                    error.kind(),
                                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                                ) => {}
                            Err(error) => return Err(Error::io("reading agent events", error)),
                        }
                    }
                    let mut out = serde_json::Map::new();
                    out.insert("events".into(), Value::Array(events));
                    Ok(Value::Object(out))
                }),
            )
            .await,
        )
    }
}
