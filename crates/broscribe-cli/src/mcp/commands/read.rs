//! Read commands and bounded agent event observation.

use super::input::*;
use super::*;

#[tool_router(router = command_reads, vis = "pub(in crate::mcp)")]
impl Server {
    #[tool(description = "Background activity, progress and actions.")]
    async fn list_activity(&self, ctx: RequestContext<RoleServer>) -> CallToolResult {
        self.command_read(&ctx, Command::Activity { watch: false })
            .await
    }

    #[tool(description = "Preview speaker re-resolution under the active voice model.")]
    async fn preview_identity_reresolution(
        &self,
        ctx: RequestContext<RoleServer>,
    ) -> CallToolResult {
        self.command_read(
            &ctx,
            Command::Identity {
                action: IdentityCmd::ReResolve {
                    dry_run: true,
                    expect_search: None,
                    expect_preview: None,
                },
            },
        )
        .await
    }

    #[tool(description = "Active recording session, capture health, preview and reader state.")]
    async fn get_recording_status(&self, ctx: RequestContext<RoleServer>) -> CallToolResult {
        self.command_read(
            &ctx,
            Command::Record {
                action: RecordCmd::Status,
            },
        )
        .await
    }

    #[tool(
        description = "Dictation and worker states, metrics, enabled shortcuts and Recents count; no dictated text or audio."
    )]
    async fn get_dictation_status(&self, ctx: RequestContext<RoleServer>) -> CallToolResult {
        self.command_read(
            &ctx,
            Command::Dictate {
                action: DictateCmd::Status,
            },
        )
        .await
    }

    #[tool(description = "Agent status, recordings, permissions and prompts.")]
    async fn get_daemon_status(&self, ctx: RequestContext<RoleServer>) -> CallToolResult {
        self.command_read(
            &ctx,
            Command::Daemon {
                action: DaemonCmd::Status,
            },
        )
        .await
    }

    #[tool(description = "Pending meeting detection prompts.")]
    async fn list_recording_prompts(&self, ctx: RequestContext<RoleServer>) -> CallToolResult {
        self.command_read(
            &ctx,
            Command::Record {
                action: RecordCmd::Prompts,
            },
        )
        .await
    }

    #[tool(description = "Queued/running jobs, run tokens, progress and failures.")]
    async fn get_queue_status(&self, ctx: RequestContext<RoleServer>) -> CallToolResult {
        self.command_read(
            &ctx,
            Command::Queue {
                action: QueueCmd::Status,
            },
        )
        .await
    }

    #[tool(description = "Background speaker recheck progress and latest report.")]
    async fn get_identity_status(&self, ctx: RequestContext<RoleServer>) -> CallToolResult {
        self.command_read(
            &ctx,
            Command::Identity {
                action: IdentityCmd::Status,
            },
        )
        .await
    }

    #[tool(description = "Pending live speaker name reviews with review keys.")]
    async fn list_live_speaker_reviews(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<OptionalMeetingInput>,
    ) -> CallToolResult {
        self.command_read(
            &ctx,
            Command::Speakers {
                action: SpeakersCmd::LiveReview {
                    meeting: p.meeting_id,
                },
            },
        )
        .await
    }

    #[tool(description = "Best voice sample time ranges for a speaker.")]
    async fn get_speaker_samples(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<SpeakerInput>,
    ) -> CallToolResult {
        self.command_read(
            &ctx,
            Command::Speakers {
                action: SpeakersCmd::Samples {
                    meeting: p.meeting_id,
                    speaker: p.speaker_id,
                },
            },
        )
        .await
    }

    #[tool(description = "A person's voice sample provenance and ranges (no vectors).")]
    async fn list_person_samples(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<PersonInput>,
    ) -> CallToolResult {
        self.command_read(
            &ctx,
            Command::People {
                action: Some(PeopleCmd::Samples { person: p.person }),
            },
        )
        .await
    }

    #[tool(description = "Meeting tags with counts and recorded app IDs.")]
    async fn get_library_filters(&self, ctx: RequestContext<RoleServer>) -> CallToolResult {
        self.command_read(
            &ctx,
            Command::Library {
                action: LibraryCmd::Filters,
            },
        )
        .await
    }

    #[tool(description = "Library disk use by kind, models and free space per volume.")]
    async fn get_library_disk_usage(&self, ctx: RequestContext<RoleServer>) -> CallToolResult {
        self.command_read(
            &ctx,
            // Without `meetings`: an assistant gets totals, no titles.
            Command::Library {
                action: LibraryCmd::DiskUsage { meetings: false },
            },
        )
        .await
    }

    #[tool(description = "Check index/library integrity, pending repairs and unreadable files.")]
    async fn check_library(&self, ctx: RequestContext<RoleServer>) -> CallToolResult {
        self.command_read(
            &ctx,
            Command::Library {
                action: LibraryCmd::Check,
            },
        )
        .await
    }

    #[tool(description = "A meeting's bookmarks and notes in time order.")]
    async fn get_meeting_timeline(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<MeetingInput>,
    ) -> CallToolResult {
        self.command_read(
            &ctx,
            Command::Meeting {
                action: MeetingCmd::Timeline {
                    meeting: p.meeting_id,
                },
            },
        )
        .await
    }

    #[tool(description = "A meeting's review notes with stored positions and revisions.")]
    async fn list_meeting_review_notes(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<MeetingInput>,
    ) -> CallToolResult {
        self.command_read(
            &ctx,
            Command::Meeting {
                action: MeetingCmd::ReviewNotes {
                    meeting: p.meeting_id,
                    dismiss: None,
                    expect: None,
                },
            },
        )
        .await
    }

    #[tool(description = "Full CLI meeting record (folder, recording ref, published metadata).")]
    async fn show_meeting_record(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<MeetingInput>,
    ) -> CallToolResult {
        self.command_read(
            &ctx,
            Command::Show {
                meeting: p.meeting_id,
            },
        )
        .await
    }

    #[tool(description = "Find text or speaker labels in a saved transcript.")]
    async fn find_transcript(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<FindTranscriptInput>,
    ) -> CallToolResult {
        self.command_read_stdin(
            &ctx,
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
            p.query,
        )
        .await
    }

    #[tool(description = "Build, signing, architecture and licence info.")]
    async fn get_about(&self, ctx: RequestContext<RoleServer>) -> CallToolResult {
        self.command_read(
            &ctx,
            Command::App {
                action: AppCmd::About,
            },
        )
        .await
    }

    #[tool(description = "CLI and MCP version.")]
    async fn get_version(&self, ctx: RequestContext<RoleServer>) -> CallToolResult {
        self.command_read(&ctx, Command::Version).await
    }

    #[tool(description = "Maintenance mode and agent observation.")]
    async fn get_maintenance_status(&self, ctx: RequestContext<RoleServer>) -> CallToolResult {
        self.command_read(
            &ctx,
            Command::Maintenance {
                action: MaintenanceCmd::Status,
            },
        )
        .await
    }

    #[tool(description = "Desktop app notification and Accessibility permissions.")]
    async fn get_app_permissions(&self, ctx: RequestContext<RoleServer>) -> CallToolResult {
        self.command_read(
            &ctx,
            Command::App {
                action: AppCmd::Permissions { request: None },
            },
        )
        .await
    }

    #[tool(description = "Agent meeting detection and app policies.")]
    async fn get_detection_status(&self, ctx: RequestContext<RoleServer>) -> CallToolResult {
        self.command_read(
            &ctx,
            Command::Detect {
                action: DetectCmd::Status,
            },
        )
        .await
    }

    #[tool(description = "Cached upcoming events and recording policies.")]
    async fn list_upcoming_calendar_events(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(args): Parameters<UpcomingCalendarArgs>,
    ) -> CallToolResult {
        self.command_read(
            &ctx,
            Command::Calendar {
                action: CalendarCmd::Upcoming {
                    include_today: args.include_today.unwrap_or_default(),
                    limit: args
                        .limit
                        .unwrap_or(broscribe_integrations::upcoming::UPCOMING_DEFAULT),
                },
            },
        )
        .await
    }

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

    #[tool(description = "Microphones and the system default.")]
    async fn list_audio_devices(&self, ctx: RequestContext<RoleServer>) -> CallToolResult {
        self.command_read(
            &ctx,
            Command::Audio {
                action: AudioCmd::Devices,
            },
        )
        .await
    }

    #[tool(description = "Microphone pin and whether it is connected.")]
    async fn get_microphone_pin(&self, ctx: RequestContext<RoleServer>) -> CallToolResult {
        self.command_read(
            &ctx,
            Command::Audio {
                action: AudioCmd::PinStatus,
            },
        )
        .await
    }

    #[tool(description = "Saved audio checks and the echo choice.")]
    async fn get_audio_check_status(&self, ctx: RequestContext<RoleServer>) -> CallToolResult {
        self.command_read(
            &ctx,
            Command::Audio {
                action: AudioCmd::CheckStatus,
            },
        )
        .await
    }

    #[tool(description = "Registered models, local installation state and active roles.")]
    async fn list_models(&self, ctx: RequestContext<RoleServer>) -> CallToolResult {
        self.command_read(
            &ctx,
            Command::Models {
                action: ModelsCmd::List,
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

    #[tool(description = "Estimate profile download size, disk space and memory.")]
    async fn get_setup_model_check(&self, ctx: RequestContext<RoleServer>) -> CallToolResult {
        self.command_read(
            &ctx,
            Command::Setup {
                action: Some(Box::new(SetupCmd::ModelCheck)),
                args: SetupArgs::default(),
            },
        )
        .await
    }

    #[tool(description = "Count and size of kept enrollment readings.")]
    async fn get_voice_enrollment_status(&self, ctx: RequestContext<RoleServer>) -> CallToolResult {
        self.command_read(
            &ctx,
            Command::Setup {
                action: Some(Box::new(SetupCmd::VoiceStatus)),
                args: SetupArgs::default(),
            },
        )
        .await
    }

    #[tool(description = "Setup completion, deferral and Accessibility status.")]
    async fn get_setup_status(&self, ctx: RequestContext<RoleServer>) -> CallToolResult {
        self.command_read(
            &ctx,
            Command::Setup {
                action: None,
                args: SetupArgs {
                    non_interactive: true,
                    ..Default::default()
                },
            },
        )
        .await
    }

    #[tool(description = "Voice enrollment and confirmation passages.")]
    async fn get_voice_passage(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<PassageInput>,
    ) -> CallToolResult {
        self.command_read(
            &ctx,
            Command::Setup {
                action: Some(Box::new(SetupCmd::Voice(VoiceArgs {
                    show_passage: true,
                    lang: p.language,
                    ..VoiceArgs::default()
                }))),
                args: SetupArgs::default(),
            },
        )
        .await
    }

    #[tool(description = "Check configuration, library, models, enrollment and decoders.")]
    async fn get_setup_diagnostics(&self, ctx: RequestContext<RoleServer>) -> CallToolResult {
        self.command_read(&ctx, Command::Doctor).await
    }

    #[tool(description = "Registered providers, availability and consent terms.")]
    async fn list_providers(&self, ctx: RequestContext<RoleServer>) -> CallToolResult {
        self.command_read(
            &ctx,
            Command::Providers {
                action: ProvidersCmd::List,
            },
        )
        .await
    }

    #[tool(description = "Models from a consented provider (no meeting data sent).")]
    async fn list_provider_models(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<ProviderInput>,
    ) -> CallToolResult {
        self.command_read(
            &ctx,
            Command::Providers {
                action: ProvidersCmd::Models { id: p.id },
            },
        )
        .await
    }

    #[tool(description = "Saved summary instructions and default template.")]
    async fn get_summary_instructions(&self, ctx: RequestContext<RoleServer>) -> CallToolResult {
        self.command_read(
            &ctx,
            Command::Enrich {
                args: EnrichArgs::default(),
                action: Some(EnrichCmd::Instructions {
                    action: InstructionsCmd::Show,
                }),
            },
        )
        .await
    }

    #[tool(description = "A template’s instructions and baseline.")]
    async fn get_template_definition(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<TemplateInputId>,
    ) -> CallToolResult {
        self.command_read(
            &ctx,
            Command::Templates {
                action: TemplatesCmd::Show { id: p.template_id },
            },
        )
        .await
    }

    #[tool(description = "Calendar integration status (no credentials).")]
    async fn get_calendar_status(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<IntegrationFilter>,
    ) -> CallToolResult {
        self.command_read(
            &ctx,
            Command::Integrations {
                action: IntegrationsCmd::Status {
                    integration: p.integration,
                },
            },
        )
        .await
    }

    #[tool(description = "Connected corporate accounts, generations and grants.")]
    async fn list_calendar_accounts(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<IntegrationFilter>,
    ) -> CallToolResult {
        self.command_read(
            &ctx,
            Command::Integrations {
                action: IntegrationsCmd::Accounts {
                    integration: p.integration,
                },
            },
        )
        .await
    }

    #[tool(description = "Discover calendars and catalog generation fences.")]
    async fn list_calendars(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<CalendarCatalogInput>,
    ) -> CallToolResult {
        self.command_read(
            &ctx,
            Command::Integrations {
                action: IntegrationsCmd::Calendars {
                    integration: p.integration,
                    account: p.account,
                },
            },
        )
        .await
    }

    #[tool(description = "State of a calendar sign-in attempt.")]
    async fn get_calendar_login_attempt(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<LoginAttemptInput>,
    ) -> CallToolResult {
        self.command_read(
            &ctx,
            Command::Integrations {
                action: IntegrationsCmd::LoginAttempt {
                    integration: p.integration,
                    attempt: p.attempt,
                },
            },
        )
        .await
    }

    #[tool(description = "Search connected directories by name/email with generation evidence.")]
    async fn search_directory(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<DirectoryInput>,
    ) -> CallToolResult {
        self.command_read(
            &ctx,
            Command::People {
                action: Some(PeopleCmd::Lookup {
                    query: Some(p.query),
                    query_stdin: false,
                    integration: p.integration,
                    account: p.account,
                }),
            },
        )
        .await
    }

    #[tool(description = "BroScribe AI tool installation status.")]
    async fn get_agent_tools_status(&self, ctx: RequestContext<RoleServer>) -> CallToolResult {
        self.command_read(
            &ctx,
            Command::Agents {
                action: AgentsCmd::Status,
            },
        )
        .await
    }

    #[tool(description = "MCP enablement and registration state.")]
    async fn get_mcp_status(&self, ctx: RequestContext<RoleServer>) -> CallToolResult {
        self.command_read(
            &ctx,
            Command::Mcp {
                action: Some(McpCmd::Status),
            },
        )
        .await
    }

    #[tool(description = "One desktop or recording presentation setting.")]
    async fn get_app_setting(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<AppSettingInput>,
    ) -> CallToolResult {
        self.command_read(&ctx, p.setting.command(SwitchArg::Status))
            .await
    }

    #[tool(description = "Configured text size.")]
    async fn get_text_size(&self, ctx: RequestContext<RoleServer>) -> CallToolResult {
        self.command_read(
            &ctx,
            Command::Settings {
                action: SettingsCmd::TextSize { value: None },
            },
        )
        .await
    }

    #[tool(description = "Window theme.")]
    async fn get_theme(&self, ctx: RequestContext<RoleServer>) -> CallToolResult {
        self.command_read(
            &ctx,
            Command::Settings {
                action: SettingsCmd::Theme { value: None },
            },
        )
        .await
    }

    #[tool(description = "App UI language (with `stored` when unrecognized).")]
    async fn get_app_language(&self, ctx: RequestContext<RoleServer>) -> CallToolResult {
        self.command_read(
            &ctx,
            Command::Settings {
                action: SettingsCmd::AppLanguage { value: None },
            },
        )
        .await
    }

    #[tool(description = "Grouping thresholds for the active speaker model.")]
    async fn get_speaker_grouping(&self, ctx: RequestContext<RoleServer>) -> CallToolResult {
        self.command_read(
            &ctx,
            Command::Settings {
                action: SettingsCmd::SpeakerGrouping { preset: None },
            },
        )
        .await
    }

    #[tool(description = "Naming thresholds for the active speaker model.")]
    async fn get_speaker_naming(&self, ctx: RequestContext<RoleServer>) -> CallToolResult {
        self.command_read(
            &ctx,
            Command::Settings {
                action: SettingsCmd::SpeakerNaming {
                    expected_model: None,
                    preset: None,
                },
            },
        )
        .await
    }

    #[tool(description = "Effective library folder of this connection.")]
    async fn get_library_folder(&self, ctx: RequestContext<RoleServer>) -> CallToolResult {
        self.command_read(
            &ctx,
            Command::Settings {
                action: SettingsCmd::LibraryFolder { path: None },
            },
        )
        .await
    }

    #[tool(description = "Configured meeting language or auto-detection choice.")]
    async fn get_default_language(&self, ctx: RequestContext<RoleServer>) -> CallToolResult {
        self.command_read(
            &ctx,
            Command::Settings {
                action: SettingsCmd::DefaultLanguage { value: None },
            },
        )
        .await
    }

    #[tool(description = "Ordered preferred languages.")]
    async fn get_preferred_languages(&self, ctx: RequestContext<RoleServer>) -> CallToolResult {
        self.command_read(
            &ctx,
            Command::Settings {
                action: SettingsCmd::PreferredLanguages { languages: None },
            },
        )
        .await
    }

    #[tool(description = "Saved recognition hint words.")]
    async fn get_word_list(&self, ctx: RequestContext<RoleServer>) -> CallToolResult {
        self.command_read(
            &ctx,
            Command::Settings {
                action: SettingsCmd::WordList,
            },
        )
        .await
    }

    #[tool(description = "Saved Settings pane and window position.")]
    async fn get_window_settings(&self, ctx: RequestContext<RoleServer>) -> CallToolResult {
        self.command_read(
            &ctx,
            Command::Settings {
                action: SettingsCmd::Window,
            },
        )
        .await
    }

    #[tool(description = "How new imports store their recordings.")]
    async fn get_import_handling(&self, ctx: RequestContext<RoleServer>) -> CallToolResult {
        self.command_read(
            &ctx,
            Command::Settings {
                action: SettingsCmd::ImportHandling { value: None },
            },
        )
        .await
    }

    #[tool(description = "Recording consent reminder setting.")]
    async fn get_consent_reminder(&self, ctx: RequestContext<RoleServer>) -> CallToolResult {
        self.command_read(
            &ctx,
            Command::Settings {
                action: SettingsCmd::ConsentReminder { value: None },
            },
        )
        .await
    }

    #[tool(description = "Notification settings.")]
    async fn get_notification_settings(&self, ctx: RequestContext<RoleServer>) -> CallToolResult {
        self.command_read(
            &ctx,
            Command::Settings {
                action: SettingsCmd::Notifications { action: None },
            },
        )
        .await
    }

    #[tool(description = "Whether calendar invitees inform name suggestions.")]
    async fn get_calendar_settings(&self, ctx: RequestContext<RoleServer>) -> CallToolResult {
        self.command_read(
            &ctx,
            Command::Settings {
                action: SettingsCmd::Calendar { action: None },
            },
        )
        .await
    }

    #[tool(description = "Automatic summary setting.")]
    async fn get_automatic_summaries(&self, ctx: RequestContext<RoleServer>) -> CallToolResult {
        self.command_read(
            &ctx,
            Command::Settings {
                action: SettingsCmd::AutomaticSummaries {
                    value: None,
                    recorded: None,
                    expect_providers: None,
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

    #[tool(description = "Preview repair of the derived search index.")]
    async fn preview_index_repair(&self, ctx: RequestContext<RoleServer>) -> CallToolResult {
        self.command_read(
            &ctx,
            Command::Library {
                action: LibraryCmd::Repair {
                    only: vec![RepairScopeArg::Index],
                    dry_run: true,
                    yes: false,
                    expect_search: None,
                    expect_preview: None,
                },
            },
        )
        .await
    }

    #[tool(
        description = "Profiles with aliases, emails, company, role, talk time, meeting and voice sample counts."
    )]
    async fn list_people(&self, ctx: RequestContext<RoleServer>) -> CallToolResult {
        self.command_read(&ctx, Command::People { action: None })
            .await
    }

    #[tool(description = "Find local profiles by name, alias, e-mail, company, role or ID.")]
    async fn search_people(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<PeopleQueryInput>,
    ) -> CallToolResult {
        self.command_read(
            &ctx,
            Command::People {
                action: Some(PeopleCmd::List {
                    query: Some(p.query),
                }),
            },
        )
        .await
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
        reply(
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
                    Ok(json!({ "events": events }))
                }),
            )
            .await,
        )
    }
}
