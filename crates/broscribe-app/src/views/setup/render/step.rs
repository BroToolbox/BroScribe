use super::*;
use crate::i18n::{self, Key, PluralKey};

impl SetupAssistant {
    pub(in crate::views::setup) fn render_step(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let content = match self.step {
            Step::Welcome | Step::Ready | Step::Overview => self.render_landing(cx),
            Step::Languages | Step::Models => kit::stack()
                .items_stretch()
                .gap(kit::SPACE_4)
                .child(
                    text_line(
                        "setup-model-introduction",
                        Role::Label,
                        i18n::t(Key::SpeechIntro, cx),
                    )
                    .text_role(TextRole::Body),
                )
                .child(
                    kit::card("setup-model-terms", cx).children(
                        [
                            (
                                "setup-model-privacy",
                                gpui::assets::IconName::Lock,
                                i18n::t(Key::SpeechPrivacy, cx),
                            ),
                            (
                                "setup-model-later",
                                gpui::assets::IconName::Clock,
                                i18n::t(Key::SpeechLater, cx),
                            ),
                        ]
                        .map(|(id, icon, words)| {
                            div()
                                .flex()
                                .gap(kit::SPACE_2)
                                .child(
                                    crate::ui::icons::icon(icon)
                                        .text_color(cx.theme().muted_foreground),
                                )
                                .child(muted(id, words, cx).min_w_0())
                        }),
                    ),
                )
                .child(crate::ui::heading(
                    "setup-intro",
                    i18n::t(Key::SpeechLanguageTitle, cx),
                ))
                .child(kit::field(
                    "setup-language-label",
                    i18n::t(Key::SpeechLanguage, cx),
                    Some((
                        "setup-language-note".into(),
                        i18n::t(Key::SpeechLanguageNote, cx).into(),
                    )),
                    |label| {
                        let languages =
                            self.state.read(cx).config().effective_preferred_languages();
                        let saving = self.preferred_languages_saving || self.advancing || self.busy;
                        crate::ui::preferred_languages::PreferredLanguagesEditor::new(
                            "setup-your-languages",
                            &languages,
                            saving,
                        )
                        .retry_add(self.failed_language_add.as_deref())
                        .aria_label(label)
                        .render(cx, |this, action, _, cx| {
                            this.apply_preferred_language_action(action, cx);
                        })
                    },
                    cx,
                ))
                .children(self.language_error.as_ref().map(|e| {
                    error_line(
                        "setup-language-error",
                        e.failure_in(i18n::locale(cx), Key::SettingsSaveFailed),
                        cx,
                    )
                }))
                .child(self.render_models(cx))
                .into_any_element(),
            Step::Permissions => self.render_recording_access(cx).into_any_element(),
            Step::Voice => self.render_voice(cx),
            Step::AudioCheck => self.render_audio_check(cx),
            Step::Summaries => self.render_summaries(cx),
            Step::MeetingApps => self.render_meeting_apps(cx),
            Step::Words => self.render_words(cx),
            Step::Storage => {
                let config = self.state.read(cx).config().clone();
                let days = self.retention_days.clone();
                storage_section(
                    &config,
                    &days,
                    &self.retention,
                    cx,
                    |this: &mut Self, h: Handling, cx| {
                        let task = update_config(&this.state, move |c| c.import_handling = h, cx);
                        this.report(task, cx);
                    },
                    |this: &mut Self, r: Retention, trigger: RetentionTrigger, window, cx| {
                        this.request_retention(r, trigger, window, cx);
                    },
                    None,
                )
            }
            Step::Calendars => {
                let calendars = match &self.calendars {
                    Some(calendars) => calendars.clone(),
                    None => {
                        let state = self.state.clone();
                        let calendars = cx.new(|cx| {
                            let mut view = crate::views::integrations::IntegrationsView::new(
                                state, window, cx,
                            )
                            .in_setup();
                            view.reload(cx);
                            view
                        });
                        self.calendars = Some(calendars.clone());
                        calendars
                    }
                };
                calendars.into_any_element()
            }
            Step::Agents => self.render_agents(cx),
            Step::Existing => crate::ui::kit::stack()
                .child(text_line(
                    "setup-intro",
                    Role::Label,
                    i18n::t(Key::SetupFrameExistingIntro, cx),
                ))
                .child(
                    row()
                        .child(kit::focus_target(
                            Button::new("choose-recordings")
                                .label(i18n::t(Key::SetupFrameChooseRecordings, cx))
                                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                    this.choose_recordings(cx)
                                })),
                        ))
                        .child(kit::focus_target(
                            Button::new("choose-manifest")
                                .label(i18n::t(Key::SetupFrameImportManifest, cx))
                                .map(|button| {
                                    crate::ui::kit::disable_with_reason(
                                        button,
                                        self.busy,
                                        i18n::t(Key::SetupStepsBusy, cx),
                                        cx,
                                    )
                                })
                                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                    this.import_manifest(cx)
                                })),
                        )),
                )
                .into_any_element(),
            Step::TryIt => self.render_try(cx),
        };
        if let Some(outcome) = &self.legacy_outcome
            && matches!(self.step, Step::Words | Step::Storage | Step::Existing)
        {
            kit::stack()
                .child(content)
                .child(outcome_line("setup-tool-result", Role::Status, outcome, cx))
                .into_any_element()
        } else {
            content
        }
    }

    fn render_words(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let state = self.state.read(cx);
        let config = state.config();
        let saved = config.hotwords.len();
        let catalog = state.model_catalog().read(cx);
        let note = (catalog.loaded() && catalog.error().is_none())
            .then(|| hotword_note(i18n::locale(cx), catalog.list(), &config.profile.asr))
            .flatten();
        let pending = self.words_count;
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(text_line(
                "setup-intro",
                Role::Label,
                i18n::t(Key::SetupFrameWordsIntro, cx),
            ))
            .child(muted(
                "words-saved",
                i18n::plural(PluralKey::SetupFrameWordsSaved, saved as u64, cx),
                cx,
            ))
            .when_some(note, |el, note| {
                let text = crate::views::settings::format_hotword_note_in(i18n::locale(cx), &note);
                el.child(
                    div()
                        .id("words-model-note")
                        .spoken(Role::Note, text.clone())
                        .debug_selector(|| "words-model-note".into())
                        .text_role(TextRole::Caption)
                        .child(text),
                )
            })
            .child(crate::ui::kit::field(
                "setup-terms-hint",
                i18n::t(Key::SetupFrameWordPerLine, cx),
                None,
                |label| {
                    Textarea::new(&self.words)
                        .h(gpui::rems(7.5))
                        .aria_label(label)
                },
                cx,
            ))
            .child(muted(
                "words-pending",
                i18n::plural(PluralKey::SetupFrameWordsPending, pending as u64, cx),
                cx,
            ))
            .child(kit::focus_target(
                Button::new("save-words")
                    .label(i18n::t(Key::SetupFrameAddWords, cx))
                    .disabled(self.busy || pending == 0)
                    .on_click(
                        cx.listener(|this, _: &ClickEvent, window, cx| this.save_words(window, cx)),
                    ),
            ))
            .into_any_element()
    }

    fn render_agents(&mut self, cx: &mut Context<Self>) -> AnyElement {
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(text_line(
                "setup-intro",
                Role::Label,
                i18n::t(Key::SetupFrameAgentsIntro, cx),
            ))
            .child(self.agents.clone())
            .into_any_element()
    }

    pub(in crate::views::setup) fn settings_link(
        &self,
        page: SettingsPage,
        key: Key,
        cx: &Context<Self>,
    ) -> Div {
        // These links historically used their English labels as element IDs.
        let id = i18n::t_in(Locale::EnUs, key);
        kit::stack()
            .items_start()
            .child(kit::focus_target(
                Button::new(id)
                    .label(i18n::t(key, cx))
                    .outline()
                    .tab_stop(true)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let result = match key {
                            Key::SetupFrameOpenWords => crate::ui::settings_window::show_word_list(
                                &this.state,
                                &this.deps,
                                cx,
                            ),
                            Key::SetupFrameOpenVoices if this.step == Step::Voice => {
                                crate::ui::settings_window::show_your_voice(
                                    &this.state,
                                    &this.deps,
                                    cx,
                                )
                            }
                            _ => crate::ui::settings_window::show(
                                &this.state,
                                &this.deps,
                                Some(page),
                                cx,
                            ),
                        };
                        this.settings_error = result.err().map(|_| {
                            tracing::warn!("opening setup's Settings link failed");
                            id.into()
                        });
                        cx.notify();
                    })),
            ))
            .children(self.settings_error_line(id, i18n::t(Key::SetupFrameSettingsFailed, cx), cx))
    }

    pub(in crate::views::setup) fn settings_error_line(
        &self,
        id: impl Into<ElementId>,
        text: &'static str,
        cx: &App,
    ) -> Option<Stateful<Div>> {
        (self.settings_error.as_ref() == Some(&id.into()))
            .then(|| error_line("setup-settings-error", text, cx))
    }
}
