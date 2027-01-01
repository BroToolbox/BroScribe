use broscribe_core::config::{
    AutoEnrich, Config, SpeakerGrouping, SpeakerNaming, SpeakerNamingPreset,
};
use broscribe_core::dictation::{DictationStore, RetentionChange};
use broscribe_core::dictation_config::DictationConfig;
use broscribe_core::publication::PROVIDER_APPROVAL_CHANGED;
use broscribe_core::schema::{Handling, Source};
use broscribe_core::{Error, Result, learning};
use broscribe_models::llm::ProviderRegistry;
use broscribe_pipeline::enrich::{llm_confirmation, recorded_recipients};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::Ctx;
use crate::cli::{
    CalendarSettingsCmd, DictationRetentionCmd, HandlingArg, NotificationsCmd,
    NotificationsSetArgs, OnOff, SettingsCmd, SpeakerGroupingCmd, SpeakerNamingCmd,
};

pub(super) fn run(ctx: &mut Ctx<'_>, action: SettingsCmd) -> Result<()> {
    match action {
        SettingsCmd::ManualActionsOnDelete { value } => {
            use broscribe_core::config::MeetingDeleteActions;
            let (config, _) = super::update_config(
                ctx,
                value.map(|value| {
                    move |config: &mut Config| {
                        config.actions.on_meeting_delete = value;
                        Ok(())
                    }
                }),
            )?;
            let choice = config.actions.on_meeting_delete;
            let text = match choice {
                MeetingDeleteActions::Ask => {
                    "Ask what to do with linked manual actions when deleting a meeting."
                }
                MeetingDeleteActions::Keep => {
                    "Keep manual actions and unlink them from the deleted meeting."
                }
                MeetingDeleteActions::Delete => "Delete linked manual actions with the meeting.",
            };
            ctx.emit(json!({"on_meeting_delete": choice}), |out| {
                writeln!(out, "{text}")
            })
        }
        SettingsCmd::TextSize { value } => super::app::reading_size(ctx, value),
        SettingsCmd::Theme { value } => {
            let (config, _) = super::update_config(
                ctx,
                value.map(|value| {
                    move |config: &mut Config| {
                        config.appearance.theme = value.into();
                        Ok(())
                    }
                }),
            )?;
            let theme = config.appearance.theme.name();
            ctx.emit(json!({ "theme": theme }), |out| {
                writeln!(out, "Appearance: {theme}")
            })
        }
        SettingsCmd::AppLanguage { value } => {
            let (config, _) = super::update_config(
                ctx,
                value.map(|value| {
                    move |config: &mut Config| {
                        config.app.language = value.into();
                        Ok(())
                    }
                }),
            )?;
            let language = config.app.language.as_canonical_str();
            let stored = config.app.language.unknown_stored();
            let payload = match stored {
                Some(raw) => json!({ "language": language, "stored": raw }),
                None => json!({ "language": language }),
            };
            ctx.emit(payload, |out| match stored {
                Some(raw) => {
                    writeln!(
                        out,
                        "App language: {language} (unrecognized stored value: {})",
                        raw.escape_debug()
                    )
                }
                None => writeln!(out, "App language: {language}"),
            })
        }
        SettingsCmd::SpeakerGrouping { preset } => speaker_grouping(ctx, preset),
        SettingsCmd::SpeakerNaming {
            expected_model,
            preset,
        } => speaker_naming(ctx, expected_model.as_deref(), preset),
        SettingsCmd::ReviewMinSpeechS { value } => {
            let (config, _) = super::update_config(
                ctx,
                value.map(|seconds| {
                    move |config: &mut Config| config.set_review_min_speech_s(seconds)
                }),
            )?;
            let seconds = config.review_min_speech_s();
            ctx.emit(json!({"review_min_speech_s": seconds}), |out| {
                writeln!(out, "Review minimum talk time: {seconds} s")
            })
        }
        SettingsCmd::LibraryFolder { path } => {
            let path = if let Some(path) = path {
                if ctx.paths.library_from_env.is_some() {
                    return Err(broscribe_core::Error::InvalidInput(
                        "Remove BROSCRIBE_LIBRARY before choosing a different folder.".into(),
                    ));
                }
                let path = std::path::absolute(path)
                    .map_err(|e| broscribe_core::Error::io("resolving the library folder", e))?;
                let library = broscribe_core::Library::open(path)?;
                let path = library.root().to_owned();
                Config::update(ctx.data_dir(), |config| {
                    ctx.check_request_cancelled()?;
                    config.library = Some(path.clone());
                    Ok(())
                })?;
                path
            } else {
                ctx.library_path(&ctx.config()?).0
            };
            ctx.emit(json!({"library_folder": path}), |out| {
                writeln!(out, "Library folder: {}", path.display())
            })
        }
        SettingsCmd::DefaultLanguage { value } => {
            let language = value
                .map(|value| {
                    let value = value.trim();
                    if value.eq_ignore_ascii_case("auto") {
                        Ok(None)
                    } else if broscribe_core::config::valid_recording_language_tag(value) {
                        Ok(Some(value.to_owned()))
                    } else {
                        Err(broscribe_core::Error::InvalidInput(
                            "Use a language such as en or pt-BR, or auto.".into(),
                        ))
                    }
                })
                .transpose()?;
            let (config, _) = super::update_config(
                ctx,
                language.map(|language| {
                    move |config: &mut Config| {
                        config.default_language = language;
                        Ok(())
                    }
                }),
            )?;
            ctx.emit(
                json!({"default_language": config.default_language}),
                |out| {
                    writeln!(
                        out,
                        "Default language: {}",
                        config.default_language.as_deref().unwrap_or("Automatic")
                    )
                },
            )
        }
        SettingsCmd::PreferredLanguages { languages } => {
            let (config, _) = super::update_config(
                ctx,
                languages.map(|languages| {
                    move |config: &mut Config| config.set_preferred_languages(languages)
                }),
            )?;
            let preferred = config.effective_preferred_languages();
            let configured = !config.preferred_languages().is_empty();
            ctx.emit(
                json!({
                    "preferred_languages": preferred,
                    "configured": configured,
                }),
                |out| {
                    let suffix = if configured { "" } else { " (default)" };
                    writeln!(out, "Preferred languages: {}{suffix}", preferred.join(", "))
                },
            )
        }
        SettingsCmd::WordList => {
            let config = ctx.config()?;
            ctx.emit(json!({"words": config.hotwords}), |out| {
                for word in &config.hotwords {
                    writeln!(out, "{word}")?;
                }
                Ok(())
            })
        }
        SettingsCmd::WordUsage { dictation } => word_usage(ctx, dictation),
        SettingsCmd::ReplaceWords { .. } => replace_words(ctx),
        SettingsCmd::RemoveWord { word } => {
            let (_, removed) = Config::update(ctx.data_dir(), |config| {
                ctx.check_request_cancelled()?;
                Ok(config.remove_hotword(&word))
            })?;
            let message = if removed {
                "Word removed from the list."
            } else {
                "That word is already absent from the list."
            };
            ctx.emit(json!({"removed": removed}), |out| {
                writeln!(out, "{message}")
            })
        }
        SettingsCmd::Window => {
            let state: Value = std::fs::read(ctx.data_dir().join("ui-state.json"))
                .ok()
                .and_then(|bytes| serde_json::from_slice(&bytes).ok())
                .unwrap_or_default();
            let pane = state["settings_page"].as_str().unwrap_or("general");
            let position = &state["settings_window"];
            let mut output = json!({"pane": pane, "window": position});
            if state["main_window"].is_object() {
                output["main_window"] = state["main_window"].clone();
            }
            ctx.emit(output, |out| writeln!(out, "Last Settings pane: {pane}"))
        }
        SettingsCmd::ImportHandling { value } => {
            let (config, _) = super::update_config(
                ctx,
                value.map(|value| {
                    move |config: &mut Config| {
                        config.import_handling = match value {
                            HandlingArg::Copy => Handling::Copy,
                            HandlingArg::Reference => Handling::Reference,
                            HandlingArg::Move => Handling::Move,
                        };
                        Ok(())
                    }
                }),
            )?;
            let text = match config.import_handling {
                Handling::Copy => "Imported recordings are copied into the library.",
                Handling::Reference => "Imported recordings stay in place.",
                Handling::Move => "Imported recordings move into the library.",
            };
            ctx.emit(json!({"import_handling": config.import_handling}), |out| {
                writeln!(out, "{text}")
            })
        }
        SettingsCmd::AutomaticSummaries {
            value,
            recorded,
            expect_providers,
        } => {
            // Fails when nobody can say who receives them; the inner result
            // is an error when that is nobody.
            let resolve = |config: &Config| {
                let registry = ProviderRegistry::load_with_config(ctx.data_dir(), config)?;
                Ok::<_, Error>(llm_confirmation(config, &registry, None).and_then(
                    |(names, token)| Ok((names, token, recorded_recipients(config, &registry)?)),
                ))
            };
            let mut approved = None;
            let (config, _) = super::update_config(
                ctx,
                (value.is_some() || recorded.is_some()).then_some(|config: &mut Config| {
                    if let Some(value) = value {
                        config.auto_enrich = match value {
                            OnOff::On => AutoEnrich::New,
                            OnOff::Off => AutoEnrich::Off,
                        };
                    }
                    match recorded {
                        // Saved only when it is known who receives them, for
                        // exactly those, and for the ones the user was shown.
                        Some(OnOff::On) => {
                            let found = resolve(config)??;
                            if expect_providers.is_some_and(|shown| shown != found.1) {
                                return Err(Error::ConsentRequired(
                                    PROVIDER_APPROVAL_CHANGED.into(),
                                ));
                            }
                            config.approve_recorded(Some(&found.2));
                            approved = Some(found);
                        }
                        Some(OnOff::Off) => config.approve_recorded(None),
                        None => {}
                    }
                    Ok(())
                }),
            )?;
            let imports = config.auto_enriches(Source::Import);
            let found = approved.map_or_else(|| resolve(&config), |found| Ok(Ok(found)));
            let unread = found.as_ref().err().map(Error::code);
            let found = found.map(Result::ok);
            // An approval for other providers is none; unread, it may be one.
            let recorded = config.recorded_approval().is_some_and(|(_, to)| {
                (found.as_ref()).map_or(true, |now| now.as_ref().is_some_and(|now| now.2 == to))
            });
            // Empty while no provider can receive anything.
            let (providers, confirmation, recipients) = (found.ok().flatten())
                .map(|(names, token, to)| (names, Some(token), Some(to)))
                .unwrap_or_default();
            ctx.emit(
                json!({
                    "automatic_summaries": imports,
                    "recorded_meetings": recorded,
                    "providers": providers,
                    "provider_confirmation": confirmation,
                    "recorded_recipients": recipients,
                    "providers_error": unread,
                }),
                |out| {
                    let state = |on| if on { "on" } else { "off" };
                    writeln!(
                        out,
                        "Automatic summaries of single imports are {}.",
                        state(imports)
                    )?;
                    writeln!(
                        out,
                        "Automatic summaries of meetings you record are {}.",
                        state(recorded)
                    )?;
                    let each = match (imports, recorded) {
                        (false, false) => return Ok(()),
                        (true, false) => "each single import",
                        (false, true) => "each recorded meeting",
                        (true, true) => "each single import and recorded meeting",
                    };
                    if unread.is_some() {
                        return writeln!(
                            out,
                            "Couldn't check which AI provider would receive them."
                        );
                    }
                    if providers.is_empty() {
                        return writeln!(out, "No AI provider is ready to receive them.");
                    }
                    writeln!(
                        out,
                        "The date, transcript, timestamped notes and bookmarks of {each} go to {} \
                         with your word list, without asking again.",
                        providers.join(", ")
                    )
                },
            )
        }
        SettingsCmd::ConsentReminder { value } => {
            let (config, _) = super::update_config(
                ctx,
                value.map(|value| {
                    move |config: &mut Config| {
                        config.consent_reminder = matches!(value, OnOff::On);
                        Ok(())
                    }
                }),
            )?;
            let state = if config.consent_reminder { "on" } else { "off" };
            ctx.emit(
                json!({"consent_reminder": config.consent_reminder}),
                |out| writeln!(out, "The consent reminder is {state}."),
            )
        }
        SettingsCmd::SpeakerActivity { value } => {
            let (config, _) = super::update_config(
                ctx,
                value.map(|value| {
                    let mode: broscribe_core::config::UiSpeakerNaming = value.into();
                    move |config: &mut Config| {
                        config.readers.speaker_activity = Some(mode);
                        Ok(())
                    }
                }),
            )?;
            let mode = config.readers.speaker_activity_mode();
            ctx.emit(json!({"speaker_activity": mode}), |out| {
                writeln!(
                    out,
                    "Meeting-app speaker activity naming: {}",
                    mode.as_str()
                )
            })
        }
        SettingsCmd::VisualFallback { value } => {
            let (config, _) = super::update_config(
                ctx,
                value.map(|value| {
                    let on = matches!(value, OnOff::On);
                    move |config: &mut Config| {
                        config.readers.visual_fallback = Some(on);
                        Ok(())
                    }
                }),
            )?;
            let on = config.readers.visual_fallback_enabled();
            let state = if on { "on" } else { "off" };
            ctx.emit(json!({"visual_fallback": on}), |out| {
                writeln!(out, "Meeting-app visual/OCR fallback is {state}.")
            })
        }
        SettingsCmd::VisualContext {
            dictation,
            meetings,
        } => {
            let (config, _) = super::update_config(
                ctx,
                (dictation.is_some() || meetings.is_some()).then_some(
                    move |config: &mut Config| {
                        let requests = &mut config.visual_context;
                        if let Some(value) = dictation {
                            requests.dictation = matches!(value, OnOff::On);
                        }
                        if let Some(value) = meetings {
                            requests.meetings = matches!(value, OnOff::On);
                        }
                        Ok(())
                    },
                ),
            )?;
            let requests = config.visual_context;
            // This status also goes to MCP. Keep application identifiers local.
            ctx.emit(json!({"visual_context": {
                "dictation": requests.dictation, "meetings": requests.meetings
            }, "reader_available": false}), |out| {
                let state = |on| if on { "ask" } else { "off" };
                writeln!(out, "Dictation requests: {}", state(requests.dictation))?;
                writeln!(out, "Meeting requests: {}", state(requests.meetings))?;
                writeln!(out, "Document reading is unavailable in this version. These preferences do not grant screen access.")
            })
        }
        SettingsCmd::VisualExclusions {
            list_apps,
            spec_stdin,
        } => {
            use broscribe_core::config::VisualAppId;
            #[derive(Deserialize)]
            #[serde(rename_all = "snake_case")]
            enum Edit {
                Exclude(VisualAppId),
                Remove(VisualAppId),
            }
            let (key, apps) = if list_apps {
                let inspector = broscribe_platform_native::NativePlatform::window_inspector();
                (
                    "open_apps",
                    broscribe_platform::visual_context::open_app_ids(inspector.as_ref())?,
                )
            } else {
                let edit = spec_stdin
                    .then(|| ctx.input_json::<Edit>("visual-exclusions"))
                    .transpose()?;
                let (config, _) = super::update_config(
                    ctx,
                    edit.map(|edit| {
                        move |config: &mut Config| {
                            let apps = &mut config.visual_context.excluded_apps;
                            match edit {
                                Edit::Exclude(app) => apps.insert(app),
                                Edit::Remove(app) => apps.remove(&app),
                            };
                            Ok(())
                        }
                    }),
                )?;
                ("excluded_apps", config.visual_context.excluded_apps)
            };
            ctx.emit(json!({(key): apps}), |out| {
                for app in apps {
                    writeln!(out, "{}", app.as_str())?;
                }
                Ok(())
            })
        }
        SettingsCmd::BrowserCalls { value } => {
            let (config, _) = super::update_config(
                ctx,
                value.map(|value| {
                    move |config: &mut Config| {
                        config.detect.browser_calls = Some(matches!(value, OnOff::On));
                        Ok(())
                    }
                }),
            )?;
            let on = config.detect.browser_calls_enabled();
            let state = if on { "on" } else { "off" };
            ctx.emit(json!({"browser_calls": on}), |out| {
                writeln!(out, "The notice about calls in a browser is {state}.")
            })
        }
        SettingsCmd::Notifications { action } => notifications(ctx, action),
        SettingsCmd::Calendar { action } => calendar(ctx, action),
        SettingsCmd::DictationLiteral { hold, toggle } => {
            let edit = (hold.is_some() || toggle.is_some()).then_some(move |c: &mut Config| {
                if let Some(value) = hold {
                    c.dictation.hold_literal = matches!(value, OnOff::On);
                }
                if let Some(value) = toggle {
                    c.dictation.toggle_literal = matches!(value, OnOff::On);
                }
                Ok(())
            });
            let (config, _) = super::update_config(ctx, edit)?;
            let hold = config.dictation.hold_literal;
            let toggle = config.dictation.toggle_literal;
            ctx.emit(
                json!({"hold_literal": hold, "toggle_literal": toggle}),
                |out| {
                    let state = |on| if on { "on" } else { "off" };
                    writeln!(
                        out,
                        "Literal dictation for hold is {} and for toggle is {}.",
                        state(hold),
                        state(toggle)
                    )
                },
            )
        }
        SettingsCmd::DictationRetention { action } => dictation_retention(ctx, action),
    }
}

/// The desktop's two Recent settings, applied at once as the app does.
fn dictation_retention(ctx: &mut Ctx<'_>, action: Option<DictationRetentionCmd>) -> Result<()> {
    let report = |config: &DictationConfig| {
        let (max, audio) = (config.history_max, config.keep_audio);
        json!({"history_max": max, "keep_audio": audio})
    };
    let Some(DictationRetentionCmd::Set {
        history_max,
        keep_audio,
        yes,
    }) = action
    else {
        let value = report(&ctx.config()?.dictation);
        return ctx.emit(value.clone(), |out| super::write_value(out, &value, 0));
    };
    let now = ctx.deps.clock.now().fixed_offset();
    let change = DictationStore::new(ctx.data_dir()).set_retention(now, yes, |config| {
        ctx.check_request_cancelled()?;
        config.history_max = history_max.unwrap_or(config.history_max);
        config.keep_audio = keep_audio.unwrap_or(config.keep_audio);
        Ok(())
    })?;
    match change {
        RetentionChange::Unconfirmed(saved, removes) => {
            let mut value = report(&saved);
            value["changed"] = false.into();
            value["confirmation_required"] = true.into();
            value["removes"] = removes
                .map(|(dictations, audio)| json!({"dictations": dictations, "audio": audio}))
                .into();
            ctx.emit(value, |out| {
                match removes {
                    Some((dictations, audio)) => writeln!(
                        out,
                        "This permanently removes saved dictations: {dictations}, audio recordings: {audio}."
                    )?,
                    None => writeln!(
                        out,
                        "The dictation history can't be checked, so what this removes is unknown."
                    )?,
                }
                writeln!(out, "Nothing changed. Use --yes to save this setting.")
            })
        }
        RetentionChange::Saved(config, changed, cleanup) => {
            let failure = cleanup.err().map(|error| error.code());
            if let Some(code) = failure {
                ctx.note(format!(
                    "Setting saved, but older dictations or audio may still be on this computer ({code})."
                ));
                ctx.exit_code = Some(1);
            }
            let text = report(&config);
            let mut value = text.clone();
            value["changed"] = changed.into();
            value["confirmation_required"] = false.into();
            value["cleanup_error"] = failure.into();
            ctx.emit(value, |out| super::write_value(out, &text, 0))
        }
    }
}

fn notifications(ctx: &mut Ctx<'_>, action: Option<NotificationsCmd>) -> Result<()> {
    let apply = match action {
        None | Some(NotificationsCmd::Show) => None,
        Some(NotificationsCmd::Set(args)) => {
            let NotificationsSetArgs {
                meeting_started_ask,
                calendar_lead_minutes,
                long_recording_reminder,
                transcript_ready,
                summary_ready,
                voices_waiting,
                actions_due_today,
                sound,
                show_meeting_title,
            } = args;
            let switches = [
                meeting_started_ask,
                long_recording_reminder,
                transcript_ready,
                summary_ready,
                voices_waiting,
                actions_due_today,
                sound,
                show_meeting_title,
            ];
            if calendar_lead_minutes.is_none() && switches.iter().all(Option::is_none) {
                return Err(Error::InvalidInput(
                    "Choose at least one notification setting to change.".into(),
                ));
            }
            Some(move |config: &mut Config| {
                let n = &mut config.notifications;
                if let Some(lead) = calendar_lead_minutes {
                    n.set_calendar_lead_minutes(lead.minutes())?;
                }
                for (value, slot) in [
                    (meeting_started_ask, &mut n.meeting_started_ask),
                    (long_recording_reminder, &mut n.long_recording_reminder),
                    (transcript_ready, &mut n.transcript_ready),
                    (summary_ready, &mut n.summary_ready),
                    (voices_waiting, &mut n.voices_waiting),
                    (actions_due_today, &mut n.actions_due_today),
                    (sound, &mut n.sound),
                    (show_meeting_title, &mut n.show_meeting_title),
                ] {
                    if let Some(value) = value {
                        *slot = value;
                    }
                }
                Ok(())
            })
        }
    };
    let (config, _) = super::update_config(ctx, apply)?;
    let n = &config.notifications;
    let mut payload = serde_json::to_value(n)
        .map_err(|e| Error::Internal(format!("encoding notification settings: {e}")))?;
    // Not a setting: the warning has no switch.
    payload["low_disk_while_recording"] = json!(true);
    ctx.emit(payload, |out| {
        let on = |value: bool| if value { "on" } else { "off" };
        let lead = n
            .calendar_lead_minutes
            .map_or_else(|| "off".to_owned(), |m| format!("{m} min before"));
        writeln!(out, "Meeting about to start: {lead}")?;
        writeln!(
            out,
            "Meeting app started a call: {}",
            on(n.meeting_started_ask)
        )?;
        writeln!(out, "Transcript ready: {}", on(n.transcript_ready))?;
        writeln!(out, "Summary ready: {}", on(n.summary_ready))?;
        writeln!(out, "Voices waiting: {}", on(n.voices_waiting))?;
        writeln!(
            out,
            "My actions due or overdue: {}",
            on(n.actions_due_today)
        )?;
        writeln!(
            out,
            "Recording longer than 2 h: {}",
            on(n.long_recording_reminder)
        )?;
        writeln!(out, "Low disk while recording: always on")?;
        writeln!(out, "Sound: {}", on(n.sound))?;
        writeln!(out, "Show the meeting title: {}", on(n.show_meeting_title))
    })
}

fn calendar(ctx: &mut Ctx<'_>, action: Option<CalendarSettingsCmd>) -> Result<()> {
    let apply = match action {
        None | Some(CalendarSettingsCmd::Show) => None,
        Some(CalendarSettingsCmd::Set {
            use_invitees_for_suggestions,
        }) => Some(move |config: &mut Config| {
            config.calendar.use_invitees_for_suggestions = Some(use_invitees_for_suggestions);
            Ok(())
        }),
    };
    let (config, _) = super::update_config(ctx, apply)?;
    let on = config.calendar.invitees_for_suggestions();
    ctx.emit(json!({"use_invitees_for_suggestions": on}), |out| {
        writeln!(
            out,
            "Calendar invitees for name suggestions: {}",
            if on { "on" } else { "off" }
        )
    })
}

fn word_usage(ctx: &mut Ctx<'_>, dictation: bool) -> Result<()> {
    use broscribe_core::config::{TermUsage, WordHint, WordUsage};
    use broscribe_models::{Registry, Role, outbound};

    let config = ctx.config()?;
    let model = if dictation {
        config
            .dictation
            .asr_model
            .as_ref()
            .unwrap_or(&config.profile.asr)
    } else {
        &config.profile.asr
    };
    let mut hints = vec![WordHint::Unavailable; config.hotwords.len()];
    if !hints.is_empty()
        && let Ok(entry) = Registry::load(ctx.data_dir())?.require_as(model, Role::Asr)
        && super::models::supports_this_platform(entry)
    {
        // Avoid loading a large recognizer that cannot take hints. Custom
        // Whisper entries may omit the registry flag, but use the same adapter.
        if !entry.accepts_hotwords && entry.runtime != broscribe_models::whisper::RUNTIME {
            hints.fill(WordHint::Unsupported);
        } else if super::daemon::optional_call(ctx.data_dir(), broscribe_ipc::Call::RecordStatus)?
            .is_none_or(|s| s["recording"].is_null())
            && let Ok(mut asr) = ctx.deps.models.load_asr(model)
        {
            if !asr.accepts_hotwords() {
                hints.fill(WordHint::Unsupported);
            } else if asr.set_hotwords(&config.hotwords).is_ok()
                && let Some(indices) = asr.hotword_indices()
            {
                hints.fill(WordHint::Skipped);
                for &index in indices {
                    hints[index] = WordHint::Prepared;
                }
            }
        }
    }

    let providers = ProviderRegistry::load_with_config(ctx.data_dir(), &config)?;
    let summary_providers = outbound::word_list_providers(&config, &providers);
    let spellings = DictationStore::new(ctx.data_dir()).spellings()?;
    let mut terms: Vec<_> = config
        .hotwords
        .iter()
        .zip(hints)
        .map(|(word, recognition)| TermUsage {
            word: word.clone(),
            recognition,
            summary_word: None,
            local_spelling: spellings.iter().any(|pair| &pair.written == word),
        })
        .collect();
    if !summary_providers.is_empty() && !terms.is_empty() {
        outbound::visit_word_list(&ctx.library_existing(&config)?, &config, |i, line| {
            terms[i].summary_word = Some(line.to_owned());
        })?;
    }
    let report = WordUsage {
        revision: config.revision(),
        model: model.clone(),
        summary_providers,
        terms,
    };
    ctx.emit(json!(report), |out| {
        writeln!(out, "Local preview for {}. Nothing was sent.", report.model)?;
        if report.summary_providers.is_empty() {
            writeln!(out, "No default summary provider has word list consent.")?;
        } else {
            writeln!(
                out,
                "Eligible summary providers: {}",
                report.summary_providers.join(", ")
            )?;
        }
        for term in &report.terms {
            let hint = match term.recognition {
                WordHint::Prepared => "fits the speech prompt",
                WordHint::Skipped => "skipped (limit or duplicate)",
                WordHint::Unsupported => "speech hints unsupported",
                WordHint::Unavailable => "speech hints not checked",
            };
            let summary = term.summary_word.as_deref().unwrap_or("excluded");
            let spelling = if term.local_spelling {
                " · approved local spelling"
            } else {
                ""
            };
            writeln!(out, "{} · {hint} · summary: {summary}{spelling}", term.word)?;
        }
        Ok(())
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WordListEdit {
    baseline: Vec<String>,
    words: Vec<String>,
}

fn replace_words(ctx: &mut Ctx<'_>) -> Result<()> {
    let WordListEdit { baseline, words } =
        ctx.input_json("settings replace-words")
            .map_err(|error| match error {
                Error::InvalidInput(_) => Error::InvalidInput(
                    "Supply JSON with baseline and words arrays of strings.".into(),
                ),
                other => other,
            })?;
    let replacement = Config::normalize_hotwords(&words)?;
    let (saved, changed) = Config::update(ctx.data_dir(), |config| {
        ctx.check_request_cancelled()?;
        if config.hotwords != baseline {
            return Err(Error::Service {
                code: "word_list_changed",
                message: "The saved word list changed. Read it again before saving your edits."
                    .into(),
            });
        }
        let changed = config.hotwords != replacement;
        config.hotwords = replacement;
        Ok(changed)
    })?;
    ctx.emit(
        json!({ "words": saved.hotwords, "changed": changed }),
        |out| writeln!(out, "{} words saved.", saved.hotwords.len()),
    )
}

fn speaker_naming(
    ctx: &mut Ctx<'_>,
    expected_model: Option<&str>,
    preset: Option<SpeakerNamingCmd>,
) -> Result<()> {
    let mut recheck = None;
    let mut agent_notified = false;
    let data_dir = ctx.data_dir().to_path_buf();
    let config = if let Some(preset) = preset {
        let (config, ()) = Config::update(&data_dir, |config| {
            ctx.check_request_cancelled()?;
            let model = config.effective_profile(&data_dir).speaker_embedding;
            if expected_model.is_some_and(|expected| expected != model) {
                return Err(Error::InvalidInput(
                    "The speaker model changed. Choose naming thresholds for the current model."
                        .into(),
                ));
            }
            let naming = match preset {
                SpeakerNamingCmd::Standard | SpeakerNamingCmd::Conservative => {
                    let preset = match preset {
                        SpeakerNamingCmd::Standard => SpeakerNamingPreset::Standard,
                        _ => SpeakerNamingPreset::Conservative,
                    };
                    SpeakerNaming::named(&model, preset).ok_or_else(|| Error::InvalidInput(
                        format!("The {model} speaker model has no named speaker naming presets. Choose Custom."),
                    ))?
                }
                SpeakerNamingCmd::Custom {
                    name_at,
                    suggest_at,
                    minimum_lead,
                } => SpeakerNaming::custom(name_at, suggest_at, minimum_lead)?,
            };
            config.set_speaker_naming(&model, naming)
        })?;
        let config = config.into_effective(&data_dir);
        let queued = match ctx.library_existing(&config) {
            Ok(lib) => lib
                .write(|tx| learning::request(tx, &config.profile.speaker_embedding, None))
                .map(Some),
            Err(Error::NotFound(_)) => Ok(None),
            Err(error) => Err(error),
        };
        recheck = queued.map_err(|error| Error::Service {
            code: error.code(),
            message: format!("Speaker naming was saved, but the recheck could not be queued ({error}). Save the preset again to retry."),
        })?;
        if recheck.is_some() {
            agent_notified = super::kick_recheck(ctx);
        }
        config
    } else {
        ctx.config()?
    };
    let model = &config.profile.speaker_embedding;
    let naming = config.speaker_naming(model);
    let percentage = |score: Option<f32>| {
        score.map(|score| (f64::from(score) * 10_000_000.0).round() / 100_000.0)
    };
    let name_at = percentage(naming.auto_name);
    let suggest_at = percentage(naming.suggest);
    let minimum_lead = percentage(naming.margin);
    let display =
        |value: Option<f64>| value.map_or_else(|| "unset".to_owned(), |v| format!("{v}%"));
    ctx.emit(
        json!({
            "model": model, "preset": naming.preset, "name_at": name_at,
            "suggest_at": suggest_at, "minimum_lead": minimum_lead, "recheck": recheck, "agent_notified": agent_notified,
        }),
        |out| {
            writeln!(out, "Speaker naming ({model}): {:?}", naming.preset)?;
            writeln!(out, "Name automatically at: {}", display(name_at))?;
            writeln!(out, "Suggest at: {}", display(suggest_at))?;
            writeln!(out, "Minimum lead: {}", display(minimum_lead))?;
            if recheck.is_some() {
                writeln!(out, "Saved meetings will be rechecked.")?;
            }
            Ok(())
        },
    )
}

fn speaker_grouping(ctx: &mut Ctx<'_>, preset: Option<SpeakerGroupingCmd>) -> Result<()> {
    let data_dir = ctx.data_dir().to_path_buf();
    let config = if let Some(preset) = preset {
        let grouping = match preset {
            SpeakerGroupingCmd::Standard => SpeakerGrouping::STANDARD,
            SpeakerGroupingCmd::Conservative => SpeakerGrouping::CONSERVATIVE,
            SpeakerGroupingCmd::Custom {
                suggest_at,
                auto_merge_at,
            } => SpeakerGrouping::custom(suggest_at, auto_merge_at)?,
        };
        Config::update(&data_dir, |config| {
            ctx.check_request_cancelled()?;
            let model = config.effective_profile(&data_dir).speaker_embedding;
            config.set_speaker_grouping(&model, grouping);
            Ok(())
        })?
        .0
        .into_effective(&data_dir)
    } else {
        ctx.config()?
    };
    let model = &config.profile.speaker_embedding;
    let grouping = config.speaker_grouping(model);
    let suggest = grouping.merge.map(|v| v * 100.0);
    let auto_merge = grouping.auto_merge.map(|v| v * 100.0);
    let display =
        |percent: Option<f32>| percent.map_or_else(|| "off".to_owned(), |v| format!("{v}%"));
    ctx.emit(
        json!({"model": model, "preset": grouping.preset, "suggest_at": suggest, "auto_merge_at": auto_merge}),
        |out| {
            writeln!(out, "Speaker grouping ({model}): {:?}", grouping.preset)?;
            writeln!(out, "Suggest at: {}", display(suggest))?;
            writeln!(out, "Merge automatically at: {}", display(auto_merge))
        },
    )
}

/// `library disk-usage`: the library's bytes by kind and the models folder,
/// each with the free space of its own volume. Separate volumes are never
/// summed into one free-space figure. `meetings` adds the ten whose audio
/// takes the most space.
pub(super) fn disk_usage(ctx: &mut Ctx<'_>, meetings: bool) -> Result<()> {
    let config = ctx.config()?;
    let (path, _) = ctx.library_path(&config);
    let models = broscribe_models::ModelStore::new(ctx.data_dir())
        .root()
        .to_owned();
    let breakdown = broscribe_core::fsutil::library_breakdown(
        &path,
        &models,
        &broscribe_platform::release_layout::is_reparse,
        &mut || ctx.check_request_cancelled(),
    )?;
    // A models folder inside the library was counted by that walk.
    let models_bytes = if breakdown.models_nested {
        breakdown.nested_models_bytes
    } else {
        // Keep `models_bytes: u64` in the CLI JSON contract (reporting 0 when
        // the models root is skipped as a link or non-directory).
        broscribe_core::fsutil::models_dir_bytes(
            &models,
            Some(&path),
            &broscribe_platform::release_layout::is_reparse,
            &mut || ctx.check_request_cancelled(),
        )?
        .unwrap_or(0)
    };
    let system = broscribe_platform_native::NativePlatform::system_info();
    let free_bytes = system.free_disk_bytes(&path)?;
    let models_free_bytes = system.free_disk_bytes(&models)?;
    // Unknown counts as separate: never one denominator for two volumes.
    let models_same_volume = broscribe_platform::same_volume(&path, &models).unwrap_or(false);
    let library_total_bytes = breakdown.library_total_bytes();
    let largest = if meetings {
        broscribe_core::index::Index::largest_meetings_at(
            &path,
            &breakdown.meeting_audio,
            &broscribe_platform::release_layout::is_reparse,
        )?
    } else {
        Vec::new()
    };
    let mut report = json!({
        "library": path,
        "library_bytes": breakdown.all_bytes,
        "free_bytes": free_bytes,
        "audio_bytes": breakdown.audio_bytes,
        "transcripts_bytes": breakdown.transcripts_bytes,
        "other_bytes": breakdown.other_bytes(),
        "library_total_bytes": library_total_bytes,
        "library_free_bytes": free_bytes,
        "models": models,
        "models_bytes": models_bytes,
        "models_free_bytes": models_free_bytes,
        "models_same_volume": models_same_volume,
    });
    if meetings {
        report["largest_meetings"] = json!(largest);
    }
    ctx.emit(
        report,
        |out| {
            writeln!(
                out,
                "{library_total_bytes} bytes in the library ({} audio, {} transcripts, {} other), {free_bytes} bytes free on its disk.",
                breakdown.audio_bytes,
                breakdown.transcripts_bytes,
                breakdown.other_bytes(),
            )?;
            if models_same_volume {
                writeln!(out, "{models_bytes} bytes of models on the same disk.")?;
            } else {
                writeln!(
                    out,
                    "{models_bytes} bytes of models on another disk, {models_free_bytes} bytes free there."
                )?;
            }
            for meeting in &largest {
                writeln!(
                    out,
                    "{} bytes of audio: {}  {}  {}",
                    meeting.audio_bytes,
                    meeting.id,
                    meeting.started_at.format("%Y-%m-%d"),
                    super::read::plain_title(meeting.title.as_deref()),
                )?;
            }
            Ok(())
        },
    )
}

/// Change the configured folder only after the running app and helper have
/// drained. The helper's connection-owned admission fences capture starts.
pub(super) fn switch_library(
    ctx: &mut Ctx<'_>,
    path: &std::path::Path,
    timeout: u64,
) -> Result<()> {
    use broscribe_core::{Error, Library};
    use broscribe_platform::shell::{HANDOFF_DONE, HandoffRequest};
    use broscribe_platform_native::library_switch::{self, SwitchDeps, SwitchRequest};
    use std::time::{Duration, Instant};

    if ctx.paths.library_from_env.is_some() || ctx.library_flag.is_some() {
        return Err(Error::InvalidInput(
            "remove the library override before switching libraries".into(),
        ));
    }
    let config = ctx.config()?;
    let (old, _) = ctx.configured_library_path(&config);
    let data = ctx.data_dir();
    let channel = broscribe_platform_native::NativePlatform::instance_channel(data);
    let total = Duration::from_secs(timeout);
    let deadline = Instant::now() + total;
    let interval = Duration::from_millis(250);
    let remaining = || deadline.saturating_duration_since(Instant::now());

    let outcome = library_switch::switch_library(
        SwitchRequest {
            data_dir: data,
            old_library: &old,
            expected_saved_library: config.library.as_deref(),
            target: path,
            timeout: total,
            coordinate_app: Some(channel.as_ref()),
            phase_gate: None,
            confirm_ready_before_commit: None,
        },
        SwitchDeps {
            autostart: ctx.deps.autostart.as_ref(),
            agent_instance: ctx.deps.agent_instance.as_ref(),
            process: ctx.deps.process.as_ref(),
        },
        &mut || ctx.check_request_cancelled(),
        &mut |target| {
            Library::open(std::path::absolute(target).map_err(|e| Error::io_at(target, e))?)
        },
    )
    .map_err(cli_switch_error)?;

    if outcome.had_app {
        loop {
            if remaining().is_zero() {
                return Err(Error::LibraryBusy(
                    "library saved, but the app did not finish switching before the timeout".into(),
                ));
            }
            match channel
                .request(
                    HandoffRequest::ReloadLibrary,
                    remaining().min(Duration::from_secs(2)),
                )
                .map_err(|err| {
                    cli_switch_error(
                        broscribe_platform_native::library_switch::SwitchError::after_commit(err),
                    )
                })?
                .as_str()
            {
                HANDOFF_DONE => break,
                "busy" => std::thread::sleep(interval),
                _ => {
                    return Err(Error::Unsupported(
                        "library saved, but the app refused to switch".into(),
                    ));
                }
            }
        }
        loop {
            if remaining().is_zero() {
                return Err(Error::LibraryBusy(
                    "library saved, but the app did not reopen it before the timeout".into(),
                ));
            }
            if channel
                .request(
                    HandoffRequest::LibraryApplied,
                    remaining().min(Duration::from_secs(1)),
                )
                .is_ok_and(|answer| answer == "applied")
            {
                break;
            }
            std::thread::sleep(interval);
        }
    }
    ctx.emit(
        json!({
            "library_folder": outcome.library_folder,
            "agent_switched": outcome.agent_switched,
            "app_switched": outcome.had_app,
        }),
        |out| writeln!(out, "Library folder: {}", outcome.library_folder.display()),
    )
}

fn cli_switch_error(
    err: broscribe_platform_native::library_switch::SwitchError,
) -> broscribe_core::Error {
    use broscribe_core::Error;

    if !err.config_saved {
        return err.error;
    }
    let text = err.error.to_string();
    if text.to_ascii_lowercase().contains("library saved") {
        return err.error;
    }
    let code = err.error.code();
    match err.error {
        Error::Io { context, source } => Error::Io {
            context: format!("library saved, but failed during {context}"),
            source,
        },
        Error::LibraryBusy(message) => Error::LibraryBusy(format!("library saved, but {message}")),
        Error::Service { code, message } => Error::Service {
            code,
            message: format!("library saved, but {message}"),
        },
        other => Error::Service {
            code,
            message: format!("library saved, but {other}"),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn library_breakdown(
        root: &std::path::Path,
        models: &std::path::Path,
        cancelled: &mut dyn FnMut() -> Result<()>,
    ) -> Result<broscribe_core::fsutil::LibraryBreakdown> {
        broscribe_core::fsutil::library_breakdown(
            root,
            models,
            &broscribe_platform::release_layout::is_reparse,
            cancelled,
        )
    }

    fn models_dir_bytes(
        models: &std::path::Path,
        exclude: Option<&std::path::Path>,
        cancelled: &mut dyn FnMut() -> Result<()>,
    ) -> Result<Option<u64>> {
        broscribe_core::fsutil::models_dir_bytes(
            models,
            exclude,
            &broscribe_platform::release_layout::is_reparse,
            cancelled,
        )
    }

    #[test]
    fn library_breakdown_sorts_files_by_kind_and_sums_exactly() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("library");
        let write = |relative: &str, bytes: usize| {
            let path = root.join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, vec![0_u8; bytes]).unwrap();
        };
        write("2026/03/m-0000aa/audio.m4a", 1000);
        write("2026/03/m-0000aa/mic.WAV", 10);
        write("2026/03/m-0000aa/meeting.json", 200);
        write("2026/03/m-0000aa/transcript.md", 30);
        write(".index/index.sqlite", 400);
        // Only a text: it takes no room for audio.
        write("2026/03/m-0000bb/meeting.json", 0);
        write("2026/04/m-0000cc/tracks/system.flac", 2000);
        // People records and non-month folders under a year are not transcripts.
        write("people/p-000001/person.md", 50);
        write("people/p-000001/voiceprints.json", 60);
        write("people/p-000001/sample.bin", 7);
        write("2026/archive/notes.md", 12);
        write("models/synthetic/model.onnx", 5000);
        let models = root.join("models");
        let never = &mut || Ok(());
        let breakdown = library_breakdown(&root, &models, never).unwrap();
        assert_eq!(breakdown.all_bytes, 8769);
        assert_eq!(breakdown.audio_bytes, 3010);
        // A meeting counts the audio of its subfolders.
        let mut by_meeting = breakdown.meeting_audio.clone();
        by_meeting.sort();
        assert_eq!(
            by_meeting,
            [("2026/03/m-0000aa", 1010), ("2026/04/m-0000cc", 2000)]
                .map(|(dir, bytes)| (dir.into(), bytes))
        );
        assert_eq!(breakdown.transcripts_bytes, 630);
        assert_eq!(breakdown.nested_models_bytes, 5000);
        assert!(breakdown.models_nested);
        assert_eq!(breakdown.library_total_bytes(), 3769);
        assert_eq!(breakdown.other_bytes(), 129);
        // Models elsewhere leave the library's own files whole.
        let apart = library_breakdown(&root, &dir.path().join("models"), never).unwrap();
        assert_eq!(apart.nested_models_bytes, 0);
        assert!(!apart.models_nested);
        assert_eq!(apart.other_bytes(), 5129);
        assert_eq!(broscribe_platform::same_volume(&root, &models), Some(true));

        // When root equals models, count it once as models rather than library other.
        let same_root = library_breakdown(&models, &models, never).unwrap();
        assert!(same_root.models_nested);
        assert_eq!(same_root.nested_models_bytes, 5000);
        assert_eq!(same_root.all_bytes, 5000);
        assert_eq!(same_root.library_total_bytes(), 0);

        // Hardened non-nested models walk: sums regular files, returns Some(0) when
        // missing, excludes a nested library root, and propagates cancellation.
        assert_eq!(models_dir_bytes(&models, None, never).unwrap(), Some(5000));
        assert_eq!(
            models_dir_bytes(&dir.path().join("missing-models"), None, never).unwrap(),
            Some(0)
        );
        assert!(
            models_dir_bytes(&models, None, &mut || Err(Error::InvalidInput(
                "cancel".into()
            )))
            .is_err()
        );

        let outer_models = dir.path().join("outer-models");
        let nested_library = outer_models.join("meetings");
        let nested_audio = nested_library.join("2026/03/m-0000aa/audio.m4a");
        std::fs::create_dir_all(nested_audio.parent().unwrap()).unwrap();
        std::fs::write(&nested_audio, vec![0_u8; 1000]).unwrap();
        let outer_model = outer_models.join("synthetic/model.onnx");
        std::fs::create_dir_all(outer_model.parent().unwrap()).unwrap();
        std::fs::write(&outer_model, vec![0_u8; 5000]).unwrap();
        let nested_lib_breakdown =
            library_breakdown(&nested_library, &outer_models, never).unwrap();
        assert!(!nested_lib_breakdown.models_nested);
        assert_eq!(nested_lib_breakdown.library_total_bytes(), 1000);
        assert_eq!(
            models_dir_bytes(&outer_models, Some(&nested_library), never).unwrap(),
            Some(5000)
        );

        // A cancelled request stops the walk.
        let cancelled = library_breakdown(&root, &models, &mut || {
            Err(Error::InvalidInput("synthetic cancel".into()))
        });
        assert!(cancelled.is_err());
    }

    /// A link back into the library (or anywhere else) is never followed.
    #[cfg(unix)]
    #[test]
    fn library_breakdown_never_follows_links() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("library");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(root.join("2026/03")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.bin"), [0_u8; 99]).unwrap();
        std::fs::write(root.join("2026/03/meeting.json"), [0_u8; 10]).unwrap();
        std::os::unix::fs::symlink(&root, root.join("2026/loop")).unwrap();
        std::os::unix::fs::symlink(dir.path(), root.join("elsewhere")).unwrap();
        let models = dir.path().join("models");
        std::fs::create_dir_all(&models).unwrap();
        std::fs::write(models.join("model.onnx"), [0_u8; 25]).unwrap();
        std::os::unix::fs::symlink(&outside, models.join("linked")).unwrap();
        let breakdown = library_breakdown(&root, &models, &mut || Ok(())).unwrap();
        assert_eq!(breakdown.all_bytes, 10);
        assert_eq!(breakdown.transcripts_bytes, 10);
        assert_eq!(
            models_dir_bytes(&models, None, &mut || Ok(())).unwrap(),
            Some(25)
        );
        let symlink_models = dir.path().join("models-link");
        std::os::unix::fs::symlink(&outside, &symlink_models).unwrap();
        assert_eq!(
            models_dir_bytes(&symlink_models, None, &mut || Ok(())).unwrap(),
            None
        );
    }

    #[test]
    fn cli_switch_error_preserves_saved_context_and_error_code() {
        use broscribe_platform_native::library_switch::SwitchError;

        let io_err = cli_switch_error(SwitchError::after_commit(Error::io(
            "syncing config folder",
            std::io::Error::other("injected sync error"),
        )));
        assert_eq!(io_err.code(), "io");
        assert!(io_err.to_string().contains("library saved"), "{io_err}");

        let busy_err = cli_switch_error(SwitchError::after_commit(Error::LibraryBusy(
            "agent did not stop".into(),
        )));
        assert_eq!(busy_err.code(), "library_busy");
        assert!(busy_err.to_string().contains("library saved"), "{busy_err}");

        let svc_err = cli_switch_error(SwitchError::after_commit(Error::Service {
            code: "agent_unreachable",
            message: "agent failed to restart".into(),
        }));
        assert_eq!(svc_err.code(), "agent_unreachable");
        assert!(svc_err.to_string().contains("library saved"), "{svc_err}");

        let pre_err = cli_switch_error(SwitchError::refused(Error::LibraryBusy(
            "the saved library changed while waiting".into(),
        )));
        assert_eq!(pre_err.code(), "library_busy");
        assert!(!pre_err.to_string().contains("library saved"), "{pre_err}");
    }
}
