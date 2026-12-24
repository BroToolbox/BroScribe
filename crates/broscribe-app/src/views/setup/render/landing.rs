use super::*;

impl SetupAssistant {
    pub(super) fn step_heading(&self, cx: &App) -> &'static str {
        if self.step == Step::Ready
            && (self.agent_status(cx).is_some()
                || !self.models_ready(CapturePurpose::TryIt, cx)
                || ["microphone", "system_audio"]
                    .into_iter()
                    .any(|permission| {
                        !matches!(
                            self.permission_state(permission),
                            Some("granted" | "unsupported")
                        )
                    }))
        {
            i18n::t(Key::SetupFrameAlmostReady, cx)
        } else {
            self.step.title_in(i18n::locale(cx))
        }
    }

    pub(super) fn render_landing(&self, cx: &mut Context<Self>) -> AnyElement {
        match self.step {
            Step::Welcome => self.welcome(cx).into_any_element(),
            Step::Ready => self.ready(cx).into_any_element(),
            _ => self.overview(cx).into_any_element(),
        }
    }

    fn welcome(&self, cx: &App) -> Div {
        use gpui::assets::IconName;

        let plan = [
            Key::SetupFramePlanLanguages,
            Key::SetupFramePlanPermissions,
            Key::SetupFramePlanVoice,
            Key::SetupFramePlanTest,
        ];
        kit::stack()
            .items_stretch()
            .gap(kit::SPACE_3)
            .child(
                kit::stack().items_stretch().children(
                    [
                        (
                            "setup-welcome-recording",
                            IconName::AudioLines,
                            Key::SetupFrameWelcomeRecording,
                        ),
                        (
                            "setup-welcome-voice",
                            IconName::Users,
                            Key::SetupFrameWelcomeVoice,
                        ),
                        (
                            "setup-welcome-privacy",
                            IconName::Lock,
                            Key::SetupFrameWelcomePrivacy,
                        ),
                        (
                            "setup-welcome-download",
                            IconName::Clock,
                            Key::SetupFrameWelcomeDownload,
                        ),
                    ]
                    .map(|(id, icon, key)| {
                        div()
                            .flex()
                            .gap(kit::SPACE_2)
                            .child(
                                crate::ui::icons::icon(icon)
                                    .text_color(cx.theme().muted_foreground),
                            )
                            .child(
                                text_line(id, Role::Label, i18n::t(key, cx))
                                    .min_w_0()
                                    .text_role(TextRole::Body),
                            )
                    }),
                ),
            )
            .child(
                kit::stack()
                    .id("setup-welcome-plan")
                    .debug_selector(|| "setup-welcome-plan".into())
                    .items_stretch()
                    .pt(kit::SPACE_3)
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .child(crate::ui::heading(
                        "setup-welcome-plan-title",
                        i18n::t(Key::SetupFramePlan, cx),
                    ))
                    .children(
                        Step::DISPLAYED[..ESSENTIAL_SETUP_COUNT]
                            .iter()
                            .zip(plan)
                            .enumerate()
                            .map(|(index, (step, detail))| {
                                let number =
                                    crate::ui::format::integer_in(i18n::locale(cx), index + 1);
                                let detail = i18n::t(detail, cx);
                                let title = step.title_in(i18n::locale(cx));
                                let line = format!("{title} · {detail}");
                                let copy = gpui::StyledText::new(line.clone()).with_highlights([(
                                    0..title.len(),
                                    gpui::HighlightStyle {
                                        color: Some(cx.theme().foreground),
                                        font_weight: Some(FontWeight::MEDIUM),
                                        ..Default::default()
                                    },
                                )]);
                                div()
                                    .flex()
                                    .gap(kit::SPACE_2)
                                    .child(
                                        div()
                                            .flex()
                                            .flex_none()
                                            .items_center()
                                            .justify_center()
                                            .size(kit::CONTROL_XS)
                                            .rounded_full()
                                            .border_1()
                                            .border_color(cx.theme().border)
                                            .text_role(TextRole::Micro)
                                            .child(number.clone()),
                                    )
                                    .child(
                                        div()
                                            .id(("setup-welcome-plan-step", index))
                                            .spoken(Role::Label, format!("{number}. {line}"))
                                            .min_w_0()
                                            .text_role(TextRole::Body)
                                            .text_color(cx.theme().muted_foreground)
                                            .child(copy),
                                    )
                            }),
                    )
                    .child(muted(
                        "setup-welcome-plan-recommended",
                        i18n::t(Key::SetupFrameOptional, cx),
                        cx,
                    )),
            )
    }

    fn ready(&self, cx: &Context<Self>) -> Div {
        use kit::StatusKind::{Attention, Done, Pending};
        let config = self.state.read(cx).config().clone();
        let running = self.agent_status(cx).is_none();
        let download = self.render_download(DownloadTarget::SpeechProfile, cx);
        let catalog = self.state.read(cx).model_catalog().read(cx);
        let fallback_models = if download.is_none() {
            let (text, repair_link) = if catalog.error().is_some() {
                (i18n::t(Key::SpeechUnavailable, cx), false)
            } else if !catalog.list_matches_profile(&config.profile) {
                (i18n::t(Key::SpeechCheckingSpeech, cx), false)
            } else if required_profile_models(catalog.list()).is_err() {
                (i18n::t(Key::SpeechUnavailable, cx), true)
            } else {
                (i18n::t(Key::SpeechMissing, cx), false)
            };
            let mut block = kit::stack().child(kit::status_without_wait_clock(
                "setup-ready-models",
                Pending,
                text,
                cx,
            ));
            if repair_link {
                block = block.child(self.settings_link(
                    crate::state::SettingsPage::SpeechModels,
                    Key::SpeechOpenSettings,
                    cx,
                ));
            }
            Some(block)
        } else {
            None
        };
        let voice_row = match (self.voice_saved, self.voice_read_failed) {
            (Some(true), _) => row().child(kit::status_line(
                "setup-ready-voice",
                Done,
                i18n::t(Key::SetupFrameVoiceSaved, cx),
                cx,
            )),
            (Some(false), _) => row()
                .child(kit::status_line(
                    "setup-ready-voice",
                    Attention,
                    i18n::t(Key::SetupFrameVoiceMissing, cx),
                    cx,
                ))
                .child(kit::focus_target(self.step_link(
                    Step::Voice,
                    Key::SetupFrameSetUp,
                    cx,
                ))),
            (None, true) => kit::retry_line(
                "setup-ready-voice",
                i18n::t(Key::SetupFrameVoiceUnavailable, cx),
                cx,
                |this, _, cx| this.load_me_exists(cx),
            )
            .min_w_0()
            .max_w_full(),
            (None, false) => row().child(kit::status_without_wait_clock(
                "setup-ready-voice",
                Pending,
                i18n::t(Key::SetupFrameVoiceChecking, cx),
                cx,
            )),
        };
        let mut status = kit::stack()
                .w_full()
                .min_w_0()
                .children(download.or(fallback_models))
                .child(kit::status_line(
                    "setup-ready-agent",
                    if running { Done } else { Attention },
                    if running {
                        i18n::t(Key::SetupFrameAgentRunning, cx)
                    } else {
                        i18n::t(Key::SetupFrameAgentStopped, cx)
                    },
                    cx,
                ))
                .child(voice_row)
                .when(Step::TryIt.completed(&config), |el| {
                    el.child(kit::status_line(
                        "setup-ready-test",
                        Done,
                        if matches!(&self.try_state, TryState::Done(Ok(result)) if result.me == TryMe::Named) {
                            i18n::t(Key::SetupFrameTestIdentified, cx)
                        } else {
                            i18n::t(Key::SetupFrameTestCompleted, cx)
                        },
                        cx,
                    ))
                });
        if !running {
            status = status.child(kit::focus_target(self.step_link(
                Step::Permissions,
                Key::SetupSetUpAccess,
                cx,
            )));
        } else {
            match &self.permissions {
                None => {
                    status = status.child(kit::status_without_wait_clock(
                        "setup-ready-permissions",
                        Pending,
                        i18n::t(Key::SetupFrameAccessChecking, cx),
                        cx,
                    ));
                }
                Some(Err(error)) => {
                    let message = if matches!(
                        error,
                        SetupCause::Label(
                            Key::FeedbackAgentStartPermissions
                                | Key::FeedbackAgentInstallPermissions
                                | Key::FeedbackAgentStartPrompt
                                | Key::AgentStatusStopped
                        )
                    ) {
                        i18n::t(Key::SetupFrameAccessUnavailable, cx).to_owned()
                    } else {
                        error.text_in(i18n::locale(cx))
                    };
                    status = status.child(
                        kit::retry_line(
                            "setup-ready-permissions-error",
                            message,
                            cx,
                            |this, _, cx| {
                                if !this.permission_request_pending {
                                    this.refresh_permissions(None, cx);
                                }
                            },
                        )
                        .min_w_0()
                        .max_w_full(),
                    );
                }
                Some(Ok(_)) if !self.recording_audio_answered() => {
                    status = status.child(kit::focus_target(self.step_link(
                        Step::Permissions,
                        Key::SetupSetUpAccess,
                        cx,
                    )));
                }
                Some(Ok(_)) => {}
            }
        }
        if !self.models_ready(CapturePurpose::TryIt, cx)
            && !self
                .download(cx)
                .read(cx)
                .running_for_speech_profile(&config.profile)
        {
            status = status.child(kit::focus_target(self.step_link(
                Step::Models,
                Key::SetupSetUpModels,
                cx,
            )));
        }
        use broscribe_platform::StatusIconPlace::*;
        let place = crate::ui::status_icon_place(cx);
        let start = match place {
            MenuBar => i18n::t(Key::SetupFrameStartMenu, cx),
            NotificationArea => i18n::t(Key::SetupFrameStartArea, cx),
            SystemTray => i18n::t(Key::SetupFrameStartTray, cx),
            NoTrayHost => i18n::t(Key::SetupFrameStartWindow, cx),
        };
        let mut how = kit::stack().child(text_line("setup-ready-record", Role::Label, start));
        if self.system_settings.host_platform() == HostPlatform::Windows {
            how = how
                .child(text_line(
                    "setup-tray-tip",
                    Role::Note,
                    i18n::t(Key::ShellTrayTip, cx),
                ))
                .children(self.system_settings_button(
                    "setup-open-taskbar-settings",
                    SettingsPane::Taskbar,
                    cx,
                ));
        }
        for (key, track) in [
            ("microphone", Key::SettingsRecordingPermMicLabel),
            ("system_audio", Key::SettingsRecordingPermSystemAudioLabel),
        ] {
            if self.permission_state(key) == Some("denied") {
                status = status.child(kit::status_line(
                    format!("setup-ready-{key}"),
                    Attention,
                    i18n::fmt(Key::SetupFrameDenied, &[("track", i18n::t(track, cx))], cx),
                    cx,
                ));
            }
        }
        let apps = self
            .meeting_apps
            .as_ref()
            .and_then(|apps| apps.as_ref().ok());
        let apps = apps.map_or(&[][..], Vec::as_slice);
        for app in apps {
            if self.policies_waiting.contains(&app.id) {
                let waits = i18n::t(Key::SettingsRecordingMeetingPolicySavedRestart, cx);
                how = how.child(kit::status_line(
                    format!("setup-ready-waiting-{}", app.id),
                    Attention,
                    i18n::fmt(
                        Key::RetentionItem,
                        &[("name", &app.name), ("words", waits)],
                        cx,
                    ),
                    cx,
                ));
            }
        }
        // Only what the agent does now: it runs and has loaded every rule.
        if running && !self.detection_off && self.policies_waiting.is_empty() {
            let policy = ["auto", "ask"].into_iter().find(|policy| {
                apps.iter()
                    .any(|app| app.policy.as_deref() == Some(*policy))
            });
            if let Some(policy) = policy {
                how = how.child(text_line(
                    "setup-ready-detection",
                    Role::Label,
                    if policy == "auto" {
                        i18n::t(Key::SetupFrameAutoRecord, cx)
                    } else {
                        i18n::t(Key::SetupFrameAskRecord, cx)
                    },
                ));
            }
        }
        kit::stack()
            .w_full()
            .min_w_0()
            .gap(kit::SPACE_4)
            .child(
                kit::inset_box("setup-ready-essentials", cx)
                    .max_w_full()
                    .min_w_0()
                    .child(crate::ui::heading(
                        "setup-ready-essentials-title",
                        i18n::t(Key::SetupFrameEssentials, cx),
                    ))
                    .child(status),
            )
            .child(self.step_summary("setup-ready-recommended", true, cx))
            .child(
                kit::inset_box("setup-ready-how", cx)
                    .max_w_full()
                    .min_w_0()
                    .child(crate::ui::heading(
                        "setup-ready-how-title",
                        i18n::t(Key::SetupFrameHowToStart, cx),
                    ))
                    .child(how),
            )
    }

    fn overview(&self, cx: &Context<Self>) -> Div {
        use crate::state::SettingsPage::*;
        let finished = self.essential_steps_done(cx) == ESSENTIAL_SETUP_COUNT;
        kit::stack()
            .gap(kit::SPACE_4)
            .child(text_line(
                "setup-overview-intro",
                Role::Label,
                if finished {
                    i18n::t(Key::SetupFrameRedoIntro, cx)
                } else {
                    i18n::t(Key::SetupFrameUnfinished, cx)
                },
            ))
            .child(self.step_summary("setup-overview-essentials", false, cx))
            .child(self.step_summary("setup-overview-recommended", true, cx))
            .child(
                kit::inset_box("setup-overview-import", cx)
                    .child(crate::ui::heading(
                        "setup-overview-import-title",
                        i18n::t(Key::SetupFrameImportTitle, cx),
                    ))
                    .child(muted(
                        "setup-overview-import-help",
                        i18n::t(Key::SetupFrameImportHelp, cx),
                        cx,
                    ))
                    .child(kit::focus_target(
                        kit::design_button(
                            "setup-import-recordings",
                            i18n::t(Key::SetupFrameImportRecordings, cx),
                            kit::ActionStyle::default(),
                            cx,
                            |this, _, cx| this.choose_recordings(cx),
                        )
                        .tab_stop(true),
                    )),
            )
            .child(
                kit::inset_box("setup-overview-settings-card", cx)
                    .child(crate::ui::heading(
                        "setup-overview-settings",
                        i18n::t(Key::SetupFrameAlsoSettings, cx),
                    ))
                    .child(
                        row().children(
                            [
                                (SpeechAndVoices, Key::SetupFrameOpenWords),
                                (Storage, Key::RecordRecoveryStorage),
                                (Calendars, Key::PeopleSectionConnect),
                                (AiTools, Key::SetupFrameOpenAi),
                            ]
                            .map(|(page, label)| self.settings_link(page, label, cx)),
                        ),
                    ),
            )
    }

    fn step_summary(
        &self,
        id: &'static str,
        recommended: bool,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let (title, steps) = if recommended {
            (
                i18n::t(Key::SetupFrameRecommended, cx),
                &Step::DISPLAYED[ESSENTIAL_SETUP_COUNT..],
            )
        } else {
            (
                i18n::t(Key::SetupFrameEssentials, cx),
                &Step::DISPLAYED[..ESSENTIAL_SETUP_COUNT],
            )
        };
        let config = self.state.read(cx).config();
        kit::inset_box(id, cx)
            .max_w_full()
            .role(Role::Group)
            .aria_label(title)
            .child(crate::ui::heading(format!("{id}-title"), title))
            .children(steps.iter().map(|&step| {
                let completed = step.completed(config);
                row()
                    .justify_between()
                    .child(kit::status_without_wait_clock(
                        format!("setup-overview-{}", step.id()),
                        if completed {
                            kit::StatusKind::Done
                        } else {
                            kit::StatusKind::Pending
                        },
                        format!(
                            "{} · {}",
                            step.title_in(i18n::locale(cx)),
                            step_status(completed, cx)
                        ),
                        cx,
                    ))
                    .child(kit::focus_target(self.step_link(
                        step,
                        if completed {
                            Key::SetupFrameRedo
                        } else {
                            Key::SetupFrameSetUp
                        },
                        cx,
                    )))
            }))
    }

    pub(in crate::views::setup) fn step_link(
        &self,
        step: Step,
        key: Key,
        cx: &Context<Self>,
    ) -> Button {
        let label = i18n::t(key, cx);
        Button::new(format!("setup-open-step-{}", step.id()))
            .label(label)
            .outline()
            .tab_stop(true)
            .when(
                matches!(key, Key::SetupFrameRedo | Key::SetupFrameSetUp),
                |button| {
                    button.accessibility_label(i18n::fmt(
                        Key::SetupFrameStepLink,
                        &[("action", label), ("step", step.title_in(i18n::locale(cx)))],
                        cx,
                    ))
                },
            )
            .on_click(cx.listener(move |this, _, window, cx| {
                this.request_departure(Departure::Step(step), window, cx);
            }))
    }
}
