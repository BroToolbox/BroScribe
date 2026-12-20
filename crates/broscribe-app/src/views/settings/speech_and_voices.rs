//! Settings › Speech and voices pane.

use broscribe_core::config::Config;
use gpui::rems;

use crate::i18n::{self, Key, Locale, PluralKey};
use crate::model_catalog::HotwordNote;
use crate::ui::kit::Input;

use super::render::{settings_card, settings_card_row, settings_group, settings_section};
use super::*;

fn saved_word_tooltip(word: String) -> gpui::component::tooltip::Tooltip {
    gpui::component::tooltip::Tooltip::new(word)
        .max_w(rems(22.5))
        .whitespace_normal()
}

pub(crate) fn format_hotword_note_in(locale: Locale, note: &HotwordNote) -> String {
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
                            .flex_1()
                            .min_w(rems(14.))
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

    fn render_speech_language_section(&self, cx: &mut Context<Self>) -> Div {
        let locale = i18n::locale(cx);
        let warning_info = {
            let state = self.state.read(cx);
            let config = state.config();
            let catalog = state.model_catalog().read(cx);
            let active_profile = catalog
                .list()
                .profiles
                .iter()
                .find(|profile| profile.asr == config.profile.asr);
            let language = self.language.read(cx).value();
            active_profile
                .filter(|profile| {
                    !language.is_empty()
                        && !profile.languages.iter().any(|code| {
                            code == "*"
                                || code.eq_ignore_ascii_case(language.as_ref())
                                || language
                                    .split_once('-')
                                    .is_some_and(|(base, _)| code.eq_ignore_ascii_case(base))
                        })
                })
                .map(|profile| {
                    (
                        profile.description.clone(),
                        crate::ui::format::language_display_name_in(locale, &language),
                    )
                })
        };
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
                    .child(heading(
                        "settings-your-voice",
                        i18n::t_in(locale, Key::SettingsSpeechYourVoiceHeading),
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
                                saved_word_tooltip(tooltip.clone()).build(window, cx)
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
                            Input::new(&self.words)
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
            ));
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

    #[test]
    fn saved_word_tooltip_width_scales_with_text_size() {
        let mut tooltip = saved_word_tooltip("Acorn Labs".into());
        assert_eq!(
            tooltip.style().max_size.width,
            Some(gpui::rems(22.5).into())
        );
    }
}
