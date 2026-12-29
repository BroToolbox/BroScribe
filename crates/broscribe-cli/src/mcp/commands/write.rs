//! Recording, library, settings and integration commands that change state.

use super::input::*;
use super::*;

const FIXED_WRITES: &[FixedCommand] = &[
    (
        "repair_library_index",
        "Reconcile or rebuild the derived search index from library files.",
        || Command::Library {
            action: LibraryCmd::Repair {
                only: vec![RepairScopeArg::Index],
                dry_run: false,
                yes: true,
                expect_search: None,
                expect_preview: None,
            },
        },
    ),
    (
        "start_daemon",
        "Start the background recording agent and report its status.",
        || Command::Daemon {
            action: DaemonCmd::Start,
        },
    ),
    (
        "install_daemon",
        "Register the background agent to start at login.",
        || Command::Daemon {
            action: DaemonCmd::Install,
        },
    ),
    (
        "show_app",
        "Ask the running desktop app to show its main window.",
        || Command::App {
            action: AppCmd::Show,
        },
    ),
    (
        "check_microphone",
        "Capture a two-second microphone sample and report its level.",
        || Command::Setup {
            action: Some(Box::new(SetupCmd::MicTest)),
            args: SetupArgs::default(),
        },
    ),
    (
        "clear_summary_instructions",
        "Clear the instructions for future summaries.",
        || Command::Enrich {
            action: Some(EnrichCmd::Instructions {
                action: InstructionsCmd::Clear,
            }),
            args: EnrichArgs::default(),
        },
    ),
    (
        "connect_system_calendar",
        "Request native calendar permission through the background agent.",
        || Command::Integrations {
            action: IntegrationsCmd::Login {
                integration: IntegrationArg::SystemCalendar,
                attempt: AttemptArg::default(),
            },
        },
    ),
    (
        "stop_daemon",
        "Stop an idle background agent. Refuses when there is active work.",
        || Command::Daemon {
            action: DaemonCmd::Stop,
        },
    ),
];

impl Server {
    pub(in crate::mcp) fn command_writes() -> ToolRouter<Self> {
        let mut router = fixed_routes(Self::validated_command_writes(), true, FIXED_WRITES);
        for route in [
            write_route(
                "start_recording",
                "Start a recording via the agent.",
                |p: StartRecordingInput| Command::Record {
                    action: RecordCmd::Start {
                        app: p.app,
                        title: p.title,
                        setup: p.setup.map(Into::into),
                    },
                },
            ),
            write_route(
                "pause_recording",
                "Pause an active recording session.",
                |p: SessionInput| Command::Record {
                    action: RecordCmd::Pause {
                        session: session(p.session_id),
                    },
                },
            ),
            write_route(
                "resume_recording",
                "Resume a paused recording session.",
                |p: SessionInput| Command::Record {
                    action: RecordCmd::Resume {
                        session: session(p.session_id),
                    },
                },
            ),
            write_route(
                "stop_recording",
                "Stop recording and queue final processing.",
                |p: SessionInput| Command::Record {
                    action: RecordCmd::Stop {
                        session: session(p.session_id),
                    },
                },
            ),
            write_route(
                "process_recording_now",
                "Transcribe the recording so far while capture continues.",
                |p: SessionInput| Command::Record {
                    action: RecordCmd::ProcessNow {
                        session: session(p.session_id),
                    },
                },
            ),
            write_route(
                "bookmark_recording",
                "Add a bookmark to a recording session.",
                |p: BookmarkRecordingInput| Command::Record {
                    action: RecordCmd::Bookmark {
                        session: session(p.session_id),
                        label: p.label,
                    },
                },
            ),
            write_route(
                "note_recording",
                "Save a timestamped note in a recording session.",
                |p: NoteRecordingInput| Command::Record {
                    action: RecordCmd::Note {
                        session: session(p.session_id),
                        text: p.text,
                    },
                },
            ),
            write_route(
                "set_recording_language",
                "Set a recording session's language (BCP 47).",
                |p: LangRecordingInput| Command::Record {
                    action: RecordCmd::Lang {
                        session: session(p.session_id),
                        language: p.language,
                    },
                },
            ),
            write_route(
                "tag_recording",
                "Add or remove tags on a recording session.",
                |p: TagRecordingInput| Command::Record {
                    action: RecordCmd::Tag {
                        session: session(p.session_id),
                        changes: p.changes,
                    },
                },
            ),
            write_route(
                "set_recording_participant",
                "Confirm or remove a live participant without learning a voice.",
                |p: ParticipantRecordingInput| Command::Record {
                    action: RecordCmd::Participant {
                        action: p.action,
                        person: p.person,
                        session: Some(p.session_id),
                    },
                },
            ),
            write_route(
                "set_recording_title",
                "Rename an active or stopped recording before publish.",
                |p: TitleRecordingInput| Command::Record {
                    action: RecordCmd::Title {
                        title: Some(p.title),
                        stdin: false,
                        session: Some(p.session_id),
                    },
                },
            ),
            write_route(
                "retry_recording",
                "Retry saving a stopped recording whose final job failed.",
                |p: SessionInput| Command::Record {
                    action: RecordCmd::Retry {
                        session: p.session_id,
                    },
                },
            ),
            write_route(
                "answer_recording_prompt",
                "Record or ignore a prompt that is still pending.",
                |p: RecordingPromptInput| Command::Record {
                    action: RecordCmd::Answer {
                        id: p.prompt_id,
                        action: p.action,
                    },
                },
            ),
            write_route(
                "attribute_live_turn",
                "Name, confirm or clear a live turn using its preview evidence.",
                |p: LiveAttributeInput| Command::Record {
                    action: RecordCmd::LiveAttribute {
                        session: Some(p.session_id),
                        turn: p.turn_id,
                        revision: p.revision,
                        epoch: p.epoch,
                        evidence: p.evidence,
                        name: p.name,
                        name_stdin: false,
                        confirm: p.confirm,
                        clear: p.clear,
                    },
                },
            ),
            write_route(
                "dismiss_live_speaker_review",
                "Leave an exact live review decision as transcribed. Refuses a changed item.",
                |p: LiveDismissInput| Command::Speakers {
                    action: SpeakersCmd::LiveDismiss {
                        meeting: p.meeting_id,
                        decision: p.decision,
                        review_key: p.review_key,
                    },
                },
            ),
            write_route(
                "queue_reprocess_meeting",
                "Queue transcription or full reprocessing of an existing meeting.",
                |p: ReprocessInput| {
                    Command::Reprocess(ReprocessArgs {
                        meeting: p.meeting_id,
                        profile: p.profile,
                        asr_only: p.asr_only,
                        lang: p.language,
                        queue: true,
                        expect_speech_profile: None,
                        expect_retention: None,
                        expect_search: None,
                    })
                },
            ),
            write_route(
                "check_recording_file",
                "Reconcile saved recording availability. A restored file must match its stored hash.",
                |p: MeetingInput| Command::Meeting {
                    action: MeetingCmd::CheckRecording {
                        meeting: p.meeting_id,
                    },
                },
            ),
            write_route(
                "prepare_meeting_audio",
                "Prepare the playback cache of an available recording.",
                |p: MeetingInput| Command::Meeting {
                    action: MeetingCmd::PrepareAudio {
                        meeting: p.meeting_id,
                    },
                },
            ),
            write_route(
                "export_meeting_clip",
                "Export a meeting audio range to a new .wav outside the library/data dir.",
                |p: MeetingClipInput| Command::Meeting {
                    action: MeetingCmd::Clip {
                        meeting: p.meeting_id,
                        from: p.from,
                        to: p.to,
                        out: Some(p.out),
                        spec_stdin: false,
                    },
                },
            ),
            write_route(
                "export_person_clip",
                "Export a voice sample to a new .wav outside the library/data dir.",
                |p: PersonClipInput| Command::People {
                    action: Some(PeopleCmd::Clip {
                        person: p.person,
                        sample: p.sample_id,
                        out: p.out,
                    }),
                },
            ),
            write_route(
                "undo_person_edit",
                "Undo one person edit by its undo receipt. Refuses if another edit superseded it.",
                |p: UndoPersonInput| Command::People {
                    action: Some(PeopleCmd::UndoEdit {
                        person: p.person,
                        undo_id: p.undo_id,
                    }),
                },
            ),
            write_route(
                "request_app_permission",
                "Request one OS permission through the running desktop app.",
                |p: AppPermissionInput| Command::App {
                    action: AppCmd::Permissions {
                        request: Some(p.permission),
                    },
                },
            ),
            write_route(
                "set_app_setting",
                "Set one desktop or recording presentation setting.",
                |p: SetAppSettingInput| p.setting.command(switch(p.enabled)),
            ),
            write_route(
                "set_text_size",
                "Change the text size used by BroScribe windows.",
                |p: TextSizeInput| Command::Settings {
                    action: SettingsCmd::TextSize {
                        value: Some(p.size),
                    },
                },
            ),
            write_route("set_theme", "Set window theme.", |p: ThemeInput| {
                Command::Settings {
                    action: SettingsCmd::Theme {
                        value: Some(p.theme),
                    },
                }
            }),
            write_route(
                "set_app_language",
                "Set app UI language.",
                |p: AppLanguageInput| Command::Settings {
                    action: SettingsCmd::AppLanguage {
                        value: Some(p.language),
                    },
                },
            ),
            write_route(
                "set_speaker_grouping",
                "Apply a grouping preset or custom percentages for the active embedding model.",
                |p: GroupingInput| Command::Settings {
                    action: SettingsCmd::SpeakerGrouping {
                        preset: Some(p.preset.into_cli()),
                    },
                },
            ),
            write_route(
                "set_speaker_naming",
                "Apply a naming preset or custom percentages for the active embedding model.",
                |p: NamingInput| Command::Settings {
                    action: SettingsCmd::SpeakerNaming {
                        expected_model: None,
                        preset: Some(p.preset.into_cli()),
                    },
                },
            ),
            write_route(
                "set_default_language",
                "Set the default meeting language or choose auto-detection.",
                |p: DefaultLanguageInput| Command::Settings {
                    action: SettingsCmd::DefaultLanguage {
                        value: Some(p.language),
                    },
                },
            ),
            write_route(
                "set_preferred_languages",
                "Set ordered preferred languages.",
                |p: PreferredLanguagesInput| Command::Settings {
                    action: SettingsCmd::PreferredLanguages {
                        languages: Some(p.languages),
                    },
                },
            ),
            write_route(
                "set_import_handling",
                "Set the default handling for imported recordings.",
                |p: SetHandlingInput| Command::Settings {
                    action: SettingsCmd::ImportHandling {
                        value: Some(p.handling.into()),
                    },
                },
            ),
            write_route(
                "enable_consent_reminder",
                "Turn on the recording consent reminder.",
                |_: EnableConsentReminderInput| Command::Settings {
                    action: SettingsCmd::ConsentReminder {
                        value: Some(OnOff::On),
                    },
                },
            ),
            write_route(
                "set_notification_settings",
                "Change notification settings; omitted ones are kept.",
                |p: NotificationsSetArgs| Command::Settings {
                    action: SettingsCmd::Notifications {
                        action: Some(NotificationsCmd::Set(p)),
                    },
                },
            ),
            write_route(
                "set_calendar_invitee_suggestions",
                "Set whether calendar invitees inform name suggestions.",
                |p: ToggleInput| Command::Settings {
                    action: SettingsCmd::Calendar {
                        action: Some(CalendarSettingsCmd::Set {
                            use_invitees_for_suggestions: p.enabled,
                        }),
                    },
                },
            ),
            write_route(
                "pull_model",
                "Download a model and verify it before installation.",
                |p: PullModelInput| Command::Models {
                    action: ModelsCmd::Pull {
                        id: p.id,
                        allow_unverified_license: false,
                        expect_license: None,
                        force: p.force,
                        cancel_on_stdin_eof: false,
                        pause_on_stdin_eof: false,
                    },
                },
            ),
            write_route(
                "use_model",
                "Select a model for a role. Changing `speaker_embedding` may re-embed.",
                |p: UseModelInput| Command::Models {
                    action: ModelsCmd::Use {
                        id: p.id,
                        role: p.role,
                        allow_unverified_license: false,
                        require_installed: false,
                        expect_search: None,
                        preselect_asr_from: None,
                        preselect_languages: Vec::new(),
                    },
                },
            ),
            write_route(
                "set_setup_deferred",
                "Defer or resume the setup assistant without losing completed steps.",
                |p: DeferInput| Command::Setup {
                    action: Some(Box::new(if p.enabled {
                        SetupCmd::Defer
                    } else {
                        SetupCmd::Resume
                    })),
                    args: SetupArgs::default(),
                },
            ),
            write_route(
                "setup_recording_access",
                "Check/record setup audio permissions; optionally request one.",
                |p: RecordingPermissionInput| Command::Setup {
                    action: Some(Box::new(SetupCmd::RecordingAccess {
                        request: p.permission,
                    })),
                    args: SetupArgs::default(),
                },
            ),
            write_route(
                "complete_setup_step",
                "Mark a setup step complete.",
                |p: SetupStepInput| Command::Setup {
                    action: Some(Box::new(p.step.into_cli())),
                    args: SetupArgs::default(),
                },
            ),
            write_stdin_route(
                "create_template",
                "Create a reusable template under a new ID.",
                |p: NewTemplateInput| {
                    (
                        Command::Templates {
                            action: TemplatesCmd::New {
                                id: p.template_id,
                                stdin: true,
                            },
                        },
                        json!({ "name": p.name, "description": p.description, "body": p.body })
                            .to_string(),
                    )
                },
            ),
            write_stdin_route(
                "edit_template",
                "Edit a template.",
                |p: EditTemplateInput| {
                    (Command::Templates { action: TemplatesCmd::Edit{ id: p.template_id, stdin: true } }, json!({ "name": p.name, "description": p.description, "body": p.body, "baseline": p.baseline }).to_string())
                },
            ),
            write_route(
                "set_template_automatic",
                "Choose whether to run a template after automatic summaries.",
                |p: TemplateAutoInput| Command::Templates {
                    action: TemplatesCmd::Auto {
                        action: if p.enabled {
                            TemplatesAutoCmd::Add { id: p.template_id }
                        } else {
                            TemplatesAutoCmd::Remove { id: p.template_id }
                        },
                    },
                },
            ),
            write_stdin_route(
                "set_summary_instructions",
                "Save instructions for future summaries.",
                |p: InstructionsInput| {
                    (
                        Command::Enrich {
                            action: Some(EnrichCmd::Instructions {
                                action: InstructionsCmd::Set { stdin: true },
                            }),
                            args: EnrichArgs::default(),
                        },
                        p.instructions,
                    )
                },
            ),
            write_route(
                "set_default_summary_template",
                "Choose the template future summaries follow.",
                |p: DefaultTemplateInput| Command::Enrich {
                    action: Some(EnrichCmd::Template {
                        action: match p.template.0 {
                            Some(id) => DefaultTemplateCmd::Set { id },
                            None => DefaultTemplateCmd::Clear { expect: None },
                        },
                    }),
                    args: EnrichArgs::default(),
                },
            ),
            write_route(
                "configure_provider",
                "Set an HTTP provider's server URL and model. The user manages credentials.",
                |p: ProviderConfigurationInput| Command::Providers {
                    action: ProvidersCmd::Configure {
                        id: p.id,
                        base_url: p.base_url,
                        model: p.model,
                    },
                },
            ),
            write_route(
                "disable_provider",
                "Disable a provider and withdraw its existing consent.",
                |p: ProviderInput| Command::Providers {
                    action: ProvidersCmd::Disable { id: p.id },
                },
            ),
            write_route(
                "test_provider",
                "Send a tiny invented prompt to test the configured provider.",
                |p: ProviderInput| Command::Providers {
                    action: ProvidersCmd::Test { id: p.id },
                },
            ),
            write_route(
                "prefer_provider",
                "Prefer an already enabled provider for future summaries.",
                |p: ProviderInput| Command::Providers {
                    action: ProvidersCmd::Prefer { id: p.id },
                },
            ),
            write_route(
                "cache_person_photo",
                "Cache a directory photo for an existing person using the selected account.",
                |p: PersonPhotoInput| Command::People {
                    action: Some(PeopleCmd::Photo {
                        person: p.person,
                        account: p.account,
                    }),
                },
            ),
            write_route(
                "configure_google_calendar",
                "Set public Google OAuth client ID (secret stays in CLI/app).",
                |p: CalendarClientInput| Command::Integrations {
                    action: IntegrationsCmd::Setup {
                        integration: IntegrationArg::Google,
                        client_id: Some(p.client_id),
                        client_secret_stdin: false,
                        calendar_ids: vec![],
                        clear_calendars: false,
                        spec_stdin: false,
                        clear_client_secret: false,
                    },
                },
            ),
            write_route(
                "select_system_calendars",
                "Replace the native calendar selection; an empty list clears it.",
                |p: SystemCalendarsInput| Command::Integrations {
                    action: IntegrationsCmd::Setup {
                        integration: IntegrationArg::SystemCalendar,
                        client_id: None,
                        client_secret_stdin: false,
                        clear_calendars: p.calendar_ids.is_empty(),
                        calendar_ids: p.calendar_ids,
                        spec_stdin: false,
                        clear_client_secret: false,
                    },
                },
            ),
            write_stdin_route(
                "remove_selected_calendar",
                "Stop syncing one selected Microsoft calendar while keeping other routes.",
                |p: RemoveCalendarInput| {
                    (
                        Command::Integrations {
                            action: IntegrationsCmd::RemoveCalendar {
                                integration: IntegrationArg::MicrosoftGraph,
                                account: p.account,
                                generation: p.generation,
                                selection_generation: p.selection_generation,
                                spec_stdin: true,
                            },
                        },
                        json!({ "target": p.target }).to_string(),
                    )
                },
            ),
            write_route(
                "sync_calendars",
                "Refresh selected calendars for one or all connected integrations.",
                |p: IntegrationFilter| Command::Integrations {
                    action: IntegrationsCmd::Sync {
                        integration: p.integration,
                    },
                },
            ),
            write_route(
                "sync_calendar_account",
                "Refresh selected calendars for a single corporate Microsoft account.",
                |p: SyncAccountInput| Command::Integrations {
                    action: IntegrationsCmd::SyncAccount {
                        integration: IntegrationArg::MicrosoftGraph,
                        account: p.account,
                    },
                },
            ),
            write_route(
                "cancel_calendar_login",
                "Cancel a pending calendar sign-in attempt. A finished one keeps its result.",
                |p: LoginAttemptInput| Command::Integrations {
                    action: IntegrationsCmd::CancelLogin {
                        integration: p.integration,
                        attempt: p.attempt,
                    },
                },
            ),
            write_stdin_route(
                "apply_directory_email",
                "Add a directory e-mail only while the source account is at the reviewed generation.",
                |p: DirectoryEmailInput| {
                    (
                        Command::People {
                            action: Some(PeopleCmd::Edit(PeopleEditArgs {
                                person: p.person,
                                name: None,
                                aliases: vec![],
                                emails: vec![],
                                company: None,
                                role: None,
                                notes_file: None,
                                spec_stdin: true,
                                expect_generation: Some(p.account_generation),
                            })),
                        },
                        json!({ "add_emails": [p.email], "expected": p.expected }).to_string(),
                    )
                },
            ),
            write_route(
                "answer_agent_notice",
                "Act on an existing agent notice using one of its displayed actions.",
                |p: NoticeInput| Command::Daemon {
                    action: DaemonCmd::Notice {
                        id: p.notice_id,
                        action: p.action,
                    },
                },
            ),
            write_route(
                "export_meeting_file",
                "Export meeting sections to a new .md/.txt/.json/.srt file outside library/data dir.",
                |p: ExportFileInput| {
                    Command::Export(ExportArgs {
                        meeting: Some(p.meeting_id),
                        format: p.format,
                        include: p.include,
                        no_timestamps: p.no_timestamps,
                        translation: p.translation,
                        out: Some(p.out),
                        spec_stdin: false,
                        include_saved_notes: p.include_saved_notes.unwrap_or(false),
                        include_timed_notes: p.include_timed_notes,
                        saved_notes_revision: None,
                        ..ExportArgs::default()
                    })
                },
            ),
        ] {
            router.add_route(route);
        }
        router
    }
}

#[tool_router(router = validated_command_writes)]
impl Server {
    #[tool(description = "Toggle auto-stop for a recording or link it to a detected call.")]
    async fn set_recording_auto_stop(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<AutoStopRecordingInput>,
    ) -> CallToolResult {
        if !p.enabled && p.app.is_some() {
            return reply::<Value>(Err(Error::InvalidInput("app requires enabled".into())));
        }
        self.command_write(
            &ctx,
            Command::Record {
                action: RecordCmd::AutoStop {
                    session: Some(p.session_id),
                    on: p.enabled,
                    off: !p.enabled,
                    app: p.app,
                },
            },
        )
        .await
    }

    #[tool(
        description = "Correct or clear saved line attribution. Refuses stale segment fingerprints."
    )]
    async fn attribute_transcript_lines(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<TranscriptAttributeInput>,
    ) -> CallToolResult {
        if p.fingerprints.is_empty() {
            return reply::<Value>(Err(Error::InvalidInput(
                "supply at least one fingerprint".into(),
            )));
        }
        self.command_write_stdin(
            &ctx,
            Command::Transcript {
                action: Some(TranscriptCmd::Attribute {
                    meeting: p.meeting_id,
                    segments: vec![],
                    fingerprints_stdin: true,
                    person: None,
                    clear: p.clear,
                }),
                args: TranscriptArgs::default(),
            },
            json!({ "fingerprints": p.fingerprints, "person": p.person, "fence": p.fence })
                .to_string(),
        )
        .await
    }

    #[tool(description = "Edit or restore saved transcript text. Refuses stale fingerprints.")]
    async fn edit_transcript_text(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<EditTranscriptTextInput>,
    ) -> CallToolResult {
        let (edits, restore) = partition_text_edits(p.edits);
        if edits.is_empty() && restore.is_empty() {
            return reply::<Value>(Err(Error::InvalidInput(
                "supply at least one edit entry".into(),
            )));
        }
        self.command_write_stdin(
            &ctx,
            Command::Transcript {
                action: Some(TranscriptCmd::Edit {
                    meeting: p.meeting_id,
                    segment: None,
                    text_stdin: false,
                    restore: false,
                    spec_stdin: true,
                }),
                args: TranscriptArgs::default(),
            },
            json!({ "edits": edits, "restore": restore, "fence": p.fence }).to_string(),
        )
        .await
    }

    #[tool(description = "Split a merged speech turn into a new or existing speaker.")]
    async fn split_transcript_line(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<SplitTranscriptLineInput>,
    ) -> CallToolResult {
        let spec = json!({
            "fingerprints": p.fingerprints,
            "word_index": p.word_index,
            "split_at_s": p.split_at_s,
            "speaker_id": p.speaker_id,
            "fence": p.fence,
        });
        self.command_write_stdin(
            &ctx,
            Command::Transcript {
                action: Some(TranscriptCmd::Split {
                    meeting: p.meeting_id,
                    segment: None,
                    at_word: None,
                    at_seconds: None,
                    trailing: vec![],
                    speaker: None,
                    spec_stdin: true,
                }),
                args: TranscriptArgs::default(),
            },
            spec.to_string(),
        )
        .await
    }

    #[tool(
        description = "Move adjacent line `from` under line `into`'s speaker. `*_person`: its corrected person ID, if any."
    )]
    async fn merge_transcript_lines(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<MergeTranscriptLinesInput>,
    ) -> CallToolResult {
        let spec = json!({
            "into": p.into,
            "from": p.from,
            "into_person": p.into_person,
            "from_person": p.from_person,
            "speaker_revisions": p.speaker_revisions,
            "fence": p.fence,
        });
        self.command_write_stdin(
            &ctx,
            Command::Transcript {
                action: Some(TranscriptCmd::Merge {
                    meeting: p.meeting_id,
                    segment: None,
                    keep: KeepLine::First,
                    spec_stdin: true,
                }),
                args: TranscriptArgs::default(),
            },
            spec.to_string(),
        )
        .await
    }

    #[tool(description = "Import media from a path or inline manifest (Copy or Reference only).")]
    async fn import_recording(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<ImportInput>,
    ) -> CallToolResult {
        match p.into_args(false) {
            Ok(args) => self.command_write(&ctx, Command::Import(args)).await,
            Err(error) => reply::<Value>(Err(error)),
        }
    }

    #[tool(description = "Add inline recognition words, one entry per line.")]
    async fn add_words(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<WordsInput>,
    ) -> CallToolResult {
        if p.words.len() > 1000 || p.words.iter().any(|word| !inline_line(word)) {
            return reply::<Value>(Err(Error::InvalidInput(
                "supply up to 1,000 single-line words of at most 256 UTF-8 bytes each".into(),
            )));
        }
        self.command_write(
            &ctx,
            Command::Setup {
                action: None,
                args: SetupArgs {
                    words: Some(p.words),
                    non_interactive: true,
                    ..Default::default()
                },
            },
        )
        .await
    }

    #[tool(description = "Replace the saved word list if it still matches `baseline`.")]
    async fn replace_words(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<ReplaceWordsInput>,
    ) -> CallToolResult {
        if !p.confirm {
            return reply::<Value>(Err(Error::InvalidInput(
                "Set confirm to true to replace the saved word list.".into(),
            )));
        }
        if [&p.baseline, &p.words]
            .into_iter()
            .any(|words| words.len() > 1000 || words.iter().any(|word| word.len() > 256))
        {
            return reply::<Value>(Err(Error::InvalidInput(
                "Supply up to 1,000 terms of at most 256 UTF-8 bytes in each array.".into(),
            )));
        }
        self.command_write_stdin(
            &ctx,
            Command::Settings {
                action: SettingsCmd::ReplaceWords { spec_stdin: true },
            },
            json!({ "baseline": p.baseline, "words": p.words }).to_string(),
        )
        .await
    }

    #[tool(description = "Remove a saved recognition word.")]
    async fn remove_word(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<RemoveWordInput>,
    ) -> CallToolResult {
        if !p.confirm {
            return reply::<Value>(Err(Error::InvalidInput(
                "Set confirm to true to remove the saved term.".into(),
            )));
        }
        self.command_write(
            &ctx,
            Command::Settings {
                action: SettingsCmd::RemoveWord { word: p.word },
            },
        )
        .await
    }

    #[tool(
        description = "Automatic summaries: `enabled` for imports, `recorded: false` stops those of recorded meetings."
    )]
    async fn set_automatic_summaries(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<AutomaticSummariesInput>,
    ) -> CallToolResult {
        if p.enabled.is_none() && p.recorded.is_none() {
            return reply::<Value>(Err(Error::InvalidInput(
                "pass `enabled`, `recorded` or both".into(),
            )));
        }
        self.command_write(
            &ctx,
            Command::Settings {
                action: SettingsCmd::AutomaticSummaries {
                    value: p.enabled.map(on_off),
                    recorded: p.recorded.map(on_off),
                    expect_providers: None,
                },
            },
        )
        .await
    }

    #[tool(
        description = "Save a 1-based channel or average=true for a device ID from list_audio_devices. Does not pin."
    )]
    async fn set_microphone_channel(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<MicrophoneChannelInput>,
    ) -> CallToolResult {
        self.command_write(
            &ctx,
            Command::Audio {
                action: AudioCmd::Channel {
                    device: p.device,
                    channel: p.channel,
                    average: p.average,
                },
            },
        )
        .await
    }

    #[tool(description = "Pin a connected microphone, or restore the system default.")]
    async fn set_microphone_pin(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<PinInput>,
    ) -> CallToolResult {
        if p.device.is_some() == p.clear {
            return reply::<Value>(Err(Error::InvalidInput(
                "supply exactly one of device or clear".into(),
            )));
        }
        self.command_write(
            &ctx,
            Command::Audio {
                action: AudioCmd::Pin {
                    device: p.device,
                    clear: p.clear,
                },
            },
        )
        .await
    }

    #[tool(description = "Select a model profile, download its models, or do both.")]
    async fn configure_model_profile(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<ProfileInput>,
    ) -> CallToolResult {
        if !p.pull && p.profile.is_none() {
            return reply::<Value>(Err(Error::InvalidInput("supply profile or pull".into())));
        }
        self.command_write(
            &ctx,
            Command::Setup {
                action: None,
                args: SetupArgs {
                    profile: p.profile,
                    pull_models: p.pull,
                    allow_unverified_license: false,
                    non_interactive: true,
                    ..Default::default()
                },
            },
        )
        .await
    }

    #[tool(description = "Add or update people from inline contact names and e-mails.")]
    async fn import_contacts(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<ContactsInput>,
    ) -> CallToolResult {
        if p.contacts.len() > 1000
            || p.contacts.iter().any(|contact| {
                contact
                    .name
                    .as_deref()
                    .is_some_and(|name| !inline_line(name))
                    || contact.emails.len() > 16
                    || contact.emails.iter().any(|email| !inline_line(email))
            })
        {
            return reply::<Value>(Err(Error::InvalidInput(
                "supply up to 1,000 contacts with up to 16 e-mails each, in single lines of at most 256 UTF-8 bytes".into(),
            )));
        }
        self.command_write(
            &ctx,
            Command::Setup {
                action: None,
                args: SetupArgs {
                    contacts: Some(p.contacts),
                    non_interactive: true,
                    ..Default::default()
                },
            },
        )
        .await
    }

    #[tool(description = "Create or update the local Me profile.")]
    async fn set_self_person(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<SelfInput>,
    ) -> CallToolResult {
        if p.name.is_none() && p.emails.is_empty() {
            return reply::<Value>(Err(Error::InvalidInput(
                "give a name or e-mail address".into(),
            )));
        }
        self.command_write(
            &ctx,
            Command::Setup {
                action: None,
                args: SetupArgs {
                    name: p.name,
                    emails: p.emails,
                    non_interactive: true,
                    ..Default::default()
                },
            },
        )
        .await
    }

    #[tool(
        description = "Enroll your voice from mic or meeting (previews plan unless confirm: true)."
    )]
    async fn enroll_voice(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<EnrollVoiceInput>,
    ) -> CallToolResult {
        if let Err(error) = p.validate() {
            return reply_value(Err(error));
        }
        if !p.confirm {
            return reply_value(Ok(p.plan()));
        }
        self.command_write(
            &ctx,
            Command::Setup {
                action: Some(Box::new(SetupCmd::Voice(p.into_voice()))),
                args: SetupArgs::default(),
            },
        )
        .await
    }

    #[tool(description = "Run a short test transcription from mic or bundled example.")]
    async fn try_setup_transcription(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<TrySetupInput>,
    ) -> CallToolResult {
        if (p.asr_only && (!p.model_example || p.session_id.is_some()))
            || (p.model_example && (p.device.is_some() || p.save_as_meeting || p.seconds.is_some()))
            || p.seconds.is_some_and(|v| !(1.0..=25.0).contains(&v))
        {
            return reply::<Value>(Err(Error::InvalidInput(
                "choose model example or microphone with valid capture options".into(),
            )));
        }
        self.command_write(
            &ctx,
            Command::Setup {
                action: Some(Box::new(SetupCmd::Try(TryArgs {
                    seconds: p.seconds.unwrap_or(20.0),
                    from_file: None,
                    device: p.device,
                    lang: p.language,
                    save_as_meeting: p.save_as_meeting,
                    session: p.session_id,
                    model_example: p.model_example,
                    asr_only: p.asr_only,
                }))),
                args: SetupArgs::default(),
            },
        )
        .await
    }

    #[tool(description = "Run synthetic echo check; optionally save result and echo handling.")]
    async fn run_audio_check(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<AudioCheckInput>,
    ) -> CallToolResult {
        if p.echo_handling.is_some() && !p.save {
            return reply::<Value>(Err(Error::InvalidInput(
                "echo_handling requires save".into(),
            )));
        }
        self.command_write(
            &ctx,
            Command::AudioCheck {
                save: p.save,
                echo_handling: p.echo_handling,
            },
        )
        .await
    }

    #[tool(description = "Set a provider's model (null resets CLI providers to default).")]
    async fn set_provider_model(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<ProviderModelInput>,
    ) -> CallToolResult {
        let default = p.model.0.is_none();
        self.command_write(
            &ctx,
            Command::Providers {
                action: ProvidersCmd::SetModel {
                    id: p.id,
                    model: p.model.0,
                    default,
                },
            },
        )
        .await
    }

    #[tool(description = "Replace remote calendar selection fenced by catalog generations.")]
    async fn select_calendars(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<SelectCalendarsInput>,
    ) -> CallToolResult {
        let valid = match p.integration {
            IntegrationArg::Google => p.calendar_ids.is_some() && p.targets.is_none(),
            IntegrationArg::MicrosoftGraph => p.targets.is_some() && p.calendar_ids.is_none(),
            IntegrationArg::SystemCalendar => false,
        };
        if !valid {
            return reply::<Value>(Err(Error::InvalidInput(
                "supply calendar_ids for Google or targets for Microsoft; use an explicit empty array to clear a selection".into(),
            )));
        }
        self.command_write_stdin(&ctx, Command::Integrations { action: IntegrationsCmd::SelectCalendars{ integration: p.integration, account: p.account, generation: p.generation, selection_generation: p.selection_generation, spec_stdin: true } }, json!({ "targets": p.targets.unwrap_or_default(), "calendar_ids": p.calendar_ids.unwrap_or_default() }).to_string()).await
    }

    #[tool(description = "Dismiss a permanently failed job from Activity without deleting files.")]
    async fn dismiss_failed_job(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<DismissFailedJobInput>,
    ) -> CallToolResult {
        let job = match broscribe_core::queue::JobId::parse(&p.job_id) {
            Ok(id) => id,
            Err(error) => return reply::<Value>(Err(error)),
        };
        self.command_write(
            &ctx,
            Command::Queue {
                action: QueueCmd::Dismiss {
                    job,
                    attempt: p.attempt,
                },
            },
        )
        .await
    }
}

fn inline_line(value: &str) -> bool {
    value.len() <= 256
        && !value
            .chars()
            .any(|ch| ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}'))
}
