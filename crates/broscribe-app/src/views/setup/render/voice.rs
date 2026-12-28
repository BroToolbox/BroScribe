use super::*;
use crate::i18n::{self, Key};
use crate::ui::format::{language_autonym, language_name_in, seconds_in, spoken_seconds_in};

impl SetupAssistant {
    pub(in crate::views::setup) fn render_meter(&self, cx: &App) -> Option<AnyElement> {
        let c = self.capture.as_ref()?;
        let Some((level, seconds)) = c.meter() else {
            return Some(
                muted(
                    "setup-meter-opening",
                    i18n::t(Key::SetupVoiceMicOpen, cx),
                    cx,
                )
                .into_any_element(),
            );
        };
        let seconds = seconds.round() as u64;
        let limit = c.shared.limit.as_secs();
        let locale = i18n::locale(cx);
        let shown = meter_time_text(locale, c.purpose, seconds, limit, seconds_in);
        let spoken = meter_time_text(locale, c.purpose, seconds, limit, spoken_seconds_in);
        let maximum = if matches!(
            c.purpose,
            CapturePurpose::Passage | CapturePurpose::Confirmation
        ) {
            i18n::fmt_in(
                locale,
                Key::SetupVoiceMeterLimit,
                &[("limit", &spoken_seconds_in(locale, limit))],
            )
        } else {
            i18n::t(Key::SetupVoiceMeterTime, cx).into()
        };
        let clock = crate::ui::timer_line("setup-meter-time", maximum, spoken, shown)
            .text_role(TextRole::Caption)
            .text_color(cx.theme().muted_foreground);
        Some(
            kit::stack()
                .child(
                    row()
                        .when_some(level, |el, level| {
                            el.child(kit::level_meter(
                                "setup-level",
                                kit::Track::Me,
                                level.rms_dbfs(),
                                kit::MeterState::Recording,
                                cx,
                            ))
                        })
                        .child(clock),
                )
                .when(c.clipped, |el| el.child(clipping_warning(cx)))
                .into_any_element(),
        )
    }

    pub(in crate::views::setup) fn render_device_picker(
        &self,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        match &self.helper {
            Some(Ok(HelperRoute::Stopped)) => {
                return row()
                    .child(muted(
                        "setup-helper-stopped",
                        i18n::t(Key::AgentStatusStopped, cx),
                        cx,
                    ))
                    .child(kit::focus_target(
                        Button::new("setup-start-helper")
                            .label(i18n::t(Key::AgentRecoveryStart, cx))
                            .on_click(
                                cx.listener(|this, _: &ClickEvent, _, cx| this.start_helper(cx)),
                            ),
                    ))
                    .children(self.agent_start_error.as_ref().map(|e| {
                        error_line("setup-agent-start-error", e.text_in(i18n::locale(cx)), cx)
                    }))
                    .into_any_element();
            }
            Some(Ok(HelperRoute::Running)) => {
                return muted(
                    "setup-helper-default-mic",
                    i18n::t(Key::SetupVoiceMicDefault, cx),
                    cx,
                )
                .into_any_element();
            }
            Some(Err(e)) => {
                return crate::ui::kit::retry_line(
                    "setup-helper-error",
                    e.text_in(i18n::locale(cx)),
                    cx,
                    |this, _, cx| this.retry_device_list(cx),
                )
                .into_any_element();
            }
            _ => {}
        }
        match &self.devices {
            None => crate::ui::kit::status_line(
                "setup-mic-loading",
                crate::ui::kit::StatusKind::Pending,
                i18n::t(Key::SettingsRecordingMicLoading, cx),
                cx,
            )
            .into_any_element(),
            Some(Err(e)) => crate::ui::kit::retry_line(
                "setup-mic-error",
                e.failure_in(i18n::locale(cx), Key::FeedbackSettingsListMics),
                cx,
                |this, _, cx| this.retry_device_list(cx),
            )
            .into_any_element(),
            Some(Ok(devices)) if devices.is_empty() => crate::ui::kit::retry_line(
                "setup-mic-error",
                i18n::t(Key::SetupVoiceMicMissing, cx),
                cx,
                |this, _, cx| this.retry_device_list(cx),
            )
            .into_any_element(),
            Some(Ok(devices)) => self.mic_choices(devices, cx).into_any_element(),
        }
    }

    /// The microphone the picker shows: the chosen one, else the default of
    /// the moment.
    pub(in crate::views::setup) fn shown_mic(&self, devices: &[AudioDevice]) -> String {
        self.device
            .as_ref()
            .or_else(|| devices.iter().find(|d| d.is_default).map(|d| &d.id))
            .cloned()
            .unwrap_or_default()
    }

    fn mic_choices(&self, devices: &[AudioDevice], cx: &Context<Self>) -> impl IntoElement {
        let options = devices
            .iter()
            .map(|device| {
                crate::ui::select::OptionItem::new(device.id.clone(), device.name.clone())
                    .inline_detail(crate::ui::format::mic_channels_in(
                        i18n::locale(cx),
                        device.input_channels,
                    ))
            })
            .collect();
        crate::ui::kit::field(
            "setup-microphone-label",
            i18n::t(Key::SettingsRecordingMicTitle, cx),
            None,
            |label| {
                crate::ui::select::Picker::new(
                    "setup-mic",
                    label,
                    options,
                    self.shown_mic(devices),
                    cx,
                    |this, id, _, cx| {
                        this.device = Some(id.to_owned());
                        cx.notify();
                    },
                )
                .disabled(self.capture.is_some())
            },
            cx,
        )
    }

    /// The voice sample's reading language as one radio group: the loaded
    /// passage's language is selected.
    pub(in crate::views::setup) fn voice_language_choices(
        &self,
        cx: &mut Context<Self>,
    ) -> ChoiceGroup {
        let mut languages = ChoiceGroup::new(
            kit::choice_row().min_w_0(),
            "voice-language",
            i18n::t(Key::SetupVoiceLanguage, cx),
        );
        let active_language = self
            .passage
            .as_ref()
            .and_then(|p| p.as_ref().ok())
            .map(|p| p.lang.as_str());
        for lang in VOICE_LANGUAGES {
            let label = language_autonym(lang);
            languages = languages.option(
                choice(
                    SharedString::from(format!("voice-language-{lang}")),
                    label,
                    active_language == Some(lang),
                    cx.listener(move |this, _: &bool, _, cx| {
                        this.choose_passage_language(lang, cx);
                    }),
                )
                .disabled(!self.can_change_passage_language(cx)),
            );
        }
        languages
    }

    fn voice_has_result(&self) -> bool {
        matches!(
            self.voice_outcome,
            Some(VoiceOutcome::Enrolled { .. } | VoiceOutcome::CompletedBeforeCancel)
        )
    }

    fn voice_start_action(&self, cx: &App) -> StepAction {
        let disabled = if !self.models_ready(CapturePurpose::Passage, cx) {
            Some(i18n::t(Key::SetupVoiceDownloadModels, cx))
        } else if !matches!(self.passage, Some(Ok(_))) {
            Some(i18n::t(Key::SetupVoiceWaitPassage, cx))
        } else if self.capture.is_some() {
            Some(i18n::t(Key::SetupVoiceMicBusy, cx))
        } else {
            self.advancing
                .then_some(i18n::t(Key::SetupVoiceSavingProgress, cx))
        };
        StepAction {
            id: "voice-record",
            label: if self.voice_saved == Some(true) || self.voice_has_result() {
                i18n::t(Key::SetupVoiceRecordAgain, cx)
            } else {
                i18n::t(Key::FeedbackAgentStartReading, cx)
            },
            disabled,
            run: Self::start_reading,
        }
    }

    fn opening_microphone(&self, cx: &App) -> Option<&'static str> {
        self.capture
            .as_ref()
            .filter(|c| !c.running)
            .map(|_| i18n::t(Key::SetupVoiceMicOpen, cx))
    }

    pub(super) fn voice_step_action(&self, cx: &App) -> Option<StepAction> {
        let action = match self.voice_stage() {
            VoiceStage::Recording(_) => StepAction {
                id: "voice-stop",
                label: i18n::t(Key::SetupVoiceDoneReading, cx),
                disabled: self.opening_microphone(cx),
                run: Self::stop_capture,
            },
            VoiceStage::Phrase
                if self.confirmation_clip.is_some()
                    && !matches!(self.voice_outcome, Some(VoiceOutcome::Unconfirmed(_))) =>
            {
                StepAction {
                    id: "voice-submit",
                    label: i18n::t(Key::SetupVoiceSubmit, cx),
                    disabled: None,
                    run: |this, cx| {
                        let confirmation = this.confirmation_clip.take();
                        this.submit_recordings(confirmation, cx);
                    },
                }
            }
            VoiceStage::Phrase => {
                let retry = matches!(self.voice_outcome, Some(VoiceOutcome::Unconfirmed(_)));
                let (id, label) = if retry {
                    (
                        "voice-retry-confirm",
                        i18n::t(Key::SetupVoiceReadConfirmationAgain, cx),
                    )
                } else {
                    (
                        "voice-confirm",
                        i18n::t(Key::SetupVoiceRecordConfirmation, cx),
                    )
                };
                StepAction {
                    id,
                    label,
                    disabled: (!self.models_ready(CapturePurpose::Passage, cx))
                        .then_some(i18n::t(Key::SetupVoiceDownloadModels, cx)),
                    run: Self::record_phrase,
                }
            }
            VoiceStage::Start if !self.voice_has_result() => self.voice_start_action(cx),
            _ => return None,
        };
        Some(action)
    }

    fn try_has_result(&self) -> bool {
        matches!(&self.try_state, TryState::Done(Ok(result)) if !result.text.trim().is_empty())
    }

    fn try_start_action(&self, cx: &App) -> StepAction {
        StepAction {
            id: "try-record",
            label: i18n::t(Key::SetupVoiceStartTest, cx),
            disabled: (!self.models_ready(CapturePurpose::TryIt, cx))
                .then_some(i18n::t(Key::SetupVoiceDownloadModels, cx)),
            run: Self::start_try_recording,
        }
    }

    pub(super) fn try_step_action(&self, cx: &App) -> Option<StepAction> {
        if self
            .capture
            .as_ref()
            .is_some_and(|capture| capture.purpose == CapturePurpose::TryIt)
        {
            Some(StepAction {
                id: "try-stop",
                label: i18n::t(Key::ReviewStop, cx),
                disabled: self.opening_microphone(cx),
                run: Self::stop_capture,
            })
        } else if self.try_state != TryState::Running && !self.try_has_result() {
            Some(self.try_start_action(cx))
        } else {
            None
        }
    }

    pub(in crate::views::setup) fn render_voice(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let stage = self.voice_stage();
        let meter = self.render_meter(cx);
        let languages = self.voice_language_choices(cx);
        let mut el = div()
            .w_full()
            .flex()
            .flex_col()
            .gap_2()
            .child(text_line(
                "setup-intro",
                Role::Label,
                i18n::t(Key::SetupVoiceIntro, cx),
            ))
            .child(muted(
                "voice-alternative",
                i18n::t(Key::SetupVoiceAlternative, cx),
                cx,
            ))
            .children(self.model_wait(CapturePurpose::Passage, cx))
            .child(self.render_voice_identity(cx))
            .child(self.render_device_picker(cx))
            .child(
                text_line(
                    "setup-voice-language-label",
                    Role::Label,
                    i18n::t(Key::SetupVoiceLanguage, cx),
                )
                .text_role(TextRole::Label),
            )
            .child(languages)
            .child(muted(
                "voice-language-note",
                i18n::t(Key::SetupVoiceLanguageNote, cx),
                cx,
            ));
        let mut passage = None;
        match &self.passage {
            None => {
                el = el.child(crate::ui::kit::status_line(
                    "passage-state",
                    crate::ui::kit::StatusKind::Pending,
                    i18n::t(Key::SetupVoiceLoading, cx),
                    cx,
                ))
            }
            Some(Err(e)) => {
                el = el.child(crate::ui::kit::retry_line(
                    "passage-state",
                    failure_text(
                        i18n::t(Key::FeedbackAgentLoadPassage, cx),
                        &sentence(&e.user_text_in(i18n::locale(cx))),
                        "",
                    ),
                    cx,
                    |this, _, cx| this.load_passage(cx),
                ))
            }
            Some(Ok(p)) => {
                let phrase = stage.shows_phrase();
                let language = language_name_in(i18n::locale(cx), &p.lang);
                let (label, instruction, text, aria) = if phrase {
                    (
                        i18n::t(Key::SetupVoiceConfirmationLabel, cx),
                        phrase_instruction(i18n::locale(cx)),
                        p.confirmation.clone(),
                        i18n::fmt(
                            Key::SetupConfirmationReading,
                            &[("language", &language)],
                            cx,
                        ),
                    )
                } else {
                    (
                        i18n::t(Key::SetupVoiceFirstLabel, cx),
                        i18n::t(Key::SetupVoiceFirstInstruction, cx).to_owned(),
                        p.text.clone(),
                        i18n::fmt(Key::SetupPassage, &[("language", &language)], cx),
                    )
                };
                el = el
                    .child(
                        text_line("passage-label", Role::Label, label)
                            .font_weight(FontWeight::SEMIBOLD),
                    )
                    .child(muted("passage-instruction", instruction, cx));
                passage = Some(
                    kit::inset_box("passage", cx)
                        .role(Role::Article)
                        .aria_label(aria)
                        .max_w(gpui::rems(36.))
                        .text_role(TextRole::Reading)
                        .child(text_line("passage-text", Role::Label, text)),
                );
            }
        }
        let mut buttons = row().flex_wrap();
        match stage {
            VoiceStage::Recording(_) => {
                buttons = buttons.child(kit::focus_target(
                    Button::new("voice-cancel-capture")
                        .outline()
                        .label(i18n::t(Key::CommonCancel, cx))
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.discard_recordings(cx);
                            this.cancel_capture(cx);
                            cx.notify();
                        })),
                ));
            }
            VoiceStage::Processing => {
                buttons = buttons
                    .child(kit::status_line(
                        "voice-processing",
                        kit::StatusKind::Pending,
                        i18n::t(Key::SetupVoiceAnalysing, cx),
                        cx,
                    ))
                    .child(kit::focus_target(
                        Button::new("voice-cancel")
                            .label(i18n::t(Key::CommonCancel, cx))
                            .on_click(
                                cx.listener(|this, _: &ClickEvent, _, cx| this.cancel_voice(cx)),
                            ),
                    ));
            }
            VoiceStage::Checking => {
                buttons = buttons
                    .child(kit::status_line(
                        "voice-checking",
                        kit::StatusKind::Pending,
                        i18n::t(Key::SetupVoiceChecking, cx),
                        cx,
                    ))
                    .child(kit::focus_target(
                        Button::new("voice-check-cancel")
                            .label(i18n::t(Key::CommonCancel, cx))
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                this.discard_recordings(cx);
                                this.sync_passage_language_from_config(cx);
                                cx.notify();
                            })),
                    ))
                    .child(kit::focus_target(
                        Button::new("voice-check-restart")
                            .disabled(
                                !self.models_ready(CapturePurpose::Passage, cx)
                                    || !matches!(self.passage, Some(Ok(_))),
                            )
                            .label(i18n::t(Key::SetupVoiceRerecord, cx))
                            .on_click(
                                cx.listener(|this, _: &ClickEvent, _, cx| this.start_reading(cx)),
                            ),
                    ));
            }
            VoiceStage::Phrase
                if matches!(self.voice_outcome, Some(VoiceOutcome::Unconfirmed(_))) =>
            {
                // Inconclusive phrase check: recording 1 is held and nothing
                // is saved until one of these explicit choices.
                buttons = buttons
                    .child(kit::focus_target(
                        kit::design_button(
                            "voice-save-unconfirmed",
                            i18n::t(Key::SetupVoiceSaveFirst, cx),
                            kit::ActionStyle::default(),
                            cx,
                            |this, _, cx| this.submit_recordings(None, cx),
                        )
                        .tab_stop(true),
                    ))
                    .child(kit::focus_target(
                        kit::design_button(
                            "voice-discard-unconfirmed",
                            i18n::t(Key::SetupVoiceDiscard, cx),
                            kit::ActionStyle {
                                disabled_reason: (!self.models_ready(CapturePurpose::Passage, cx))
                                    .then(|| i18n::t(Key::SetupVoiceDownloadModels, cx).into()),
                                ..Default::default()
                            },
                            cx,
                            |this, _, cx| this.discard_and_read_again(cx),
                        )
                        .tab_stop(true),
                    ));
            }
            VoiceStage::Phrase => {
                if self.confirmation_clip.is_none() {
                    buttons = buttons.child(kit::focus_target(
                        kit::design_button(
                            "voice-skip-confirm",
                            i18n::t(Key::SetupVoiceSkip, cx),
                            kit::ActionStyle::default(),
                            cx,
                            |this, _, cx| this.submit_recordings(None, cx),
                        )
                        .tab_stop(true),
                    ));
                }
                buttons = buttons.child(kit::focus_target(
                    Button::new("voice-restart")
                        .disabled(!self.models_ready(CapturePurpose::Passage, cx))
                        .label(i18n::t(Key::SetupVoiceReadAgain, cx))
                        .on_click(
                            cx.listener(|this, _: &ClickEvent, _, cx| this.start_reading(cx)),
                        ),
                ));
            }
            VoiceStage::Start if self.voice_has_result() => {
                buttons = buttons.child(self.voice_start_action(cx).button(false, cx));
            }
            VoiceStage::Start => {}
        }
        el = el
            .child(buttons.id("voice-reading-actions"))
            .children(meter)
            .when(
                !matches!(stage, VoiceStage::Start)
                    || self.reading_feedback.is_some()
                    || self.voice_has_result(),
                |el| el.children(channel_line(self.passage_input.channel, cx)),
            )
            .children(
                self.capture_error
                    .as_ref()
                    .map(|e| error_line("voice-capture-error", e.text_in(i18n::locale(cx)), cx)),
            );
        if let Some((number, count)) = self.confirmation_mix
            && (self.capture_error == Some(Outcome::Invalid(Key::SetupMicInputChanged))
                || self.confirmation_clip.is_some()
                || self.voice_job.is_some()
                || self.voice_has_result()
                || matches!(self.voice_outcome, Some(VoiceOutcome::Unconfirmed(_))))
        {
            el = el.child(kit::status_line(
                "voice-confirmation-mix",
                kit::StatusKind::Attention,
                i18n::fmt(
                    Key::SetupConfirmationMix,
                    &[
                        ("number", &number.to_string()),
                        ("count", &count.to_string()),
                    ],
                    cx,
                ),
                cx,
            ));
        }
        if let Some(feedback) = &self.reading_feedback
            && matches!(stage, VoiceStage::Start | VoiceStage::Phrase)
        {
            for (i, (error, line)) in reading_feedback_lines(i18n::locale(cx), feedback)
                .into_iter()
                .enumerate()
            {
                el = el.child(if error {
                    error_line(("voice-feedback", i), line, cx)
                } else {
                    crate::ui::kit::status_line(
                        ("voice-feedback", i),
                        crate::ui::kit::StatusKind::Attention,
                        line,
                        cx,
                    )
                });
            }
        }
        match &self.voice_outcome {
            Some(VoiceOutcome::Enrolled {
                kept,
                warnings,
                confirmation,
                ..
            }) => {
                el = el
                    .child(kit::status_line(
                        "voice-outcome",
                        kit::StatusKind::Done,
                        i18n::t(Key::SetupVoiceSaved, cx),
                        cx,
                    ))
                    .when(*kept, |el| {
                        el.child(muted("voice-kept", i18n::t(Key::SetupVoiceKept, cx), cx))
                            .child(self.settings_link(
                                SettingsPage::SpeechAndVoices,
                                Key::SetupFrameOpenVoices,
                                cx,
                            ))
                    })
                    .child(muted(
                        "voice-confirmation",
                        enrolled_confirmation_line(i18n::locale(cx), confirmation.as_ref()),
                        cx,
                    ));
                if let Some((visual, spoken)) = confirmation
                    .as_ref()
                    .and_then(|c| c.details(i18n::locale(cx)))
                {
                    el = el
                        .child(kit::disclosure(
                            "voice-details",
                            i18n::t(Key::FeedbackImportDetails, cx),
                            self.voice_details,
                            cx,
                            |this, _, cx| {
                                this.voice_details = !this.voice_details;
                                cx.notify();
                            },
                        ))
                        .when(self.voice_details, |el| {
                            el.child(muted("voice-comparison", visual, cx).aria_label(spoken))
                        });
                }
                for (i, w) in warnings.iter().enumerate() {
                    el = el.child(crate::ui::kit::status_line(
                        ("voice-warning", i),
                        crate::ui::kit::StatusKind::Attention,
                        warning_text(i18n::locale(cx), w),
                        cx,
                    ));
                }
            }
            Some(VoiceOutcome::Unconfirmed(u)) => {
                for (i, (error, line)) in unconfirmed_lines(i18n::locale(cx), u)
                    .into_iter()
                    .enumerate()
                {
                    el = el.child(kit::status_line(
                        ("voice-unconfirmed", i),
                        if error {
                            kit::StatusKind::Failed
                        } else {
                            kit::StatusKind::Attention
                        },
                        line,
                        cx,
                    ));
                }
                if let ConfirmationIssue::BelowThreshold(comparison) = &u.issue
                    && let Some((visual, spoken)) = comparison.details(i18n::locale(cx))
                {
                    el = el.child(muted("voice-comparison", visual, cx).aria_label(spoken));
                }
            }
            Some(VoiceOutcome::Cancelled) => {
                el = el.child(kit::status_line(
                    "voice-outcome",
                    kit::StatusKind::Attention,
                    i18n::t(Key::SetupCanceled, cx),
                    cx,
                ));
            }
            Some(VoiceOutcome::CompletedBeforeCancel) => {
                el = el.child(kit::status_line(
                    "voice-outcome",
                    kit::StatusKind::Done,
                    i18n::t(Key::SetupVoiceAlreadySaved, cx),
                    cx,
                ));
            }
            Some(VoiceOutcome::Incomplete) => {
                el = el.child(error_line(
                    "voice-outcome",
                    failure_text(
                        i18n::t(Key::FeedbackAgentSaveVoice, cx),
                        i18n::t(Key::SetupVoiceIncomplete, cx),
                        "",
                    ),
                    cx,
                ));
            }
            Some(VoiceOutcome::Failed(key, cause)) => {
                el = el.child(error_line(
                    "voice-outcome",
                    cause.failure_in(i18n::locale(cx), *key),
                    cx,
                ));
            }
            None => {}
        }
        el.children(passage).into_any_element()
    }

    fn render_voice_identity(&self, cx: &Context<Self>) -> Div {
        let locked = self.advancing || self.me_refreshing || self.voice_job.is_some();
        let name_error = match &self.identity_error {
            Some(IdentityError::Name(error)) => Some(error),
            _ => None,
        };
        let email_error = match &self.identity_error {
            Some(IdentityError::Email(error)) => Some(error),
            _ => None,
        };
        kit::stack()
            .gap_1()
            .child(
                kit::field(
                    "voice-name-label",
                    i18n::t(Key::SetupVoiceName, cx),
                    Some((
                        "voice-name-help".into(),
                        i18n::t(Key::SetupVoiceNameHelp, cx).into(),
                    )),
                    |label| {
                        div()
                            .w_full()
                            .max_w(gpui::rems(20.))
                            .child(Input::new(&self.name).aria_label(label).disabled(locked))
                    },
                    cx,
                )
                .children(name_error.map(|e| error_line("voice-name-error", e.clone(), cx))),
            )
            .child(
                kit::field(
                    "voice-emails-label",
                    i18n::t(Key::SetupVoiceEmails, cx),
                    Some((
                        "voice-emails-help".into(),
                        i18n::t(Key::SetupVoiceEmailsHelp, cx).into(),
                    )),
                    |label| {
                        div()
                            .w_full()
                            .max_w(gpui::rems(28.))
                            .child(Input::new(&self.emails).aria_label(label).disabled(locked))
                    },
                    cx,
                )
                .children(email_error.map(|e| error_line("voice-emails-error", e.clone(), cx))),
            )
            .children(
                self.identity_save_error
                    .as_ref()
                    .map(|e| error_line("voice-identity-save", e.text_in(i18n::locale(cx)), cx)),
            )
    }

    pub(in crate::views::setup) fn render_try(&mut self, cx: &mut Context<Self>) -> AnyElement {
        use kit::StatusKind::{Attention, Done, Pending};
        let recording = self
            .capture
            .as_ref()
            .is_some_and(|capture| capture.purpose == CapturePurpose::TryIt);
        let running = self.try_state == TryState::Running;
        let mut el = kit::stack()
            .w_full()
            .child(text_line(
                "try-intro",
                Role::Label,
                i18n::t(Key::SetupVoiceTestIntro, cx),
            ))
            .when(
                !recording
                    && !running
                    && !matches!(self.try_state, TryState::Done(Ok(_)))
                    && self.voice_saved == Some(false),
                |el| {
                    el.child(self.try_voice_status(
                        "try-no-voice",
                        i18n::t(Key::SetupVoiceTestNoVoice, cx),
                        cx,
                    ))
                },
            )
            .children(self.model_wait(CapturePurpose::TryIt, cx))
            .child(self.render_device_picker(cx))
            .child(
                crate::ui::kit::Checkbox::new("try-save")
                    .label(i18n::t(Key::SetupVoiceTestKeep, cx))
                    .checked(self.save_try_as_meeting)
                    .disabled(recording || running)
                    .on_change(cx.listener(|this, checked, _, cx| {
                        this.save_try_as_meeting = *checked;
                        cx.notify();
                    })),
            );
        if recording {
            el = el
                .child(
                    row().child(kit::focus_target(
                        Button::new("try-cancel")
                            .outline()
                            .label(i18n::t(Key::CommonCancel, cx))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.cancel_capture(cx);
                                this.try_state = TryState::Cancelled;
                                cx.notify();
                            })),
                    )),
                )
                .children(self.render_meter(cx));
        } else if self.try_has_result() && !running {
            el = el.child(self.try_start_action(cx).button(false, cx));
        }
        el = el
            .when(
                !matches!(self.try_state, TryState::Idle | TryState::Cancelled),
                |el| el.children(channel_line(self.try_channel, cx)),
            )
            .children(
                self.capture_error
                    .as_ref()
                    .map(|e| error_line("try-capture-error", e.text_in(i18n::locale(cx)), cx)),
            );
        match &self.try_state {
            TryState::Idle => {}
            TryState::Running => {
                let can_cancel = self.try_job.is_some();
                el = el.child(
                    row()
                        .child(kit::status_line(
                            "try-result",
                            Pending,
                            if can_cancel {
                                i18n::t(Key::SetupVoiceTestTranscribing, cx)
                            } else {
                                i18n::t(Key::SetupVoiceTestCancelling, cx)
                            },
                            cx,
                        ))
                        .when(can_cancel, |el| {
                            el.child(kit::focus_target(
                                Button::new("try-transcribe-cancel")
                                    .outline()
                                    .label(i18n::t(Key::CommonCancel, cx))
                                    .tab_stop(true)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.stop_try_transcription(cx)
                                    })),
                            ))
                        }),
                );
            }
            TryState::Cancelled => {
                el = el.child(kit::status_line(
                    "try-result",
                    Attention,
                    i18n::t(Key::SetupCanceled, cx),
                    cx,
                ));
            }
            TryState::Done(Ok(result)) => {
                el = if result.saved_before_cancel {
                    el
                } else if result.text.trim().is_empty() {
                    el.child(kit::status_line(
                        "try-result",
                        Attention,
                        i18n::t(Key::SetupVoiceTestNoSpeech, cx),
                        cx,
                    ))
                } else {
                    let status = if result.me == TryMe::Named {
                        kit::status_line(
                            "try-result",
                            Done,
                            i18n::t(Key::SetupVoiceTestRecognised, cx),
                            cx,
                        )
                        .into_any_element()
                    } else {
                        self.try_voice_status(
                            "try-result",
                            i18n::t(Key::SetupVoiceTestUnrecognised, cx),
                            cx,
                        )
                        .into_any_element()
                    };
                    el.child(status).child(transcript_box(
                        "try-transcript",
                        i18n::t(Key::ShortcutsGroupTranscript, cx),
                        &result.text,
                        cx,
                    ))
                };
                if let Some(id) = result.meeting.clone() {
                    el = el.child(
                        row()
                            .child(kit::status_line(
                                "try-saved",
                                Done,
                                if result.saved_before_cancel {
                                    i18n::t(Key::SetupVoiceTestAlreadySaved, cx)
                                } else {
                                    i18n::t(Key::SetupVoiceTestSaved, cx)
                                },
                                cx,
                            ))
                            .child(kit::focus_target(
                                Button::new("try-open-meeting")
                                    .outline()
                                    .label(i18n::t(Key::ActionsOpenMeeting, cx))
                                    .tab_stop(true)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let route = Route::Meeting { id: id.clone() };
                                        if !crate::ui::settings_window::navigate_route(
                                            route.clone(),
                                            cx,
                                        ) {
                                            this.state.update(cx, |state, cx| {
                                                state.navigate(route, cx);
                                                cx.emit(AppEvent::OpenMainWindow);
                                            });
                                        }
                                    })),
                            )),
                    );
                }
            }
            TryState::Unverified => {
                el = el.child(kit::retry_line(
                    "try-result",
                    i18n::t(Key::SetupTryUnverified, cx),
                    cx,
                    |this, _, cx| this.start_try_recording(cx),
                ));
            }
            TryState::Done(Err(e)) => {
                el = el.child(kit::retry_line(
                    "try-result",
                    try_failure_in(i18n::locale(cx), &sentence(&e.text_in(i18n::locale(cx)))),
                    cx,
                    |this, _, cx| this.start_try_recording(cx),
                ));
            }
        }
        el.into_any_element()
    }

    fn try_voice_status(&self, id: &'static str, text: &'static str, cx: &Context<Self>) -> Div {
        row()
            .child(kit::status_line(id, kit::StatusKind::Attention, text, cx))
            .child(kit::focus_target(self.step_link(
                Step::Voice,
                Key::SetupFrameGoVoice,
                cx,
            )))
    }
}
