//! Recording, library, settings and integration commands that change state.

use super::input::*;
use super::*;

#[tool_router(router = command_writes, vis = "pub(in crate::mcp)")]
impl Server {
    #[tool(
        description = "Start a recording via the agent.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn start_recording(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<StartRecordingInput>,
    ) -> CallToolResult {
        self.command_write(
            &ctx,
            Command::Record {
                action: RecordCmd::Start {
                    app: p.app,
                    title: p.title,
                    setup: p.setup.map(Into::into),
                },
            },
            None,
        )
        .await
    }

    #[tool(
        description = "Pause an active recording session.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn pause_recording(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<SessionInput>,
    ) -> CallToolResult {
        self.command_write(
            &ctx,
            Command::Record {
                action: RecordCmd::Pause {
                    session: session(p.session_id),
                },
            },
            None,
        )
        .await
    }

    #[tool(
        description = "Resume a paused recording session.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn resume_recording(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<SessionInput>,
    ) -> CallToolResult {
        self.command_write(
            &ctx,
            Command::Record {
                action: RecordCmd::Resume {
                    session: session(p.session_id),
                },
            },
            None,
        )
        .await
    }

    #[tool(
        description = "Stop recording and queue final processing.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn stop_recording(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<SessionInput>,
    ) -> CallToolResult {
        self.command_write(
            &ctx,
            Command::Record {
                action: RecordCmd::Stop {
                    session: session(p.session_id),
                },
            },
            None,
        )
        .await
    }

    #[tool(
        description = "Transcribe the recording so far while capture continues.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn process_recording_now(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<SessionInput>,
    ) -> CallToolResult {
        self.command_write(
            &ctx,
            Command::Record {
                action: RecordCmd::ProcessNow {
                    session: session(p.session_id),
                },
            },
            None,
        )
        .await
    }

    #[tool(
        description = "Add a bookmark to a recording session.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn bookmark_recording(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<BookmarkRecordingInput>,
    ) -> CallToolResult {
        self.command_write(
            &ctx,
            Command::Record {
                action: RecordCmd::Bookmark {
                    session: session(p.session_id),
                    label: p.label,
                },
            },
            None,
        )
        .await
    }

    #[tool(
        description = "Save a timestamped note in a recording session.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn note_recording(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<NoteRecordingInput>,
    ) -> CallToolResult {
        self.command_write(
            &ctx,
            Command::Record {
                action: RecordCmd::Note {
                    session: session(p.session_id),
                    text: p.text,
                },
            },
            None,
        )
        .await
    }

    #[tool(
        description = "Set a recording session's language (BCP 47).",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn set_recording_language(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<LangRecordingInput>,
    ) -> CallToolResult {
        self.command_write(
            &ctx,
            Command::Record {
                action: RecordCmd::Lang {
                    session: session(p.session_id),
                    language: p.language,
                },
            },
            None,
        )
        .await
    }

    #[tool(
        description = "Add or remove tags on a recording session.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn tag_recording(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<TagRecordingInput>,
    ) -> CallToolResult {
        self.command_write(
            &ctx,
            Command::Record {
                action: RecordCmd::Tag {
                    session: session(p.session_id),
                    changes: p.changes,
                },
            },
            None,
        )
        .await
    }

    #[tool(
        description = "Confirm or remove a live participant without learning a voice.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn set_recording_participant(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<ParticipantRecordingInput>,
    ) -> CallToolResult {
        self.command_write(
            &ctx,
            Command::Record {
                action: RecordCmd::Participant {
                    action: p.action,
                    person: p.person,
                    session: Some(p.session_id),
                },
            },
            None,
        )
        .await
    }

    #[tool(
        description = "Rename an active or stopped recording before publish.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn set_recording_title(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<TitleRecordingInput>,
    ) -> CallToolResult {
        self.command_write(
            &ctx,
            Command::Record {
                action: RecordCmd::Title {
                    title: Some(p.title),
                    stdin: false,
                    session: Some(p.session_id),
                },
            },
            None,
        )
        .await
    }

    #[tool(
        description = "Toggle auto-stop for a recording or link it to a detected call.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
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
            None,
        )
        .await
    }

    #[tool(
        description = "Retry saving a stopped recording whose final job failed.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn retry_recording(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<SessionInput>,
    ) -> CallToolResult {
        self.command_write(
            &ctx,
            Command::Record {
                action: RecordCmd::Retry {
                    session: p.session_id,
                },
            },
            None,
        )
        .await
    }

    #[tool(
        description = "Record or ignore a prompt that is still pending.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn answer_recording_prompt(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<RecordingPromptInput>,
    ) -> CallToolResult {
        self.command_write(
            &ctx,
            Command::Record {
                action: RecordCmd::Answer {
                    id: p.prompt_id,
                    action: p.action,
                },
            },
            None,
        )
        .await
    }

    #[tool(
        description = "Name, confirm or clear a live turn using its preview evidence.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn attribute_live_turn(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<LiveAttributeInput>,
    ) -> CallToolResult {
        self.command_write(
            &ctx,
            Command::Record {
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
            None,
        )
        .await
    }

    #[tool(
        description = "Leave an exact live review decision as transcribed. Refuses a changed item.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn dismiss_live_speaker_review(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<LiveDismissInput>,
    ) -> CallToolResult {
        self.command_write(
            &ctx,
            Command::Speakers {
                action: SpeakersCmd::LiveDismiss {
                    meeting: p.meeting_id,
                    decision: p.decision,
                    review_key: p.review_key,
                },
            },
            None,
        )
        .await
    }

    #[tool(
        description = "Correct or clear saved line attribution. Refuses stale segment fingerprints.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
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
        self.command_write(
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
            Some(
                json!({ "fingerprints": p.fingerprints, "person": p.person, "fence": p.fence })
                    .to_string(),
            ),
        )
        .await
    }

    #[tool(
        description = "Edit or restore saved transcript text. Refuses stale fingerprints.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn edit_transcript_text(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<EditTranscriptTextInput>,
    ) -> CallToolResult {
        let mut edits = Vec::new();
        let mut restore = Vec::new();
        for entry in p.edits {
            match entry.text {
                Some(text) => edits.push(json!({ "fingerprint": entry.fingerprint, "text": text })),
                None => restore.push(entry.fingerprint),
            }
        }
        if edits.is_empty() && restore.is_empty() {
            return reply::<Value>(Err(Error::InvalidInput(
                "supply at least one edit entry".into(),
            )));
        }
        self.command_write(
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
            Some(json!({ "edits": edits, "restore": restore, "fence": p.fence }).to_string()),
        )
        .await
    }

    #[tool(
        description = "Split a merged speech turn into a new or existing speaker.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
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
        self.command_write(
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
            Some(spec.to_string()),
        )
        .await
    }

    #[tool(
        description = "Move adjacent line `from` under line `into`'s speaker. `*_person`: its corrected person ID, if any.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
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
        self.command_write(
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
            Some(spec.to_string()),
        )
        .await
    }

    #[tool(
        description = "Queue transcription or full reprocessing of an existing meeting.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn queue_reprocess_meeting(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<ReprocessInput>,
    ) -> CallToolResult {
        self.command_write(
            &ctx,
            Command::Reprocess(ReprocessArgs {
                meeting: p.meeting_id,
                profile: p.profile,
                asr_only: p.asr_only,
                queue: true,
                expect_speech_profile: None,
                expect_retention: None,
                expect_search: None,
            }),
            None,
        )
        .await
    }

    #[tool(
        description = "Import media from a path or inline manifest (Copy or Reference only).",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn import_recording(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<ImportInput>,
    ) -> CallToolResult {
        match p.into_args(false) {
            Ok(args) => self.command_write(&ctx, Command::Import(args), None).await,
            Err(error) => reply::<Value>(Err(error)),
        }
    }

    #[tool(
        description = "Reconcile or rebuild the derived search index from library files.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn repair_library_index(&self, ctx: RequestContext<RoleServer>) -> CallToolResult {
        self.command_write(
            &ctx,
            Command::Library {
                action: LibraryCmd::Repair {
                    only: vec![RepairScopeArg::Index],
                    dry_run: false,
                    yes: true,
                    expect_search: None,
                    expect_preview: None,
                },
            },
            None,
        )
        .await
    }

    #[tool(
        description = "Reconcile saved recording availability. A restored file must match its stored hash.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn check_recording_file(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<MeetingInput>,
    ) -> CallToolResult {
        self.command_write(
            &ctx,
            Command::Meeting {
                action: MeetingCmd::CheckRecording {
                    meeting: p.meeting_id,
                },
            },
            None,
        )
        .await
    }

    #[tool(
        description = "Prepare the playback cache of an available recording.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn prepare_meeting_audio(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<MeetingInput>,
    ) -> CallToolResult {
        self.command_write(
            &ctx,
            Command::Meeting {
                action: MeetingCmd::PrepareAudio {
                    meeting: p.meeting_id,
                },
            },
            None,
        )
        .await
    }

    #[tool(
        description = "Export a meeting audio range to a new .wav outside the library/data dir.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn export_meeting_clip(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<MeetingClipInput>,
    ) -> CallToolResult {
        self.command_write(
            &ctx,
            Command::Meeting {
                action: MeetingCmd::Clip {
                    meeting: p.meeting_id,
                    from: p.from,
                    to: p.to,
                    out: p.out,
                },
            },
            None,
        )
        .await
    }

    #[tool(
        description = "Export a voice sample to a new .wav outside the library/data dir.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn export_person_clip(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<PersonClipInput>,
    ) -> CallToolResult {
        self.command_write(
            &ctx,
            Command::People {
                action: Some(PeopleCmd::Clip {
                    person: p.person,
                    sample: p.sample_id,
                    out: p.out,
                }),
            },
            None,
        )
        .await
    }

    #[tool(
        description = "Restore one person edit using its undo receipt. Refuses if another edit superseded it.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn undo_person_edit(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<UndoPersonInput>,
    ) -> CallToolResult {
        self.command_write(
            &ctx,
            Command::People {
                action: Some(PeopleCmd::UndoEdit {
                    person: p.person,
                    undo_id: p.undo_id,
                }),
            },
            None,
        )
        .await
    }

    #[tool(
        description = "Start the background recording agent and report its status.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn start_daemon(&self, ctx: RequestContext<RoleServer>) -> CallToolResult {
        self.command_write(
            &ctx,
            Command::Daemon {
                action: DaemonCmd::Start,
            },
            None,
        )
        .await
    }

    #[tool(
        description = "Register the background agent to start at login.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn install_daemon(&self, ctx: RequestContext<RoleServer>) -> CallToolResult {
        self.command_write(
            &ctx,
            Command::Daemon {
                action: DaemonCmd::Install,
            },
            None,
        )
        .await
    }

    #[tool(
        description = "Ask the running desktop app to show its main window.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn show_app(&self, ctx: RequestContext<RoleServer>) -> CallToolResult {
        self.command_write(
            &ctx,
            Command::App {
                action: AppCmd::Show,
            },
            None,
        )
        .await
    }

    #[tool(
        description = "Request one OS permission through the running desktop app.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn request_app_permission(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<AppPermissionInput>,
    ) -> CallToolResult {
        self.command_write(
            &ctx,
            Command::App {
                action: AppCmd::Permissions {
                    request: Some(p.permission),
                },
            },
            None,
        )
        .await
    }

    #[tool(
        description = "Set one desktop or recording presentation setting.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn set_app_setting(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<SetAppSettingInput>,
    ) -> CallToolResult {
        self.command_write(&ctx, p.setting.command(switch(p.enabled)), None)
            .await
    }

    #[tool(
        description = "Change the text size used by BroScribe windows.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn set_text_size(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<TextSizeInput>,
    ) -> CallToolResult {
        self.command_write(
            &ctx,
            Command::Settings {
                action: SettingsCmd::TextSize {
                    value: Some(p.size),
                },
            },
            None,
        )
        .await
    }

    #[tool(
        description = "Set window theme (`system`, `light` or `dark`).",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn set_theme(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<ThemeInput>,
    ) -> CallToolResult {
        self.command_write(
            &ctx,
            Command::Settings {
                action: SettingsCmd::Theme {
                    value: Some(p.theme),
                },
            },
            None,
        )
        .await
    }

    #[tool(
        description = "Set app UI language (`system`, `en-US`, `pt-BR` or `fr-FR`).",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn set_app_language(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<AppLanguageInput>,
    ) -> CallToolResult {
        self.command_write(
            &ctx,
            Command::Settings {
                action: SettingsCmd::AppLanguage {
                    value: Some(p.language),
                },
            },
            None,
        )
        .await
    }

    #[tool(
        description = "Apply a grouping preset or custom percentages for the active embedding model.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn set_speaker_grouping(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<GroupingInput>,
    ) -> CallToolResult {
        self.command_write(
            &ctx,
            Command::Settings {
                action: SettingsCmd::SpeakerGrouping {
                    preset: Some(p.preset.into_cli()),
                },
            },
            None,
        )
        .await
    }

    #[tool(
        description = "Apply a naming preset or custom percentages for the active embedding model.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn set_speaker_naming(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<NamingInput>,
    ) -> CallToolResult {
        self.command_write(
            &ctx,
            Command::Settings {
                action: SettingsCmd::SpeakerNaming {
                    expected_model: None,
                    preset: Some(p.preset.into_cli()),
                },
            },
            None,
        )
        .await
    }

    #[tool(
        description = "Set the default meeting language or choose auto-detection.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn set_default_language(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<DefaultLanguageInput>,
    ) -> CallToolResult {
        self.command_write(
            &ctx,
            Command::Settings {
                action: SettingsCmd::DefaultLanguage {
                    value: Some(p.language),
                },
            },
            None,
        )
        .await
    }

    #[tool(
        description = "Set ordered preferred languages.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn set_preferred_languages(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<PreferredLanguagesInput>,
    ) -> CallToolResult {
        self.command_write(
            &ctx,
            Command::Settings {
                action: SettingsCmd::PreferredLanguages {
                    languages: Some(p.languages),
                },
            },
            None,
        )
        .await
    }

    #[tool(
        description = "Add inline recognition words, one entry per line.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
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
            None,
        )
        .await
    }

    #[tool(
        description = "Replace saved word list matching baseline (requires confirm: true).",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            open_world_hint = false
        )
    )]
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
        self.command_write(
            &ctx,
            Command::Settings {
                action: SettingsCmd::ReplaceWords { spec_stdin: true },
            },
            Some(json!({ "baseline": p.baseline, "words": p.words }).to_string()),
        )
        .await
    }

    #[tool(
        description = "Remove a saved recognition word (requires confirm: true).",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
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
            None,
        )
        .await
    }

    #[tool(
        description = "Set the default handling for imported recordings.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn set_import_handling(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<SetHandlingInput>,
    ) -> CallToolResult {
        self.command_write(
            &ctx,
            Command::Settings {
                action: SettingsCmd::ImportHandling {
                    value: Some(p.handling.into()),
                },
            },
            None,
        )
        .await
    }

    #[tool(
        description = "Turn on the recording consent reminder.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn enable_consent_reminder(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(_): Parameters<EnableConsentReminderInput>,
    ) -> CallToolResult {
        self.command_write(
            &ctx,
            Command::Settings {
                action: SettingsCmd::ConsentReminder {
                    value: Some(OnOff::On),
                },
            },
            None,
        )
        .await
    }

    #[tool(
        description = "Change notification settings; omitted ones are kept.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn set_notification_settings(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<NotificationsSetArgs>,
    ) -> CallToolResult {
        self.command_write(
            &ctx,
            Command::Settings {
                action: SettingsCmd::Notifications {
                    action: Some(NotificationsCmd::Set(p)),
                },
            },
            None,
        )
        .await
    }

    #[tool(
        description = "Set whether calendar invitees inform name suggestions.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn set_calendar_invitee_suggestions(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<ToggleInput>,
    ) -> CallToolResult {
        self.command_write(
            &ctx,
            Command::Settings {
                action: SettingsCmd::Calendar {
                    action: Some(CalendarSettingsCmd::Set {
                        use_invitees_for_suggestions: p.enabled,
                    }),
                },
            },
            None,
        )
        .await
    }

    #[tool(
        description = "Automatic summaries: `enabled` for imports, `recorded: false` stops those of recorded meetings.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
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
            None,
        )
        .await
    }

    #[tool(
        description = "Pin a connected microphone, or restore the system default.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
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
            None,
        )
        .await
    }

    #[tool(
        description = "Download a model and verify it before installation.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = true
        )
    )]
    async fn pull_model(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<PullModelInput>,
    ) -> CallToolResult {
        self.command_write(
            &ctx,
            Command::Models {
                action: ModelsCmd::Pull {
                    id: p.id,
                    allow_unverified_license: false,
                    force: p.force,
                    cancel_on_stdin_eof: false,
                },
            },
            None,
        )
        .await
    }

    #[tool(
        description = "Select a model for a role (pass `off` for `text_embedding` to turn off semantic search; changing `speaker_embedding` may re-embed).",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn use_model(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<UseModelInput>,
    ) -> CallToolResult {
        self.command_write(
            &ctx,
            Command::Models {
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
            None,
        )
        .await
    }

    #[tool(
        description = "Select a model profile, download its models, or do both.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = true
        )
    )]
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
            None,
        )
        .await
    }

    #[tool(
        description = "Add or update people from inline contact names and e-mails.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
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
            None,
        )
        .await
    }

    #[tool(
        description = "Create or update the local Me profile.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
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
            None,
        )
        .await
    }

    #[tool(
        description = "Enroll your voice from mic or meeting (previews plan unless confirm: true).",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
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
            None,
        )
        .await
    }

    #[tool(
        description = "Capture a two-second microphone sample and report its level.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn check_microphone(&self, ctx: RequestContext<RoleServer>) -> CallToolResult {
        self.command_write(
            &ctx,
            Command::Setup {
                action: Some(Box::new(SetupCmd::MicTest)),
                args: SetupArgs::default(),
            },
            None,
        )
        .await
    }

    #[tool(
        description = "Run a short test transcription from mic or bundled example.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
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
            None,
        )
        .await
    }

    #[tool(
        description = "Defer or resume the setup assistant without losing completed steps.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn set_setup_deferred(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<DeferInput>,
    ) -> CallToolResult {
        self.command_write(
            &ctx,
            Command::Setup {
                action: Some(Box::new(if p.enabled {
                    SetupCmd::Defer
                } else {
                    SetupCmd::Resume
                })),
                args: SetupArgs::default(),
            },
            None,
        )
        .await
    }

    #[tool(
        description = "Check/record setup audio permissions; optionally request one.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn setup_recording_access(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<RecordingPermissionInput>,
    ) -> CallToolResult {
        self.command_write(
            &ctx,
            Command::Setup {
                action: Some(Box::new(SetupCmd::RecordingAccess {
                    request: p.permission,
                })),
                args: SetupArgs::default(),
            },
            None,
        )
        .await
    }

    #[tool(
        description = "Run synthetic echo check; optionally save result and echo handling.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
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
            None,
        )
        .await
    }

    #[tool(
        description = "Mark the languages, meeting-app, summary or assistant step complete.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn complete_setup_step(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<SetupStepInput>,
    ) -> CallToolResult {
        self.command_write(
            &ctx,
            Command::Setup {
                action: Some(Box::new(p.step.into_cli())),
                args: SetupArgs::default(),
            },
            None,
        )
        .await
    }

    #[tool(
        description = "Create a reusable template under a new ID.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn create_template(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<NewTemplateInput>,
    ) -> CallToolResult {
        self.command_write(
            &ctx,
            Command::Templates {
                action: TemplatesCmd::New {
                    id: p.template_id,
                    stdin: true,
                },
            },
            Some(
                json!({ "name": p.name, "description": p.description, "body": p.body }).to_string(),
            ),
        )
        .await
    }

    #[tool(
        description = "Edit a template (optionally fenced by displayed baseline).",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn edit_template(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<EditTemplateInput>,
    ) -> CallToolResult {
        self.command_write(&ctx, Command::Templates { action: TemplatesCmd::Edit{ id: p.template_id, stdin: true } }, Some(json!({ "name": p.name, "description": p.description, "body": p.body, "baseline": p.baseline }).to_string())).await
    }

    #[tool(
        description = "Choose whether to run a template after automatic summaries.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn set_template_automatic(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<TemplateAutoInput>,
    ) -> CallToolResult {
        self.command_write(
            &ctx,
            Command::Templates {
                action: TemplatesCmd::Auto {
                    action: if p.enabled {
                        TemplatesAutoCmd::Add { id: p.template_id }
                    } else {
                        TemplatesAutoCmd::Remove { id: p.template_id }
                    },
                },
            },
            None,
        )
        .await
    }

    #[tool(
        description = "Save instructions for future summaries. Pass an empty string to clear them.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn set_summary_instructions(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<InstructionsInput>,
    ) -> CallToolResult {
        self.command_write(
            &ctx,
            Command::Enrich {
                action: Some(EnrichCmd::Instructions {
                    action: InstructionsCmd::Set { stdin: true },
                }),
                args: EnrichArgs::default(),
            },
            Some(p.instructions),
        )
        .await
    }

    #[tool(
        description = "Clear the default instructions used for future summaries.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn clear_summary_instructions(&self, ctx: RequestContext<RoleServer>) -> CallToolResult {
        self.command_write(
            &ctx,
            Command::Enrich {
                action: Some(EnrichCmd::Instructions {
                    action: InstructionsCmd::Clear,
                }),
                args: EnrichArgs::default(),
            },
            None,
        )
        .await
    }

    #[tool(
        description = "Choose the template future summaries follow; null restores the standard summary.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn set_default_summary_template(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<DefaultTemplateInput>,
    ) -> CallToolResult {
        self.command_write(
            &ctx,
            Command::Enrich {
                action: Some(EnrichCmd::Template {
                    action: match p.template.0 {
                        Some(id) => DefaultTemplateCmd::Set { id },
                        None => DefaultTemplateCmd::Clear { expect: None },
                    },
                }),
                args: EnrichArgs::default(),
            },
            None,
        )
        .await
    }

    #[tool(
        description = "Set an HTTP provider’s server URL and model. Credentials remain managed by the user.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn configure_provider(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<ProviderConfigurationInput>,
    ) -> CallToolResult {
        self.command_write(
            &ctx,
            Command::Providers {
                action: ProvidersCmd::Configure {
                    id: p.id,
                    base_url: p.base_url,
                    model: p.model,
                },
            },
            None,
        )
        .await
    }

    #[tool(
        description = "Set a provider's model (null resets CLI providers to default).",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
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
            None,
        )
        .await
    }

    #[tool(
        description = "Disable a provider and withdraw its existing consent.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn disable_provider(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<ProviderInput>,
    ) -> CallToolResult {
        self.command_write(
            &ctx,
            Command::Providers {
                action: ProvidersCmd::Disable { id: p.id },
            },
            None,
        )
        .await
    }

    #[tool(
        description = "Send a tiny invented prompt to test the configured provider.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = true
        )
    )]
    async fn test_provider(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<ProviderInput>,
    ) -> CallToolResult {
        self.command_write(
            &ctx,
            Command::Providers {
                action: ProvidersCmd::Test { id: p.id },
            },
            None,
        )
        .await
    }

    #[tool(
        description = "Prefer an already enabled provider for future summaries.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn prefer_provider(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<ProviderInput>,
    ) -> CallToolResult {
        self.command_write(
            &ctx,
            Command::Providers {
                action: ProvidersCmd::Prefer { id: p.id },
            },
            None,
        )
        .await
    }

    #[tool(
        description = "Cache a directory photo for an existing person using the selected account.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = true
        )
    )]
    async fn cache_person_photo(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<PersonPhotoInput>,
    ) -> CallToolResult {
        self.command_write(
            &ctx,
            Command::People {
                action: Some(PeopleCmd::Photo {
                    person: p.person,
                    account: p.account,
                }),
            },
            None,
        )
        .await
    }

    #[tool(
        description = "Set public Google OAuth client ID (secret stays in CLI/app).",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn configure_google_calendar(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<CalendarClientInput>,
    ) -> CallToolResult {
        self.command_write(
            &ctx,
            Command::Integrations {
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
            None,
        )
        .await
    }

    #[tool(
        description = "Replace the native calendar selection. An empty list clears the selection.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn select_system_calendars(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<SystemCalendarsInput>,
    ) -> CallToolResult {
        self.command_write(
            &ctx,
            Command::Integrations {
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
            None,
        )
        .await
    }

    #[tool(
        description = "Replace remote calendar selection fenced by catalog generations.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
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
        self.command_write(&ctx, Command::Integrations { action: IntegrationsCmd::SelectCalendars{ integration: p.integration, account: p.account, generation: p.generation, selection_generation: p.selection_generation, spec_stdin: true } }, Some(json!({ "targets": p.targets.unwrap_or_default(), "calendar_ids": p.calendar_ids.unwrap_or_default() }).to_string())).await
    }

    #[tool(
        description = "Stop syncing one selected Microsoft calendar while keeping other routes.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn remove_selected_calendar(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<RemoveCalendarInput>,
    ) -> CallToolResult {
        self.command_write(
            &ctx,
            Command::Integrations {
                action: IntegrationsCmd::RemoveCalendar {
                    integration: IntegrationArg::MicrosoftGraph,
                    account: p.account,
                    generation: p.generation,
                    selection_generation: p.selection_generation,
                    spec_stdin: true,
                },
            },
            Some(json!({ "target": p.target }).to_string()),
        )
        .await
    }

    #[tool(
        description = "Refresh selected calendars for one integration or all connected integrations.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = true
        )
    )]
    async fn sync_calendars(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<IntegrationFilter>,
    ) -> CallToolResult {
        self.command_write(
            &ctx,
            Command::Integrations {
                action: IntegrationsCmd::Sync {
                    integration: p.integration,
                },
            },
            None,
        )
        .await
    }

    #[tool(
        description = "Refresh selected calendars for a single corporate Microsoft account.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = true
        )
    )]
    async fn sync_calendar_account(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<SyncAccountInput>,
    ) -> CallToolResult {
        self.command_write(
            &ctx,
            Command::Integrations {
                action: IntegrationsCmd::SyncAccount {
                    integration: IntegrationArg::MicrosoftGraph,
                    account: p.account,
                },
            },
            None,
        )
        .await
    }

    #[tool(
        description = "Cancel an exact pending calendar sign-in attempt. A finished attempt keeps its result.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn cancel_calendar_login(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<LoginAttemptInput>,
    ) -> CallToolResult {
        self.command_write(
            &ctx,
            Command::Integrations {
                action: IntegrationsCmd::CancelLogin {
                    integration: p.integration,
                    attempt: p.attempt,
                },
            },
            None,
        )
        .await
    }

    #[tool(
        description = "Add a directory e-mail only while the source account is at the reviewed generation.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn apply_directory_email(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<DirectoryEmailInput>,
    ) -> CallToolResult {
        self.command_write(
            &ctx,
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
            Some(json!({ "add_emails": [p.email], "expected": p.expected }).to_string()),
        )
        .await
    }

    #[tool(
        description = "Request native calendar permission through the background agent.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn connect_system_calendar(&self, ctx: RequestContext<RoleServer>) -> CallToolResult {
        self.command_write(
            &ctx,
            Command::Integrations {
                action: IntegrationsCmd::Login {
                    integration: IntegrationArg::SystemCalendar,
                    attempt: AttemptArg::default(),
                },
            },
            None,
        )
        .await
    }

    #[tool(
        description = "Act on an existing agent notice using one of its displayed actions.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn answer_agent_notice(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<NoticeInput>,
    ) -> CallToolResult {
        self.command_write(
            &ctx,
            Command::Daemon {
                action: DaemonCmd::Notice {
                    id: p.notice_id,
                    action: p.action,
                },
            },
            None,
        )
        .await
    }

    #[tool(
        description = "Stop an idle background agent. Refuses when there is active work.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn stop_daemon(&self, ctx: RequestContext<RoleServer>) -> CallToolResult {
        self.command_write(
            &ctx,
            Command::Daemon {
                action: DaemonCmd::Stop,
            },
            None,
        )
        .await
    }

    #[tool(
        description = "Export meeting sections to a new .md/.txt/.json/.srt file outside library/data dir.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn export_meeting_file(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<ExportFileInput>,
    ) -> CallToolResult {
        self.command_write(
            &ctx,
            Command::Export(ExportArgs {
                meeting: p.meeting_id,
                format: p.format,
                include: p.include,
                no_timestamps: p.no_timestamps,
                out: Some(p.out),
                spec_stdin: false,
                include_saved_notes: p.include_saved_notes.unwrap_or(false),
                include_timed_notes: p.include_timed_notes,
                saved_notes_revision: None,
            }),
            None,
        )
        .await
    }

    #[tool(
        description = "Dismiss a permanently failed job from Activity without deleting files.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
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
            None,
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
