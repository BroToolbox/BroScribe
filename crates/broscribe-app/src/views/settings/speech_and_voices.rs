//! Settings › Speech and voices pane.

use broscribe_core::config::{Config, WordHint, WordUsage};
use gpui::rems;
use std::sync::atomic::AtomicBool;

use crate::i18n::{self, Key, Locale, PluralKey};
use crate::model_catalog::HotwordNote;
use crate::ui::kit::Textarea;

use super::render::{settings_card, settings_card_row, settings_group, settings_section};
use super::*;

pub(super) enum WordCheck {
    Checking(Arc<AtomicBool>),
    Ready(WordUsage, u64),
    Interrupted,
    Failed,
}

impl WordCheck {
    pub(super) fn pending(&self) -> bool {
        matches!(self, Self::Checking(_))
    }
}

impl Drop for WordCheck {
    fn drop(&mut self) {
        if let Self::Checking(cancel) = self {
            cancel.store(true, Ordering::Release);
        }
    }
}

pub(super) fn wrapped_tooltip(text: String) -> gpui::component::tooltip::Tooltip {
    gpui::component::tooltip::Tooltip::new(text)
        .max_w(rems(22.5))
        .whitespace_normal()
}

pub(super) fn format_hotword_note_in(locale: Locale, note: &HotwordNote) -> String {
    match note.profiles.as_slice() {
        [] => i18n::fmt_in(
            locale,
            Key::SettingsSpeechWordModelUnsupported,
            &[("model", &note.model)],
        ),
        [other] => i18n::fmt_in(
            locale,
            Key::SettingsSpeechWordModelOne,
            &[("model", &note.model), ("other", other)],
        ),
        many => {
            let others = many.join(", ");
            i18n::fmt_in(
                locale,
                Key::SettingsSpeechWordModelMany,
                &[("model", &note.model), ("others", &others)],
            )
        }
    }
}

impl SettingsView {
    pub(super) fn append_speech_and_voices_pane(
        &self,
        content: kit::ScrollArea,
        cx: &mut Context<Self>,
    ) -> kit::ScrollArea {
        content.children(SpeechAndVoicesCard::ORDER.map(|card| {
            match card {
                SpeechAndVoicesCard::ModelStatus => self
                    .render_speech_model_summary_section(cx)
                    .into_any_element(),
                SpeechAndVoicesCard::Language => {
                    self.render_speech_language_section(cx).into_any_element()
                }
                SpeechAndVoicesCard::YourVoice => {
                    self.render_speech_your_voice_section(cx).into_any_element()
                }
                SpeechAndVoicesCard::Speakers => {
                    self.render_speech_speakers_section(cx).into_any_element()
                }
                SpeechAndVoicesCard::WordList => {
                    self.render_speech_word_list_section(cx).into_any_element()
                }
                SpeechAndVoicesCard::Search => {
                    self.render_speech_search_section(cx).into_any_element()
                }
            }
        }))
    }

    fn render_speech_model_summary_section(&self, cx: &mut Context<Self>) -> Div {
        let locale = i18n::locale(cx);
        let state = self.state.read(cx);
        let asr_id = state.config().profile.asr.clone();
        let asr_name = state
            .model_catalog()
            .read(cx)
            .list()
            .model_name_in(locale, &asr_id);
        let card = settings_group(cx)
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap(kit::SPACE_3)
                    .child(
                        kit::stack()
                            .flex_grow(1.)
                            .flex_basis(rems(14.))
                            .min_w_0()
                            .gap(kit::SPACE_HALF)
                            .child(
                                row()
                                    .gap(kit::SPACE_2)
                                    .child(
                                        text_line(
                                            "settings-active-asr-name",
                                            Role::Label,
                                            asr_name,
                                        )
                                        .text_role(TextRole::Label),
                                    )
                                    .child(
                                        muted("settings-active-asr-id", asr_id, cx)
                                            .text_role(TextRole::Mono)
                                            .font_family(cx.theme().mono_font_family.clone()),
                                    ),
                            )
                            .child(muted(
                                "settings-active-asr-note",
                                i18n::t_in(locale, Key::SettingsSpeechModelNote),
                                cx,
                            )),
                    )
                    .child(
                        Button::new("settings-manage-models")
                            .label(i18n::t_in(locale, Key::SettingsSpeechManageModels))
                            .outline()
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.request_page(SettingsPage::SpeechModels, true, window, cx);
                            })),
                    ),
            )
            .child(self.render_speech_model_status(cx));
        settings_section(
            "settings-speech-model-group",
            i18n::t_in(locale, Key::SettingsSpeechModelHeading),
            None,
            card,
            cx,
        )
    }

    pub(super) fn speech_language_warning(&self, cx: &App) -> Option<(String, String)> {
        let locale = i18n::locale(cx);
        let state = self.state.read(cx);
        let config = state.config();
        let catalog = state.model_catalog().read(cx);
        let language = self.language.read(cx).value();
        let list = catalog.list();
        list.rows
            .iter()
            .find(|row| row.id == config.profile.asr)
            .filter(|row| {
                crate::model_catalog::language_score(row, &language)
                    == crate::model_catalog::LanguageSupport::Unsupported
            })
            .map(|row| {
                (
                    list.model_name_in(locale, &row.id),
                    crate::ui::format::language_display_name_in(locale, &language),
                )
            })
    }

    fn render_speech_language_section(&self, cx: &mut Context<Self>) -> Div {
        let locale = i18n::locale(cx);
        let warning_info = self.speech_language_warning(cx);
        let heading_label = i18n::t_in(locale, Key::SettingsSpeechLanguageHeading);
        let picker = self.render_language_picker_control(heading_label.into(), cx);
        let card = settings_group(cx)
            .child(kit::field_row(
                "settings-language-title",
                heading_label,
                Some((
                    "settings-language-note".into(),
                    i18n::t_in(locale, Key::SettingsSpeechLanguageNote).into(),
                )),
                self.use_vertical_fields(cx),
                move |_| div().min_w_0().w(rems(16.)).max_w_full().child(picker),
                cx,
            ))
            .children(warning_info.map(|(model, display_language)| {
                kit::status_line(
                    "settings-language-support",
                    StatusKind::Attention,
                    i18n::fmt_in(
                        locale,
                        Key::SettingsSpeechLanguageSupport,
                        &[("model", &model), ("language", &display_language)],
                    ),
                    cx,
                )
            }))
            .children(self.setting_notice("language", cx));
        settings_section("settings-language-group", heading_label, None, card, cx)
    }

    fn render_speech_your_voice_section(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let locale = i18n::locale(cx);
        let card = settings_card(cx)
            .child(settings_card_row(false, cx).child(self.render_speaker_model_row(cx)))
            .child(settings_card_row(true, cx).child(self.render_your_voice_reading(cx)))
            .child(settings_card_row(true, cx).child(self.render_uncalibrated_me_content(cx)));
        kit::stack()
            .id("settings-your-voice-section")
            .flex_none()
            .items_stretch()
            .gap(kit::SPACE_2)
            .track_focus(&self.your_voice_focus)
            .child(
                kit::stack()
                    .items_stretch()
                    .gap(kit::SPACE_HALF)
                    .child(super::search::section_heading(
                        "settings-your-voice",
                        i18n::t_in(locale, Key::SettingsSpeechYourVoiceHeading),
                        cx,
                    ))
                    .child(muted(
                        "settings-your-voice-note",
                        i18n::t_in(locale, Key::SettingsSpeechYourVoiceNote),
                        cx,
                    )),
            )
            .child(card)
    }

    fn render_speech_speakers_section(&self, cx: &mut Context<Self>) -> Div {
        let locale = i18n::locale(cx);
        let card = settings_card(cx)
            .child(settings_card_row(false, cx).child(self.render_speaker_grouping(cx)))
            .child(settings_card_row(true, cx).child(self.render_speaker_naming(cx)))
            .child(settings_card_row(true, cx).child(self.render_recheck_content(cx)));
        settings_section(
            "settings-speakers-group",
            i18n::t_in(locale, Key::SettingsSpeechSpeakersHeading),
            None,
            card,
            cx,
        )
    }

    pub(super) fn render_speech_word_list_section(&self, cx: &mut Context<Self>) -> Div {
        let asr = self.state.read(cx).config().profile.asr.clone();
        self.render_word_list_section_for(&asr, cx)
    }

    fn check_words(&mut self, cx: &mut Context<Self>) {
        if self.word_check.as_ref().is_some_and(WordCheck::pending) {
            self.word_check = None;
            cx.notify();
            return;
        }
        let state = self.state.read(cx);
        // A running session allows a partial preview without loading a model.
        // While startup is pending the CLI may still observe an idle agent.
        if state
            .daemon()
            .is_some_and(|d| d.read(cx).record_start_pending())
        {
            self.word_check = Some(WordCheck::Interrupted);
            cx.notify();
            return;
        }
        let cli = state.cli().clone();
        let people = state.people_revision();
        let mut command = args(["settings", "word-usage"]);
        if self.window_page == SettingsPage::Dictation {
            command.push("--dictation".into());
        }
        let cancel = Arc::new(AtomicBool::new(false));
        self.word_check = Some(WordCheck::Checking(cancel.clone()));
        cx.notify();
        let flag = cancel.clone();
        let request = cx.background_spawn(async move {
            let json = cli
                .run_blocking_cancellable(&command, ChildKind::Command, flag)
                .ok()?;
            serde_json::from_value::<WordUsage>(json).ok()
        });
        cx.spawn(async move |this, cx| {
            let result = request.await;
            let _ = this.update(cx, |this, cx| {
                if cancel.load(Ordering::Acquire) {
                    return;
                }
                this.word_check = Some(match result {
                    Some(report) => WordCheck::Ready(report, people),
                    None => WordCheck::Failed,
                });
                cx.notify();
            });
        })
        .detach();
    }

    fn word_usage(&self, asr: &str, cx: &mut Context<Self>) -> Div {
        let locale = i18n::locale(cx);
        let t = |key| i18n::t_in(locale, key);
        let pending = self.word_check.as_ref().is_some_and(WordCheck::pending);
        let button = Button::new("settings-check-words")
            .label(t(if pending {
                Key::CommonCancel
            } else {
                Key::VocabCheck
            }))
            .outline()
            .disabled(self.saving.contains("word-list") && !pending)
            .on_click(cx.listener(|this, _, _, cx| this.check_words(cx)));
        let card = kit::stack().gap(kit::SPACE_2).child(row().child(button));
        let state = self.state.read(cx);
        let config = state.config();
        let report = match &self.word_check {
            None => return card,
            Some(WordCheck::Checking(_)) => {
                return card.child(kit::status_line(
                    "settings-words-checking",
                    StatusKind::Pending,
                    t(Key::VocabChecking),
                    cx,
                ));
            }
            Some(WordCheck::Interrupted) => {
                return card.child(muted(
                    "settings-words-interrupted",
                    t(Key::VocabInterrupted),
                    cx,
                ));
            }
            Some(WordCheck::Failed) => {
                return card.child(error_line("settings-words-failed", t(Key::VocabFailed), cx));
            }
            Some(WordCheck::Ready(report, people)) => {
                if report.model != asr
                    || report.revision != config.revision()
                    || *people != state.people_revision()
                    || !report
                        .terms
                        .iter()
                        .map(|term| &term.word)
                        .eq(&config.hotwords)
                {
                    return card.child(muted("settings-words-changed", t(Key::VocabChanged), cx));
                }
                report
            }
        };
        let model = state
            .model_catalog()
            .read(cx)
            .list()
            .model_name_in(locale, asr);
        let providers = if report.summary_providers.is_empty() {
            t(Key::VocabNoConsent).to_owned()
        } else {
            i18n::fmt_in(
                locale,
                Key::VocabProviders,
                &[("providers", &report.summary_providers.join(", "))],
            )
        };
        card.child(kit::status_line(
            "settings-words-preview",
            StatusKind::Done,
            i18n::fmt_in(locale, Key::VocabPreview, &[("model", &model)]),
            cx,
        ))
        .child(muted("settings-words-providers", providers, cx))
        .children(report.terms.iter().enumerate().map(|(index, term)| {
            let hint = t(match term.recognition {
                WordHint::Prepared => Key::VocabPrepared,
                WordHint::Skipped => Key::VocabSkipped,
                WordHint::Unsupported => Key::VocabUnsupported,
                WordHint::Unavailable => Key::VocabUnavailable,
            });
            let mut label = format!("{} · {hint}", term.word);
            if !report.summary_providers.is_empty() {
                let summary = match &term.summary_word {
                    None => t(Key::VocabExcluded).to_owned(),
                    Some(word) if word == &term.word => t(Key::VocabEligible).to_owned(),
                    Some(word) => i18n::fmt_in(locale, Key::VocabSanitized, &[("word", word)]),
                };
                label.push_str(&format!(" · {summary}"));
            }
            if term.local_spelling {
                label.push_str(&format!(" · {}", t(Key::VocabSpelling)));
            }
            text_line(("settings-words-usage", index), Role::Label, label)
                .text_role(TextRole::Label)
        }))
        .child(muted("settings-words-corrections", t(Key::VocabReview), cx))
    }

    /// The shared word list, with the note about whether `asr` (the speech
    /// model the page is about) uses it.
    pub(super) fn render_word_list_section_for(&self, asr: &str, cx: &mut Context<Self>) -> Div {
        let locale = i18n::locale(cx);
        let state = self.state.read(cx);
        let config = state.config();
        let count = config.hotwords.len();
        let saving = self.saving.contains("word-list");
        let note = hotword_note(locale, state.model_catalog().read(cx).list(), asr);
        let card = settings_group(cx)
            .when_some(note, |group, note| {
                group.child(kit::status_line(
                    "settings-word-model",
                    StatusKind::Attention,
                    format_hotword_note_in(locale, &note),
                    cx,
                ))
            })
            .when(count > 0, |group| {
                group.child(div().w_full().flex().flex_wrap().gap_1().children(
                    config.hotwords.iter().enumerate().map(|(index, word)| {
                        let remove = word.clone();
                        let tooltip = word.clone();
                        let label = div()
                            .id(("settings-word-text", index))
                            .min_w_0()
                            .truncate()
                            .tooltip(move |window, cx| {
                                wrapped_tooltip(tooltip.clone()).build(window, cx)
                            })
                            .child(word.clone());
                        kit::tag_chip(label, cx)
                            .id(("settings-saved-word", index))
                            .spoken(Role::Label, word.clone())
                            .max_w_full()
                            .child(
                                Button::new(("settings-remove-word", index))
                                    .ghost()
                                    .xsmall()
                                    .flex_none()
                                    .icon(crate::ui::icons::DISMISS)
                                    .accessibility_label(i18n::fmt_in(
                                        locale,
                                        Key::SettingsSpeechWordRemoveAria,
                                        &[("word", word)],
                                    ))
                                    .tooltip(i18n::t_in(
                                        locale,
                                        Key::SettingsSpeechWordRemoveTooltip,
                                    ))
                                    .disabled(saving)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let word = remove.clone();
                                        this.apply_setting(
                                            "word-list",
                                            move |config: &mut Config| {
                                                config.remove_hotword(&word);
                                            },
                                            cx,
                                        );
                                    })),
                            )
                    }),
                ))
            })
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(kit::CONTROL_GAP)
                    .child(
                        div().flex_1().min_w(rems(12.)).child(
                            Textarea::new(&self.words)
                                .aria_label(i18n::t_in(locale, Key::SettingsSpeechWordPlaceholder))
                                .disabled(saving),
                        ),
                    )
                    .child(
                        Button::new("settings-words-save")
                            .label(i18n::t_in(locale, Key::SettingsSpeechWordAdd))
                            .outline()
                            .flex_none()
                            .disabled(saving)
                            .on_click(
                                cx.listener(|this, _, window, cx| this.save_words(window, cx)),
                            ),
                    ),
            )
            .children(self.setting_notice("word-list", cx))
            .child(muted(
                "settings-word-count",
                i18n::plural_in(
                    locale,
                    PluralKey::SettingsSpeechWordCountSaved,
                    count as u64,
                ),
                cx,
            ))
            .when(count > 0, |card| card.child(self.word_usage(asr, cx)));
        settings_section(
            "settings-word-list",
            i18n::t_in(locale, Key::SettingsSpeechWordListHeading),
            Some((
                "settings-word-list-note",
                i18n::t_in(locale, Key::SettingsSpeechWordListNote).into(),
            )),
            card,
            cx,
        )
    }

    fn render_speech_search_section(&self, cx: &mut Context<Self>) -> Div {
        let locale = i18n::locale(cx);
        let card = settings_group(cx).child(kit::field_row(
            "settings-speech-search-title",
            i18n::t_in(locale, Key::SettingsSpeechSearchTitle),
            Some((
                "settings-speech-search-note".into(),
                i18n::t_in(locale, Key::SettingsSpeechSearchNote).into(),
            )),
            self.use_vertical_fields(cx),
            |_| {
                Button::new("settings-speech-open-models")
                    .label(i18n::t_in(locale, Key::SettingsSpeechOpenModels))
                    .outline()
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.request_page(SettingsPage::SpeechModels, true, window, cx);
                    }))
            },
            cx,
        ));
        settings_section(
            "settings-search-group",
            i18n::t_in(locale, Key::SettingsSpeechSearchHeading),
            None,
            card,
            cx,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn word_usage_checks_the_shown_model_and_expires_after_an_edit(cx: &mut gpui::TestAppContext) {
        use super::super::tests::{TestCli, draw_twice, settings_root_window_with};
        use crate::test_support::click_id;
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.hotwords.push("BlueBird".into());
        config.dictation.asr_model = Some("synthetic-dictation".into());
        let cli = TestCli::fake(|req, _| {
            if req.joined() == "settings word-usage --dictation" {
                return Ok(serde_json::json!({
                    "revision": 1, "model": "synthetic-dictation", "summary_providers": ["Acorn"],
                    "terms": [{"word": "BlueBird", "recognition": "prepared", "summary_word": null, "local_spelling": true}]
                }));
            }
            Ok(serde_json::json!({}))
        });
        let (state, view, visual) = settings_root_window_with(cx, dir.path(), config, cli);
        visual.simulate_resize(gpui::size(px(960.), px(6000.)));
        view.update_in(visual, |view, window, cx| {
            view.set_page(SettingsPage::Dictation, window, cx)
        });
        visual.run_until_parked();
        draw_twice(visual);
        click_id(visual, "settings-check-words");
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let label = tree.read(tree.find("settings-words-usage-0")).1;
            assert!(label.contains("BlueBird") && label.contains("Fits the speech prompt"));
            assert!(
                label.contains("Excluded from summaries")
                    && label.contains("Approved local spelling")
            );
            state.update(cx, |state, cx| {
                let mut changed = state.config().clone();
                changed.hotwords.push("API".into());
                state.set_config(changed, cx);
            });
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(tree.all("settings-words-usage-0").is_empty());
            tree.find("settings-words-changed");
        });
    }

    #[test]
    fn saved_word_tooltip_width_scales_with_text_size() {
        let mut tooltip = wrapped_tooltip("Acorn Labs".into());
        assert_eq!(
            tooltip.style().max_size.width,
            Some(gpui::rems(22.5).into())
        );
    }
}
