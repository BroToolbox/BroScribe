use super::*;

impl SetupAssistant {
    /// Live Me and Others meters while the helper's check runs: what the
    /// microphone hears and the test sound it plays.
    fn render_audio_check_meters(&self, cx: &App) -> AnyElement {
        let meters = self.audio_check_meters;
        let Some(me) = meters.me else {
            return muted(
                "audio-check-waiting",
                i18n::t(Key::SetupStepsMicWait, cx),
                cx,
            )
            .into_any_element();
        };
        let others = meters.others.unwrap_or_default();
        kit::stack()
            .child(kit::level_meter(
                "audio-check-me",
                kit::Track::Me,
                me.rms_dbfs(),
                kit::MeterState::Recording,
                cx,
            ))
            .child(kit::level_meter(
                "audio-check-others",
                kit::Track::Others,
                others.rms_dbfs(),
                kit::MeterState::Recording,
                cx,
            ))
            .when(self.audio_check_clipped, |el| {
                el.child(clipping_warning(cx))
            })
            .into_any_element()
    }

    fn audio_check_action(&self, cx: &App) -> StepAction {
        let disabled = if self.helper != Some(Ok(HelperRoute::Running)) {
            Some(i18n::t(Key::SetupStepsAudioInstall, cx))
        } else {
            (self.audio_checking || self.model_action_busy(cx))
                .then_some(i18n::t(Key::SetupStepsBusy, cx))
        };
        StepAction {
            id: "setup-audio-check",
            label: if self.audio_checking {
                i18n::t(Key::SetupStepsAudioPlaying, cx)
            } else {
                i18n::t(Key::SetupStepsAudioRun, cx)
            },
            disabled,
            run: Self::start_audio_check,
        }
    }

    pub(super) fn audio_step_action(&self, cx: &App) -> Option<StepAction> {
        (self.audio_checking || !matches!(self.audio_check, Some(Ok(_))))
            .then(|| self.audio_check_action(cx))
    }

    pub(in crate::views::setup) fn render_audio_check(
        &mut self,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let checking = self.audio_checking;
        let helper_ready = self.helper == Some(Ok(HelperRoute::Running));
        let mut el = div().flex().flex_col().gap_2().child(text_line(
            "setup-intro",
            Role::Label,
            i18n::t(Key::SetupStepsAudioIntro, cx),
        ));
        el = el.child(match &self.helper {
            Some(Ok(HelperRoute::Native)) => muted(
                "audio-check-native",
                i18n::t(Key::SetupStepsAudioNeedsAgent, cx),
                cx,
            )
            .into_any_element(),
            _ => self.render_device_picker(cx),
        });
        el = el
            .when(!checking && !helper_ready, |el| {
                el.child(kit::focus_target(self.step_link(
                    Step::Permissions,
                    Key::SetupStepsAccessGo,
                    cx,
                )))
            })
            .when(matches!(self.audio_check, Some(Ok(_))) && !checking, |el| {
                el.child(self.audio_check_action(cx).button(false, cx))
            });
        if checking {
            el = el
                .child(crate::ui::kit::status_line(
                    "audio-check-running",
                    crate::ui::kit::StatusKind::Pending,
                    i18n::t(Key::SetupStepsAudioPlaying, cx),
                    cx,
                ))
                .child(self.render_audio_check_meters(cx));
        }
        match &self.audio_check {
            None => {}
            Some(Err(e)) => {
                el = el.child(error_line(
                    "audio-check-result",
                    e.text_in(i18n::locale(cx)),
                    cx,
                ))
            }
            Some(Ok(result)) => {
                let output = match &result.output.output_data_source {
                    Some(source) => format!("{} ({source})", result.output.name),
                    None => result.output.name.clone(),
                };
                let headline = result.setup.as_ref().map_or_else(
                    || i18n::t(Key::SetupStepsAudioDone, cx).to_owned(),
                    |setup| {
                        i18n::fmt(
                            Key::SetupStepsAudioSetup,
                            &[("setup", setup_label_in(i18n::locale(cx), setup))],
                            cx,
                        )
                    },
                );
                el = el
                    .child(kit::status_line(
                        "audio-check-result",
                        kit::StatusKind::Done,
                        headline,
                        cx,
                    ))
                    .children(channel_line(result.channel, cx));
                if result.bluetooth_call_profile {
                    el = el.child(crate::ui::kit::status_line(
                        "audio-check-bluetooth",
                        crate::ui::kit::StatusKind::Attention,
                        i18n::t(Key::SetupStepsBluetooth, cx),
                        cx,
                    ));
                }
                let unsaved = result.unsaved().or_else(|| {
                    (!result.matches_input(self.state.read(cx).config()))
                        .then_some(Key::SetupStepsChannelUnavailable)
                });
                if let Some(reason) = unsaved {
                    el = el.child(crate::ui::kit::status_line(
                        "audio-check-unmeasured",
                        crate::ui::kit::StatusKind::Attention,
                        i18n::t(reason, cx),
                        cx,
                    ));
                } else {
                    el = el
                        .child(self.echo_choices(&result.recommendation, cx))
                        .child(muted(
                            "audio-check-continue-note",
                            i18n::fmt(
                                Key::SetupStepsAudioSave,
                                &[("input", &result.input.name), ("output", &output)],
                                cx,
                            ),
                            cx,
                        ));
                }
                el = el
                    .child(kit::disclosure(
                        "audio-check-measurements",
                        i18n::t(Key::SetupStepsMeasurements, cx),
                        self.measurements_open,
                        cx,
                        |this, _, cx| {
                            this.measurements_open = !this.measurements_open;
                            cx.notify();
                        },
                    ))
                    .when(self.measurements_open, |el| {
                        let input = if result.input_identified {
                            result.input.name.as_str()
                        } else {
                            i18n::t(Key::SetupStepsInputUnverified, cx)
                        };
                        el.child(muted(
                            "audio-check-devices",
                            i18n::fmt(
                                Key::SetupStepsDevices,
                                &[("input", input), ("output", &output)],
                                cx,
                            ),
                            cx,
                        ))
                        .child(muted(
                            "audio-check-delay",
                            audio_check_measurements_in(i18n::locale(cx), result),
                            cx,
                        ))
                    });
            }
        }
        el.into_any_element()
    }

    /// The echo handlings after a measured audio check, as one radio group
    /// with `recommendation` marked.
    pub(in crate::views::setup) fn echo_choices(
        &self,
        recommendation: &str,
        cx: &mut Context<Self>,
    ) -> ChoiceGroup {
        let mut choices = ChoiceGroup::new(
            kit::stack().child(text_line(
                "setup-echo-label",
                Role::Label,
                i18n::t(Key::SetupStepsEcho, cx),
            )),
            "echo-handling",
            i18n::t(Key::SetupStepsEcho, cx),
        );
        for (id, label, description) in ECHO_HANDLINGS {
            let label = i18n::t(label, cx);
            let description = i18n::t(description, cx);
            let recommended = id == recommendation;
            let option = choice(
                SharedString::from(format!("echo-{id}")),
                label,
                self.echo_choice.as_deref() == Some(id),
                cx.listener(move |this, _: &bool, _, cx| {
                    this.echo_choice = Some(id.to_owned());
                    cx.notify();
                }),
            )
            .accessibility_label(if recommended {
                i18n::fmt(
                    Key::SetupStepsEchoRecommended,
                    &[("label", label), ("description", description)],
                    cx,
                )
            } else {
                format!("{label}, {description}")
            })
            .details(muted(format!("echo-description-{id}"), description, cx));
            choices = choices.option(if recommended {
                option.trailing(kit::badge(
                    kit::BadgeTone::Neutral,
                    i18n::t(Key::SetupStepsRecommended, cx),
                    cx,
                ))
            } else {
                option
            });
        }
        choices
    }

    pub(in crate::views::setup) fn render_summaries(&mut self, cx: &App) -> AnyElement {
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(text_line(
                "setup-intro",
                Role::Label,
                i18n::t(Key::SetupStepsSummaries, cx),
            ))
            .child(self.providers.clone())
            .into_any_element()
    }

    pub(in crate::views::setup) fn render_meeting_apps(
        &mut self,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut el = div().flex().flex_col().gap_2().child(text_line(
            "setup-intro",
            Role::Label,
            i18n::t(Key::SetupStepsAppsIntro, cx),
        ));
        let failed = |e: &CliError, cx: &Context<Self>| {
            kit::retry_line(
                "meeting-apps-state",
                failure_text(
                    i18n::t(Key::SetupStepsAppsFailed, cx),
                    &sentence(&e.user_text_in(i18n::locale(cx))),
                    "",
                ),
                cx,
                |this, _, cx| {
                    if matches!(this.meeting_apps, Some(Err(_))) {
                        this.meeting_apps = None;
                    }
                    this.load_meeting_apps(cx);
                    cx.notify();
                },
            )
        };
        match &self.meeting_apps {
            None => {
                el = el.child(crate::ui::kit::status_line(
                    "meeting-apps-state",
                    crate::ui::kit::StatusKind::Pending,
                    i18n::t(Key::SetupStepsAppsWait, cx),
                    cx,
                ))
            }
            Some(Err(e)) => {
                el = el.child(failed(e, cx));
            }
            Some(Ok(apps)) => {
                el = el.children(self.meeting_apps_error.as_ref().map(|e| failed(e, cx)));
                if let Some(notice) =
                    meeting_apps_notice_in(i18n::locale(cx), apps, self.detection_off)
                {
                    el = el
                        .child(kit::status_line(
                            "meeting-apps-notice",
                            kit::StatusKind::Attention,
                            notice,
                            cx,
                        ))
                        .when(self.detection_off, |el| {
                            el.child(self.settings_link(
                                SettingsPage::Recording,
                                Key::SetupStepsRecordingSettings,
                                cx,
                            ))
                        });
                }
                for app in apps.clone() {
                    let waits = self.policies_waiting.contains(&app.id).then(|| {
                        kit::status_line(
                            format!("detect-waiting-{}", app.id),
                            kit::StatusKind::Attention,
                            i18n::t(Key::SettingsRecordingMeetingPolicySavedRestart, cx),
                            cx,
                        )
                    });
                    el = el
                        .child(self.detect_choices(&app, cx))
                        .children(waits)
                        .children(self.policy_errors.get(&app.id).map(|e| {
                            error_line(
                                format!("detect-error-{}", app.id),
                                e.text_in(i18n::locale(cx)),
                                cx,
                            )
                        }));
                }
            }
        }
        if self.system_settings.host_platform() == HostPlatform::Linux {
            el = el.child(self.render_linux_ocr_setup(cx));
        }
        el.into_any_element()
    }

    /// Optional local OCR model download on Linux X11 inside Setup → Meeting apps.
    fn render_linux_ocr_setup(&self, cx: &mut Context<Self>) -> Div {
        let state = self.state.read(cx);
        let catalog = state.model_catalog().read(cx);
        let downloads = state.model_downloads().read(cx);
        let DownloadModel {
            installed,
            bytes: size,
            partial_bytes: cached,
            ..
        } = DownloadModel::linux_ocr(catalog.list());
        let bytes = crate::ui::format::bytes_in(crate::i18n::locale(cx), size);
        let x11_available = broscribe_platform_native::NativePlatform::window_titles_available();
        let running = downloads.running();
        let ocr_running = downloads.is_linux_ocr() && running;
        let low_disk = self.low_disk(size, cached);
        let mut section = kit::stack()
            .items_start()
            .pt_2()
            .child(crate::ui::heading(
                "setup-linux-ocr-heading",
                i18n::t(Key::SetupStepsOcrHeading, cx),
            ))
            .child(muted(
                "setup-linux-ocr-note",
                i18n::fmt(Key::SetupStepsOcrNote, &[("bytes", &bytes)], cx),
                cx,
            ));
        if installed {
            section = section.child(kit::status_line(
                "setup-linux-ocr-state",
                kit::StatusKind::Done,
                i18n::t(Key::SettingsRecordingLinuxOcrInstalled, cx),
                cx,
            ));
        } else if !x11_available {
            section = section.child(kit::status_line(
                "setup-linux-ocr-state",
                kit::StatusKind::Attention,
                i18n::t(Key::SetupStepsOcrUnavailable, cx),
                cx,
            ));
        } else if low_disk {
            let bytes = crate::ui::format::bytes_in(
                i18n::locale(cx),
                broscribe_platform::model_disk_required(size, cached),
            );
            section = section.child(kit::status_line(
                "setup-linux-ocr-state",
                kit::StatusKind::Attention,
                i18n::fmt(Key::SetupStepsOcrDisk, &[("bytes", &bytes)], cx),
                cx,
            ));
        } else {
            section = section
                .child(
                    Button::new("setup-download-linux-ocr")
                        .label(if ocr_running {
                            i18n::t(Key::SetupStepsOcrDownloading, cx).into()
                        } else if running {
                            i18n::t(Key::SpeechWaitingDownload, cx).into()
                        } else {
                            i18n::fmt(Key::SetupStepsOcrButton, &[("bytes", &bytes)], cx)
                        })
                        .outline()
                        .disabled(self.busy || catalog.is_busy(cx))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.download_linux_ocr(cx);
                        })),
                )
                .children(self.render_download(DownloadTarget::LinuxOcr, cx));
        }
        section
    }

    /// One meeting app's detection policy (auto, ask or off) as one radio
    /// group named after the app.
    pub(in crate::views::setup) fn detect_choices(
        &self,
        app: &MeetingApp,
        cx: &mut Context<Self>,
    ) -> ChoiceGroup {
        let mut line = ChoiceGroup::new(
            kit::choice_row()
                .items_center()
                .child(div().w(gpui::rems(10.)).child(app.name.clone())),
            SharedString::from(format!("detect-{}", app.id)),
            i18n::fmt(Key::SetupStepsCall, &[("app", &app.name)], cx),
        );
        for (policy, label) in DETECT_POLICIES.into_iter().zip([
            Key::SettingsRecordingPolicyAuto,
            Key::SettingsRecordingPolicyAsk,
            Key::SetupStepsPolicyOff,
        ]) {
            let id = app.id.clone();
            line = line.option(
                choice(
                    SharedString::from(format!("detect-{}-{policy}", app.id)),
                    i18n::t(label, cx),
                    app.policy.as_deref() == Some(policy),
                    cx.listener(move |this, _: &bool, _, cx| {
                        this.set_detect_policy(id.clone(), policy, cx)
                    }),
                )
                .disabled(self.saving()),
            );
        }
        line
    }
}
