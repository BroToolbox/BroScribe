use super::*;
use crate::i18n::{self, Key};
use crate::ui::format::{language_autonym, language_name_in};

impl SetupAssistant {
    pub(in crate::views::setup) fn render_meter(&self, cx: &App) -> Option<AnyElement> {
        let c = self.capture.as_ref()?;
        let Some((level, seconds)) = c.meter() else {
            return Some(
                muted("setup-meter-opening", "Opening the microphone…", cx).into_any_element(),
            );
        };
        let seconds = seconds.round() as u64;
        let limit = c.shared.limit.as_secs();
        let shown = meter_time_text(c.purpose, seconds, limit, crate::ui::format::seconds);
        let spoken = meter_time_text(c.purpose, seconds, limit, crate::ui::format::spoken_seconds);
        let maximum = if matches!(
            c.purpose,
            CapturePurpose::Passage | CapturePurpose::Confirmation
        ) {
            format!(
                "Recording time, maximum {}",
                crate::ui::format::spoken_seconds(limit)
            )
        } else {
            "Recording time".into()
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
                    .children(
                        self.agent_start_error
                            .as_ref()
                            .map(|e| error_line("setup-agent-start-error", e.clone(), cx)),
                    )
                    .into_any_element();
            }
            Some(Ok(HelperRoute::Running)) => {
                return muted(
                    "setup-helper-default-mic",
                    "BroScribe records with your default microphone.",
                    cx,
                )
                .into_any_element();
            }
            Some(Err(e)) => {
                return crate::ui::kit::retry_line(
                    "setup-helper-error",
                    e.clone(),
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
                "Looking for microphones…",
                cx,
            )
            .into_any_element(),
            Some(Err(e)) => crate::ui::kit::retry_line(
                "setup-mic-error",
                failure_text(i18n::t(Key::FeedbackSettingsListMics, cx), &sentence(e), ""),
                cx,
                |this, _, cx| this.retry_device_list(cx),
            )
            .into_any_element(),
            Some(Ok(devices)) if devices.is_empty() => crate::ui::kit::retry_line(
                "setup-mic-error",
                "No microphone found.",
                cx,
                |this, _, cx| this.retry_device_list(cx),
            )
            .into_any_element(),
            Some(Ok(devices)) => self.mic_choices(devices, cx).into_any_element(),
        }
    }

    /// The in-app capture's microphones as one radio group (the system
    /// default is chosen when the list loads).
    fn mic_choices(&self, devices: &[AudioDevice], cx: &Context<Self>) -> impl IntoElement {
        let options = devices
            .iter()
            .map(|device| {
                crate::ui::select::OptionItem::new(device.id.clone(), device.name.clone())
            })
            .collect();
        crate::ui::kit::field(
            "setup-microphone-label",
            "Microphone",
            None,
            |label| {
                crate::ui::select::Picker::new(
                    "setup-mic",
                    label,
                    options,
                    self.device.clone().unwrap_or_default(),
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
            div().flex().items_start().gap(kit::OPTION_GAP).min_w_0(),
            "voice-language",
            "Reading language",
        )
        .fit_options();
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
            Some("Download the speech models first.")
        } else if !matches!(self.passage, Some(Ok(_))) {
            Some("Wait for the reading passage to load.")
        } else if self.capture.is_some() {
            Some("The microphone is already recording.")
        } else {
            self.advancing.then_some("Your progress is being saved.")
        };
        StepAction {
            id: "voice-record",
            label: if self.voice_saved == Some(true) || self.voice_has_result() {
                "Record your voice again"
            } else {
                i18n::t(Key::FeedbackAgentStartReading, cx)
            },
            disabled,
            run: Self::start_reading,
        }
    }

    pub(super) fn voice_step_action(&self, cx: &App) -> Option<StepAction> {
        let action = match self.voice_stage() {
            VoiceStage::Recording(_) => StepAction {
                id: "voice-stop",
                label: "Done reading",
                disabled: None,
                run: Self::stop_capture,
            },
            VoiceStage::Phrase
                if self.confirmation_clip.is_some()
                    && !matches!(self.voice_outcome, Some(VoiceOutcome::Unconfirmed(_))) =>
            {
                StepAction {
                    id: "voice-submit",
                    label: "Submit the recordings",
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
                    ("voice-retry-confirm", "Read confirmation again")
                } else {
                    ("voice-confirm", "Record the confirmation reading")
                };
                StepAction {
                    id,
                    label,
                    disabled: (!self.models_ready(CapturePurpose::Passage, cx))
                        .then_some("Download the speech models first."),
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
            label: "Start test recording",
            disabled: (!self.models_ready(CapturePurpose::TryIt, cx))
                .then_some("Download the speech models first."),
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
                label: "Stop",
                disabled: None,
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
                "BroScribe learns your voice, not your pronunciation. Use the language you \
                 speak most comfortably, at your normal pace.",
            ))
            .child(muted(
                "voice-alternative",
                "Rather not read aloud? Skip this step, then name yourself in a meeting's Speakers tab. BroScribe learns your voice from that speaker.",
                cx,
            ))
            .children(self.model_wait(CapturePurpose::Passage, cx))
            .child(self.render_voice_identity(cx))
            .child(self.render_device_picker(cx))
            .child(text_line("setup-voice-language-label", Role::Label, "Reading language").text_role(TextRole::Label))
            .child(languages)
            .child(muted(
                "voice-language-note",
                "This changes only the reading, not your meeting language.",
                cx,
            ));
        let mut passage = None;
        match &self.passage {
            None => {
                el = el.child(crate::ui::kit::status_line(
                    "passage-state",
                    crate::ui::kit::StatusKind::Pending,
                    "Loading the passage…",
                    cx,
                ))
            }
            Some(Err(e)) => {
                el = el.child(crate::ui::kit::retry_line(
                    "passage-state",
                    failure_text(i18n::t(Key::FeedbackAgentLoadPassage, cx), &sentence(e), ""),
                    cx,
                    |this, _, cx| this.load_passage(cx),
                ))
            }
            Some(Ok(p)) => {
                let phrase = stage.shows_phrase();
                let language = language_name_in(i18n::locale(cx), &p.lang);
                let (label, instruction, text, aria) = if phrase {
                    (
                        PHRASE_LABEL,
                        phrase_instruction(),
                        p.confirmation.clone(),
                        i18n::fmt(
                            Key::SetupConfirmationReading,
                            &[("language", &language)],
                            cx,
                        ),
                    )
                } else {
                    (
                        FIRST_RECORDING_LABEL,
                        FIRST_RECORDING_INSTRUCTION.to_owned(),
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
                        .label("Cancel")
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
                        "Analysing your voice…",
                        cx,
                    ))
                    .child(kit::focus_target(
                        Button::new("voice-cancel").label("Cancel").on_click(
                            cx.listener(|this, _: &ClickEvent, _, cx| this.cancel_voice(cx)),
                        ),
                    ));
            }
            VoiceStage::Checking => {
                buttons = buttons
                    .child(kit::status_line(
                        "voice-checking",
                        kit::StatusKind::Pending,
                        "Checking the first reading…",
                        cx,
                    ))
                    .child(kit::focus_target(
                        Button::new("voice-check-cancel")
                            .label("Cancel")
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
                            .label("Record again")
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
                            "Save first reading without confirmation",
                            kit::ActionStyle::default(),
                            cx,
                            |this, _, cx| this.submit_recordings(None, cx),
                        )
                        .tab_stop(true),
                    ))
                    .child(kit::focus_target(
                        kit::design_button(
                            "voice-discard-unconfirmed",
                            "Discard and read again",
                            kit::ActionStyle {
                                disabled_reason: (!self.models_ready(CapturePurpose::Passage, cx))
                                    .then(|| "Download the speech models first.".into()),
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
                            "Skip the confirmation reading",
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
                        .label("Read again")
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
            .children(
                self.capture_error
                    .as_ref()
                    .map(|e| error_line("voice-capture-error", e.clone(), cx)),
            );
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
                        "Your voice is saved.",
                        cx,
                    ))
                    .when(*kept, |el| {
                        el.child(muted(
                            "voice-kept",
                            "Your first reading is kept with your voice.",
                            cx,
                        ))
                        .child(self.settings_link(
                            SettingsPage::SpeechAndVoices,
                            "Open Voices settings",
                            cx,
                        ))
                    })
                    .child(muted(
                        "voice-confirmation",
                        enrolled_confirmation_line(confirmation.as_ref()),
                        cx,
                    ));
                if let Some((visual, spoken)) =
                    confirmation.as_ref().and_then(PhraseComparison::details)
                {
                    el = el
                        .child(kit::disclosure(
                            "voice-details",
                            "Details",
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
                        warning_text(w),
                        cx,
                    ));
                }
            }
            Some(VoiceOutcome::Unconfirmed(u)) => {
                for (i, (error, line)) in unconfirmed_lines(u).into_iter().enumerate() {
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
                    && let Some((visual, spoken)) = comparison.details()
                {
                    el = el.child(muted("voice-comparison", visual, cx).aria_label(spoken));
                }
            }
            Some(VoiceOutcome::Cancelled) => {
                el = el.child(kit::status_line(
                    "voice-outcome",
                    kit::StatusKind::Attention,
                    TEST_CANCELLED,
                    cx,
                ));
            }
            Some(VoiceOutcome::CompletedBeforeCancel) => {
                el = el.child(kit::status_line(
                    "voice-outcome",
                    kit::StatusKind::Done,
                    "Your voice had already been saved before it could be cancelled.",
                    cx,
                ));
            }
            Some(VoiceOutcome::Failed(e)) => {
                el = el.child(error_line(
                    "voice-outcome",
                    failure_text(i18n::t(Key::FeedbackAgentSaveVoice, cx), &sentence(e), ""),
                    cx,
                ));
            }
            None => {}
        }
        el.children(passage).into_any_element()
    }

    fn render_voice_identity(&self, cx: &Context<Self>) -> Div {
        let locked = self.advancing || self.voice_job.is_some();
        let name_error = match &self.identity_error {
            Some(IdentityError::Name(error)) => Some(error),
            _ => None,
        };
        let email_error = match &self.identity_error {
            Some(IdentityError::Email(error)) => Some(error),
            _ => None,
        };
        kit::stack().gap_1()
            .child(kit::field(
                "voice-name-label", "Your name",
                Some(("voice-name-help".into(), "Shown for Me in transcripts and summaries.".into())),
                |label| div().w_full().max_w(gpui::rems(20.)).child(Input::new(&self.name).aria_label(label).disabled(locked)),
                cx,
            ).children(name_error.map(|e| error_line("voice-name-error", e.clone(), cx))))
            .child(kit::field(
                "voice-emails-label", "Email addresses",
                Some(("voice-emails-help".into(),
                    "Optional. Separate them with commas. Helps BroScribe recognise you in calendar attendees and imported participant lists.".into())),
                |label| div().w_full().max_w(gpui::rems(28.)).child(Input::new(&self.emails).aria_label(label).disabled(locked)),
                cx,
            ).children(email_error.map(|e| error_line("voice-emails-error", e.clone(), cx))))
            .children(self.identity_save_error.as_ref().map(|e| error_line("voice-identity-save", e.clone(), cx)))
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
                "Say a few sentences, as you would in a meeting. BroScribe transcribes them on this computer and should label you as Me. The test is deleted afterwards unless you save it.",
            ))
            .when(!recording && !running && !matches!(self.try_state, TryState::Done(Ok(_))) && self.voice_saved == Some(false), |el| {
                el.child(self.try_voice_status("try-no-voice", "Your voice isn't set up, so this test can't label you as Me.", cx))
            })
            .children(self.model_wait(CapturePurpose::TryIt, cx))
            .child(self.render_device_picker(cx))
            .child(
                crate::ui::kit::Checkbox::new("try-save")
                    .label("Keep as a meeting")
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
                            .label("Cancel")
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
        el = el.children(
            self.capture_error
                .as_ref()
                .map(|e| error_line("try-capture-error", e.clone(), cx)),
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
                                "Transcribing the test…"
                            } else {
                                "Cancelling the test…"
                            },
                            cx,
                        ))
                        .when(can_cancel, |el| {
                            el.child(kit::focus_target(
                                Button::new("try-transcribe-cancel")
                                    .outline()
                                    .label("Cancel")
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
                    TEST_CANCELLED,
                    cx,
                ));
            }
            TryState::Done(Ok(result)) => {
                el = if result.saved_before_cancel {
                    el
                } else if result.text.trim().is_empty() {
                    el.child(kit::status_line("try-result", Attention,
                        "No speech was recognised. Speak a little closer to the microphone and try again.", cx))
                } else {
                    let status = if result.me == TryMe::Named {
                        kit::status_line("try-result", Done, "Recognised you as Me.", cx)
                            .into_any_element()
                    } else {
                        self.try_voice_status(
                            "try-result",
                            "This test wasn't labelled as Me. Recording your voice again can help.",
                            cx,
                        )
                        .into_any_element()
                    };
                    el.child(status).child(transcript_box(
                        "try-transcript",
                        "Transcript",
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
                                    "The test was saved before it could be cancelled."
                                } else {
                                    "Saved as a meeting."
                                },
                                cx,
                            ))
                            .child(kit::focus_target(
                                Button::new("try-open-meeting")
                                    .outline()
                                    .label("Open meeting")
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
            TryState::Done(Err(e)) => {
                el = el.child(kit::retry_line(
                    "try-result",
                    try_failure_in(i18n::locale(cx), &sentence(e)),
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
                "Go to Your voice",
                cx,
            )))
    }
}
