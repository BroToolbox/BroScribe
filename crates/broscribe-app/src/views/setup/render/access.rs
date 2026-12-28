use super::*;

impl SetupAssistant {
    pub(super) fn agent_step_action(&self, cx: &App) -> Option<StepAction> {
        if self.helper_install == HelperInstall::Running {
            return None;
        }
        let status = self.agent_status(cx)?;
        match status.recovery()? {
            AgentRecovery::Setup | AgentRecovery::Reinstall => Some(StepAction {
                id: "setup-install-helper",
                label: if matches!(status, AgentStartStatus::Outdated { .. }) {
                    i18n::t(Key::AgentRecoveryReinstall, cx)
                } else {
                    i18n::t(Key::SetupStepsInstall, cx)
                },
                disabled: self
                    .state
                    .read(cx)
                    .daemon()
                    .is_some_and(|daemon| daemon.read(cx).panel.recording.is_some())
                    .then_some(i18n::t(Key::SetupStepsInstallBusy, cx)),
                run: Self::install_helper,
            }),
            AgentRecovery::Start | AgentRecovery::Retry => Some(StepAction {
                id: "setup-start-agent",
                label: if matches!(status, AgentStartStatus::Stopped | AgentStartStatus::Idle) {
                    i18n::t(Key::SetupStepsStart, cx)
                } else {
                    i18n::t(Key::SpeechRetry, cx)
                },
                disabled: None,
                run: |this, cx| {
                    if let Some(agent) = this.state.read(cx).agent_starter() {
                        agent.update(cx, |agent, cx| {
                            agent.start(cx);
                        });
                    } else {
                        this.start_helper(cx);
                    }
                },
            }),
            AgentRecovery::LoginItems => self
                .system_settings_label(SettingsPane::LoginItems, cx)
                .map(|label| StepAction {
                    id: "setup-open-login-items",
                    label,
                    disabled: None,
                    run: |this, cx| {
                        this.open_system_setup_settings(
                            "setup-open-login-items".into(),
                            SettingsPane::LoginItems,
                            cx,
                        );
                    },
                }),
        }
    }

    fn render_agent_access(&self, cx: &Context<Self>) -> Div {
        use kit::StatusKind::{Attention, Done, Failed, Pending};
        let status = self.agent_status(cx);
        let busy = self.helper_install == HelperInstall::Running;
        let (kind, text) = match &status {
            _ if busy => (Pending, i18n::t(Key::SetupStepsInstalling, cx).into()),
            None => (Done, i18n::t(Key::SetupStepsRunning, cx).into()),
            Some(status) => (
                if status.is_pending() {
                    Pending
                } else if status.is_failure() {
                    Failed
                } else {
                    Attention
                },
                match status {
                    AgentStartStatus::Stopped => i18n::t(Key::ActivityBadgeStopped, cx).into(),
                    AgentStartStatus::NotInstalled => {
                        i18n::t(Key::SettingsRecordingAppNotInstalled, cx).into()
                    }
                    _ => status.message_in(i18n::locale(cx)).unwrap_or_default(),
                },
            ),
        };
        let mut body = kit::stack()
            .items_start()
            .child(crate::ui::heading(
                "setup-agent-heading",
                i18n::t(Key::SettingsAgentHeading, cx),
            ))
            .child(kit::status_line("setup-agent-status", kind, text, cx));
        if status.is_some() {
            body = body.child(text_line(
                "setup-agent-purpose",
                Role::Label,
                i18n::t(Key::SetupStepsAgentPurpose, cx),
            ));
        }
        if let HelperInstall::Failed(error) = &self.helper_install {
            body = body.child(kit::status_line(
                "setup-helper-install-error",
                Failed,
                failure_text(
                    i18n::t(Key::FeedbackAgentInstallFailed, cx),
                    &sentence(&error.user_text_in(i18n::locale(cx))),
                    "",
                ),
                cx,
            ));
        }
        if let Some(status) = status
            && !busy
        {
            if let Some(details) = status.copy_details()
                && matches!(status, AgentStartStatus::Outdated { .. })
            {
                body = body.child(muted("setup-agent-details", details, cx));
            }
            match status.recovery() {
                Some(AgentRecovery::Setup | AgentRecovery::Reinstall) => {
                    if self.agent_location_advisory {
                        body = body.child(kit::status_line(
                            "setup-agent-location",
                            Attention,
                            i18n::t(Key::SetupStepsAgentLocation, cx),
                            cx,
                        ));
                    }
                }
                Some(AgentRecovery::LoginItems) => {
                    body = body.children(self.settings_error_line(
                        "setup-open-login-items",
                        i18n::t(Key::FeedbackAgentSettingsFailed, cx),
                        cx,
                    ));
                }
                _ => {}
            }
        }
        body.children(
            self.agent_start_error
                .as_ref()
                .map(|e| error_line("setup-agent-start-error", e.text_in(i18n::locale(cx)), cx)),
        )
    }

    pub(in crate::views::setup) fn render_recording_access(&self, cx: &mut Context<Self>) -> Div {
        use kit::StatusKind::{Attention, Done, Pending};
        let active = self.next_permission(cx);
        let running = self.agent_status(cx).is_none();
        let host = self.system_settings.host_platform();
        let mut checklist = kit::stack()
            .items_start()
            .child(text_line(
                "setup-intro",
                Role::Label,
                i18n::t(Key::SetupStepsAccessIntro, cx),
            ))
            .child(self.render_agent_access(cx));
        let audio_unsupported = host != HostPlatform::MacOs
            && self.permission_state("microphone") == Some("unsupported")
            && self.permission_state("system_audio") == Some("unsupported");
        if audio_unsupported {
            checklist = checklist.child(text_line(
                "setup-audio-not-needed",
                Role::Label,
                match host {
                    HostPlatform::Windows => i18n::t(Key::SetupStepsAccessWindows, cx),
                    _ => i18n::t(Key::SetupStepsAccessLinux, cx),
                },
            ));
        } else {
            for (item, key, pane) in [
                (
                    RecordingPermission::Microphone,
                    "microphone",
                    SettingsPane::Microphone,
                ),
                (
                    RecordingPermission::SystemAudio,
                    "system_audio",
                    SettingsPane::SystemAudio,
                ),
            ] {
                let state = self.permission_state(key);
                let (kind, words) = if running {
                    (
                        permission_kind(state),
                        permission_words_in(i18n::locale(cx), state),
                    )
                } else {
                    (Pending, i18n::t(Key::SetupStepsWaiting, cx))
                };
                checklist = checklist
                    .child(crate::ui::heading(
                        format!("setup-{key}-heading"),
                        item.title_in(i18n::locale(cx)),
                    ))
                    .child(kit::status_without_wait_clock(
                        format!("setup-{key}-state"),
                        kind,
                        words,
                        cx,
                    ))
                    .when(active == Some(item), |el| {
                        el.child(text_line(
                            format!("setup-{key}-purpose"),
                            Role::Label,
                            item.purpose_in(i18n::locale(cx)),
                        ))
                    })
                    .children(self.permission_settings_line(key, pane, cx));
            }
        }
        checklist = checklist.child(self.recording_microphone(cx));
        if running && (audio_unsupported || self.permission_state("microphone") == Some("granted"))
        {
            let checking = self.capture.is_some();
            checklist = checklist
                .child(kit::focus_target(
                    Button::new("mic-check")
                        .outline()
                        .tab_stop(true)
                        .label(if checking {
                            i18n::t(Key::SetupStepsListening, cx)
                        } else {
                            i18n::t(Key::SetupStepsMicTest, cx)
                        })
                        .disabled(checking)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.start_capture(CapturePurpose::MicCheck, cx);
                        })),
                ))
                .children(self.render_meter(cx));
        }
        if let Some(outcome) = &self.mic_check.outcome
            && self.mic_check.audio == self.state.read(cx).config().audio
        {
            let tested = match (
                self.mic_check.name.as_deref(),
                self.mic_check.system_default,
            ) {
                (Some(name), true) => Some(i18n::fmt(
                    Key::SettingsRecordingMicDefaultNamed,
                    &[("name", name)],
                    cx,
                )),
                (None, true) => Some(i18n::t(Key::SettingsRecordingMicDefault, cx).to_owned()),
                (name, false) => name.map(str::to_owned),
            };
            if let Some(name) = tested {
                checklist = checklist.child(muted(
                    "mic-check-device",
                    i18n::fmt(Key::SetupMicTested, &[("name", &name)], cx),
                    cx,
                ));
            }
            checklist = checklist
                .children(channel_line(self.mic_check.channel, cx))
                .child(outcome_line("mic-check-result", Role::Status, outcome, cx));
            if let Some(peaks) = mic_peaks_in(i18n::locale(cx), &self.mic_check.peaks) {
                checklist = checklist.child(muted("mic-check-channel-peaks", peaks, cx));
            }
            if !outcome.succeeded() && self.permission_state("microphone") != Some("denied") {
                checklist = checklist.children(self.system_settings_button(
                    "setup-mic-test-settings",
                    SettingsPane::Microphone,
                    cx,
                ));
            }
        }
        if running && let Some(Err(error)) = &self.permissions {
            checklist = checklist.child(kit::retry_line(
                "setup-permissions-error",
                error.text_in(i18n::locale(cx)),
                cx,
                |this, _, cx| this.refresh_permissions(None, cx),
            ));
        }
        let notification = match self.notification_authorization {
            Some(NotificationAuthorization::Granted) => Some("granted"),
            Some(NotificationAuthorization::Denied) => Some("denied"),
            Some(NotificationAuthorization::NotDetermined) => Some("not_determined"),
            Some(NotificationAuthorization::Unsupported) => Some("unsupported"),
            _ => None,
        };
        checklist = checklist
            .child(crate::ui::heading(
                "setup-notifications-heading",
                RecordingPermission::Notifications.title_in(i18n::locale(cx)),
            ))
            .child(kit::status_without_wait_clock(
                "setup-notifications-state",
                permission_kind(notification),
                permission_words_in(i18n::locale(cx), notification),
                cx,
            ))
            .when(active == Some(RecordingPermission::Notifications), |el| {
                el.child(text_line(
                    "setup-notifications-purpose",
                    Role::Label,
                    RecordingPermission::Notifications.purpose_in(i18n::locale(cx)),
                ))
            });
        if notification == Some("denied") {
            let message = if host == HostPlatform::Windows {
                Key::SetupStepsNotificationsWindows
            } else {
                Key::SetupStepsNotificationsMenu
            };
            checklist = checklist
                .child(kit::status_line(
                    "setup-notifications-off",
                    Attention,
                    i18n::t(message, cx),
                    cx,
                ))
                .children(self.system_settings_button(
                    "setup-open-notification-settings",
                    SettingsPane::Notifications,
                    cx,
                ));
        }
        checklist
            .child(crate::ui::heading(
                "setup-meeting-names-heading",
                RecordingPermission::MeetingNames.title_in(i18n::locale(cx)),
            ))
            .child(kit::status_without_wait_clock(
                "setup-accessibility-state",
                if self.accessibility_trusted {
                    Done
                } else {
                    Pending
                },
                if self.accessibility_trusted {
                    i18n::t(Key::SettingsRecordingPermAllowed, cx)
                } else if self.accessibility_answered {
                    i18n::t(Key::SettingsRecordingPermNotAllowed, cx)
                } else {
                    i18n::t(Key::SettingsRecordingPermNotAsked, cx)
                },
                cx,
            ))
            .when(active == Some(RecordingPermission::MeetingNames), |el| {
                el.child(text_line(
                    "setup-accessibility-note",
                    Role::Label,
                    RecordingPermission::MeetingNames.purpose_in(i18n::locale(cx)),
                ))
                .child(kit::focus_target(
                    Button::new("setup-skip-meeting-names")
                        .outline()
                        .label(i18n::t(Key::ReviewSkip, cx))
                        .tab_stop(true)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.accessibility_answered = true;
                            this.continue_recording_access(cx);
                        })),
                ))
            })
            .children(
                (!self.accessibility_trusted && self.accessibility_answered)
                    .then(|| {
                        self.system_settings_button(
                            "setup-open-accessibility-settings",
                            SettingsPane::Accessibility,
                            cx,
                        )
                    })
                    .flatten(),
            )
    }

    fn recording_microphone(&self, cx: &Context<Self>) -> impl IntoElement {
        let pinned = self.state.read(cx).config().audio.pinned_mic.as_deref();
        let words = match &self.recording_devices {
            None => i18n::t(Key::SettingsRecordingMicLoading, cx).into(),
            Some(Err(error)) => failure_text(
                i18n::t(Key::FeedbackSettingsListMics, cx),
                &sentence(&error.user_text_in(i18n::locale(cx))),
                "",
            ),
            Some(Ok(devices)) => active_microphone_in(i18n::locale(cx), devices, pinned),
        };
        kit::stack()
            .items_start()
            .child(muted("setup-recording-microphone", words, cx))
            .child(text_line(
                "setup-recording-mic-settings",
                Role::Label,
                i18n::t(Key::SetupStepsMicIntro, cx),
            ))
            .child(self.settings_link(
                crate::state::SettingsPage::Recording,
                Key::SetupStepsMicChoose,
                cx,
            ))
    }

    fn system_settings_label(&self, pane: SettingsPane, cx: &App) -> Option<&'static str> {
        let label = match self.system_settings.host_platform() {
            HostPlatform::MacOs if pane == SettingsPane::LoginItems => {
                i18n::t(Key::AgentRecoveryLoginItems, cx)
            }
            HostPlatform::MacOs => i18n::t(Key::SettingsRecordingOpenSystemSettings, cx),
            HostPlatform::Windows if pane == SettingsPane::Taskbar => {
                i18n::t(Key::SetupStepsTaskbar, cx)
            }
            HostPlatform::Windows => i18n::t(Key::RecordRecoveryMicPrivacy, cx),
            HostPlatform::Linux => return None,
        };
        self.system_settings.supports(pane).then_some(label)
    }

    fn open_system_setup_settings(
        &mut self,
        id: ElementId,
        pane: SettingsPane,
        cx: &mut Context<Self>,
    ) {
        self.settings_error = self.system_settings.open(pane).err().map(|error| {
            tracing::warn!(code = error.code(), "opening permission settings");
            id
        });
        cx.notify();
    }

    pub(in crate::views::setup) fn system_settings_button(
        &self,
        id: impl Into<ElementId>,
        pane: SettingsPane,
        cx: &Context<Self>,
    ) -> Option<Div> {
        let id = id.into();
        let label = self.system_settings_label(pane, cx)?;
        let error_id = id.clone();
        Some(
            kit::stack()
                .items_start()
                .child(kit::focus_target(
                    Button::new(id.clone())
                        .label(label)
                        .outline()
                        .self_start()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.open_system_setup_settings(id.clone(), pane, cx);
                        })),
                ))
                .children(self.settings_error_line(
                    error_id,
                    i18n::t(Key::FeedbackAgentSettingsFailed, cx),
                    cx,
                )),
        )
    }

    fn permission_settings_line(
        &self,
        key: &'static str,
        pane: SettingsPane,
        cx: &Context<Self>,
    ) -> Option<Div> {
        let state = self.permissions.as_ref()?.as_ref().ok()?[key].as_str()?;
        if state != "denied" {
            return None;
        }
        let detail = match pane {
            SettingsPane::Microphone => {
                microphone_instructions(i18n::locale(cx), self.system_settings.host_platform())
            }
            _ => system_audio_instructions(i18n::locale(cx), self.system_settings.host_platform()),
        };
        Some(
            row()
                .child(crate::ui::kit::status_line(
                    format!("setup-{key}-denied"),
                    crate::ui::kit::StatusKind::Attention,
                    i18n::t(Key::FeedbackAgentDenied, cx),
                    cx,
                ))
                .child(muted(format!("setup-{key}-denied-help"), detail, cx))
                .children(self.system_settings_button(
                    format!("setup-open-{key}-settings"),
                    pane,
                    cx,
                )),
        )
    }
}
