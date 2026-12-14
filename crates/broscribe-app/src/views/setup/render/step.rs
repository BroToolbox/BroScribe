use super::*;
use crate::i18n::{self, Key};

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
                        let preferred =
                            self.state.read(cx).config().effective_preferred_languages();
                        crate::ui::select::Picker::languages(
                            "setup-language-picker",
                            label,
                            &preferred,
                            &self.language.read(cx).value(),
                            cx,
                            |this, value, window, cx| {
                                this.language.update(cx, |input, cx| {
                                    input.set_value(value.to_owned(), window, cx)
                                });
                                this.language_error = None;
                                cx.notify();
                            },
                        )
                    },
                    cx,
                ))
                .children(
                    self.language_error
                        .as_ref()
                        .map(|e| error_line("setup-language-error", e.clone(), cx)),
                )
                .child(self.render_models(cx))
                .into_any_element(),
            Step::Permissions => self.render_recording_access(cx).into_any_element(),
            Step::Voice => self.render_voice(cx),
            Step::AudioCheck => self.render_audio_check(cx),
            Step::Summaries => self.render_summaries(),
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
                        this.report(task, None, cx);
                    },
                    |this: &mut Self, r: Retention, trigger: RetentionTrigger, window, cx| {
                        this.request_retention(r, trigger, None, window, cx);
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
                            crate::views::integrations::IntegrationsView::new(state, window, cx)
                                .in_setup()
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
                    "Bring in recordings you already have. Choose files or a folder (you will \
                     confirm language, title, date and participants), or a manifest describing \
                     many meetings. You can also drop files anywhere on the window later.",
                ))
                .child(
                    row()
                        .child(kit::focus_target(
                            Button::new("choose-recordings")
                                .label("Choose recordings or a folder…")
                                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                    this.choose_recordings(cx)
                                })),
                        ))
                        .child(kit::focus_target(
                            Button::new("choose-manifest")
                                .label("Import a manifest…")
                                .map(|button| {
                                    crate::ui::kit::disable_with_reason(
                                        button,
                                        self.busy,
                                        "The current setup action is still running.",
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
            .then(|| hotword_note(catalog.list(), &config.profile.asr))
            .flatten();
        let pending = self.words_count;
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(text_line(
                "setup-intro",
                Role::Label,
                "Words BroScribe should recognise (names, products, jargon) help \
                 transcription models that accept hints.",
            ))
            .child(muted(
                "words-saved",
                format!("{saved} {} saved.", plural(saved as u64, "word", "words")),
                cx,
            ))
            .when_some(note, |el, note| {
                el.child(
                    div()
                        .id("words-model-note")
                        .spoken(Role::Note, note.text())
                        .debug_selector(|| "words-model-note".into())
                        .text_role(TextRole::Caption)
                        .child(note.text()),
                )
            })
            .child(crate::ui::kit::field(
                "setup-terms-hint",
                "One word per line",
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
                format!(
                    "{pending} {} to add",
                    plural(pending as u64, "word", "words")
                ),
                cx,
            ))
            .child(kit::focus_target(
                Button::new("save-words")
                    .label("Add words")
                    .disabled(self.busy || pending == 0)
                    .on_click(
                        cx.listener(|this, _: &ClickEvent, window, cx| this.save_words(window, cx)),
                    ),
            ))
            .into_any_element()
    }

    fn render_agents(&mut self, _cx: &mut Context<Self>) -> AnyElement {
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(text_line(
                "setup-intro",
                Role::Label,
                "AI tools (Claude Code, Codex, Gemini CLI…) can search your meetings with \
                 BroScribe: through its command-line skill, or through its MCP server.",
            ))
            .child(self.agents.clone())
            .into_any_element()
    }

    pub(in crate::views::setup) fn settings_link(
        &self,
        page: SettingsPage,
        label: &'static str,
        cx: &Context<Self>,
    ) -> Div {
        kit::stack()
            .items_start()
            .child(kit::focus_target(
                Button::new(label)
                    .label(label)
                    .outline()
                    .tab_stop(true)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let result = match label {
                            "Add words…" => crate::ui::settings_window::show_word_list(
                                &this.state,
                                &this.deps,
                                cx,
                            ),
                            "Open Voices settings" if this.step == Step::Voice => {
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
                            label.into()
                        });
                        cx.notify();
                    })),
            ))
            .children(self.settings_error_line(label, "Couldn't open Settings. Try again.", cx))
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
