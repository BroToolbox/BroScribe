use super::*;

impl SetupAssistant {
    /// Live Me and Others meters while the helper's check runs: what the
    /// microphone hears and the test sound it plays.
    fn render_audio_check_meters(&self, cx: &App) -> AnyElement {
        let meters = self.audio_check_meters;
        let Some(me) = meters.me else {
            return muted(
                "audio-check-waiting",
                "Waiting for the microphone level…",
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
            Some("The audio check needs BroScribe Agent. Install it in Recording access.")
        } else {
            (self.audio_checking || self.model_action_busy(cx))
                .then_some("The current setup action is still running.")
        };
        StepAction {
            id: "setup-audio-check",
            label: if self.audio_checking {
                "Playing the test sound…"
            } else {
                "Run the audio check"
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
            "Use the speakers or headphones you have in meetings. BroScribe plays a short \
                 synthetic test sound and measures how much of it your microphone picks up, so \
                 it can remove the other side's voices from your track. Nothing is kept.",
        ));
        el = el.child(match &self.helper {
            Some(Ok(HelperRoute::Native)) => muted(
                "audio-check-native",
                "The audio check needs BroScribe Agent.",
                cx,
            )
            .into_any_element(),
            _ => self.render_device_picker(cx),
        });
        el = el
            .when(!checking && !helper_ready, |el| {
                el.child(kit::focus_target(self.step_link(
                    Step::Permissions,
                    "Go to Recording access",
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
                    "Playing the test sound…",
                    cx,
                ))
                .child(self.render_audio_check_meters(cx));
        }
        match &self.audio_check {
            None => {}
            Some(Err(e)) => el = el.child(error_line("audio-check-result", e.clone(), cx)),
            Some(Ok(result)) => {
                let output = match &result.output.output_data_source {
                    Some(source) => format!("{} ({source})", result.output.name),
                    None => result.output.name.clone(),
                };
                let headline = result.setup.as_ref().map_or_else(
                    || "Check complete".to_owned(),
                    |setup| format!("Check complete · Detected setup: {}", setup_label(setup)),
                );
                el = el.child(kit::status_line(
                    "audio-check-result",
                    kit::StatusKind::Done,
                    headline,
                    cx,
                ));
                if result.bluetooth_call_profile {
                    el = el.child(crate::ui::kit::status_line(
                        "audio-check-bluetooth",
                        crate::ui::kit::StatusKind::Attention,
                        "Bluetooth call mode is active: audio quality is reduced. Use the \
                         headset's media mode or another microphone if you can.",
                        cx,
                    ));
                }
                if !result.measured() {
                    el = el.child(crate::ui::kit::status_line(
                        "audio-check-unmeasured",
                        crate::ui::kit::StatusKind::Attention,
                        "Check completed, but the echo path was not measurable. Headphones or \
                         built-in echo cancellation can prevent measurement; an inaudible test \
                         sound or muted microphone can also do this. Continue completes this \
                         step without saving calibration or changing echo handling.",
                        cx,
                    ));
                } else {
                    el = el
                        .child(self.echo_choices(&result.recommendation, cx))
                        .child(muted(
                            "audio-check-continue-note",
                            format!(
                                "Continue saves this choice for {} with {output}.",
                                result.input.name
                            ),
                            cx,
                        ));
                }
                el = el
                    .child(kit::disclosure(
                        "audio-check-measurements",
                        "Measurements",
                        self.measurements_open,
                        cx,
                        |this, _, cx| {
                            this.measurements_open = !this.measurements_open;
                            cx.notify();
                        },
                    ))
                    .when(self.measurements_open, |el| {
                        el.child(muted(
                            "audio-check-devices",
                            format!("Microphone: {} · Output: {output}", result.input.name),
                            cx,
                        ))
                        .child(muted(
                            "audio-check-delay",
                            audio_check_measurements(result),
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
                "How to handle echo",
            )),
            "echo-handling",
            "How to handle echo",
        );
        for (id, label, description) in ECHO_HANDLINGS {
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
                format!("{label}, recommended, {description}")
            } else {
                format!("{label}, {description}")
            })
            .details(muted(format!("echo-description-{id}"), description, cx));
            choices = choices.option(if recommended {
                option.trailing(kit::badge(kit::BadgeTone::Neutral, "Recommended", cx))
            } else {
                option
            });
        }
        choices
    }

    pub(in crate::views::setup) fn render_summaries(&mut self) -> AnyElement {
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(text_line(
                "setup-intro",
                Role::Label,
                "Summaries, decisions and action items are written by an AI provider you turn on. \
                 BroScribe sends it the meeting transcript only. Audio and voice data stay on this computer. \
                 Every provider is off until you turn it on and agree to its terms.",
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
            "BroScribe notices when a supported meeting app starts a call. Choose what happens for each app.",
        ));
        match &self.meeting_apps {
            None => {
                el = el.child(crate::ui::kit::status_line(
                    "meeting-apps-state",
                    crate::ui::kit::StatusKind::Pending,
                    "Reading meeting apps…",
                    cx,
                ))
            }
            Some(Err(e)) => {
                el = el.child(crate::ui::kit::retry_line(
                    "meeting-apps-state",
                    failure_text("Couldn't load the meeting apps.", &sentence(e), ""),
                    cx,
                    |this, _, cx| {
                        this.meeting_apps = None;
                        this.load_meeting_apps(cx);
                        cx.notify();
                    },
                ))
            }
            Some(Ok(apps)) => {
                if let Some(notice) = meeting_apps_notice(apps, self.detection_off) {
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
                                "Recording settings",
                                cx,
                            ))
                        });
                }
                for app in apps.clone() {
                    el = el.child(self.detect_choices(&app, cx)).children(
                        self.policy_errors
                            .get(&app.id)
                            .map(|e| error_line(format!("detect-error-{}", app.id), e.clone(), cx)),
                    );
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
        use broscribe_platform::visual::{LINUX_OCR_MODEL_BYTES, LINUX_OCR_MODEL_ID};
        let state = self.state.read(cx);
        let catalog = state.model_catalog().read(cx);
        let downloads = state.model_downloads().read(cx);
        let row = catalog
            .list()
            .rows
            .iter()
            .find(|r| r.id == LINUX_OCR_MODEL_ID);
        let installed = row.is_some_and(ModelRow::installed);
        let size = row.map_or(LINUX_OCR_MODEL_BYTES, |r| r.bytes);
        let bytes = crate::ui::format::bytes_in(crate::i18n::locale(cx), size);
        let x11_available = broscribe_platform_native::NativePlatform::window_titles_available();
        let running = downloads.running();
        let ocr_running = downloads.is_linux_ocr() && running;
        let low_disk = self.low_disk(size);
        let mut section = kit::stack()
            .items_start()
            .pt_2()
            .child(crate::ui::heading(
                "setup-linux-ocr-heading",
                "Tile nameplate OCR (optional)",
            ))
            .child(muted(
                "setup-linux-ocr-note",
                format!(
                    "On composited Linux X11, BroScribe can read unnamed meeting tiles locally in memory ({bytes}, CC-BY-SA-4.0). Wayland uses Accessibility only."
                ),
                cx,
            ));
        if installed {
            section = section.child(kit::status_line(
                "setup-linux-ocr-state",
                kit::StatusKind::Done,
                "Linux tile OCR model installed",
                cx,
            ));
        } else if !x11_available {
            section = section.child(kit::status_line(
                "setup-linux-ocr-state",
                kit::StatusKind::Attention,
                "Unavailable on Wayland or headless sessions (Accessibility only).",
                cx,
            ));
        } else if low_disk {
            section = section.child(kit::status_line(
                "setup-linux-ocr-state",
                kit::StatusKind::Attention,
                format!("Not enough free disk space to download the OCR model ({bytes})."),
                cx,
            ));
        } else {
            section = section
                .child(
                    Button::new("setup-download-linux-ocr")
                        .label(if ocr_running {
                            "Downloading OCR model…".into()
                        } else if running {
                            "Waiting for current download…".into()
                        } else {
                            format!("Download OCR model ({bytes})")
                        })
                        .outline()
                        .disabled(self.busy || running || catalog.has_action_in_flight())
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
            format!("When {} starts a call", app.name),
        );
        for (policy, label) in
            DETECT_POLICIES
                .into_iter()
                .zip(["Record automatically", "Ask first", "Don't record"])
        {
            let id = app.id.clone();
            line = line.option(
                choice(
                    SharedString::from(format!("detect-{}-{policy}", app.id)),
                    label,
                    app.policy.as_deref() == Some(policy),
                    cx.listener(move |this, _: &bool, _, cx| {
                        this.set_detect_policy(id.clone(), policy, cx)
                    }),
                )
                .disabled(self.busy),
            );
        }
        line
    }
}
