//! Speech models card UI and categorized helper models (Settings › Speech models).

use super::*;
use crate::i18n::{self, Key};
use crate::model_catalog::{
    AsrTestState, LanguageSupport, ModelRow, ModelsList, PullState, ROLE_ASR, ROLE_DIARIZATION,
    ROLE_LIVE, ROLE_SPEAKER_EMBEDDING, ROLE_TEXT_EMBEDDING, ROLE_VAD, fit_score, is_recommended,
    language_score, rank_speech_models, recommended_speech_model,
};
use broscribe_core::config::{TEXT_EMBEDDING_OFF, is_text_embedding_off};

/// Filter tab for the Speech Models card list.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum SpeechModelFilter {
    #[default]
    All,
    Downloaded,
    Recommended,
}

#[derive(Clone, Copy)]
pub(super) enum SpeechCardFocusKind {
    Use,
    Download,
    Delete,
    OrphanDelete,
    Test5s,
    FilterAll,
    FilterRecommended,
    SearchOff,
}

fn runtime_tooltip(text: String) -> gpui::component::tooltip::Tooltip {
    gpui::component::tooltip::Tooltip::new(text)
        .max_w(gpui::rems(22.5))
        .whitespace_normal()
}

/// Format a floating-point score (`0.0..=5.0`) with the active locale's decimal separator.
pub(super) fn format_score_in(locale: i18n::Locale, score: f32) -> String {
    let raw = format!("{score:.1}");
    match locale {
        i18n::Locale::EnUs => raw,
        i18n::Locale::PtBr | i18n::Locale::FrFr => raw.replace('.', ","),
    }
}

/// Format elapsed milliseconds as seconds (`N.N`) with the active locale's decimal separator.
pub(super) fn format_seconds_in(locale: i18n::Locale, ms: u64) -> String {
    let secs = ms as f64 / 1000.0;
    let raw = format!("{secs:.1}");
    match locale {
        i18n::Locale::EnUs => raw,
        i18n::Locale::PtBr | i18n::Locale::FrFr => raw.replace('.', ","),
    }
}

/// Concise localized language-coverage label for a model row.
pub(super) fn model_language_summary(row: &ModelRow, cx: &App) -> Option<String> {
    if row.languages.iter().any(|lang| lang == "*") {
        Some(i18n::t(Key::SpeechManyLanguages, cx).to_owned())
    } else if let [single] = row.languages.as_slice() {
        Some(crate::ui::format::language_name_in(
            i18n::locale(cx),
            single,
        ))
    } else if !row.languages.is_empty() {
        Some(i18n::fmt(
            Key::SpeechLanguages,
            &[("count", &row.languages.len().to_string())],
            cx,
        ))
    } else {
        None
    }
}

/// Five-segment horizontal bar for accuracy or speed (`1..=5`).
pub(super) fn five_bar_meter(label: String, value: u8, cx: &App) -> Div {
    let filled = usize::from(value.clamp(0, 5));
    let active_color = cx.theme().foreground;
    let track_color = cx.theme().border;
    div()
        .flex()
        .items_center()
        .gap_1p5()
        .flex_none()
        .child(
            div()
                .text_role(TextRole::Caption)
                .text_color(cx.theme().muted_foreground)
                .child(label),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap_0p5()
                .children((0..5).map(move |index| {
                    div()
                        .w(gpui::rems(0.75))
                        .h(gpui::rems(0.3125))
                        .rounded(px(2.5))
                        .bg(if index < filled {
                            active_color
                        } else {
                            track_color
                        })
                })),
        )
}

/// Compact inline visual meter (without its own named a11y node) for use inside
/// Setup's radio options, where the spoken label is composed onto the radio.
pub(super) fn compact_five_bar_visual(label: &str, value: u8, cx: &App) -> Div {
    let filled = usize::from(value.clamp(0, 5));
    let active_color = cx.theme().foreground;
    let track_color = cx.theme().border;
    div()
        .flex()
        .items_center()
        .gap_1()
        .flex_none()
        .child(
            div()
                .text_role(TextRole::Caption)
                .text_color(cx.theme().muted_foreground)
                .child(label.to_owned()),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap_0p5()
                .children((0..5).map(move |index| {
                    div()
                        .w(gpui::rems(0.625))
                        .h(gpui::rems(0.25))
                        .rounded(px(2.))
                        .bg(if index < filled {
                            active_color
                        } else {
                            track_color
                        })
                })),
        )
}

/// Localized "For your language" / "For your languages" heading label.
pub(super) fn for_your_languages_label(count: usize, cx: &App) -> &'static str {
    let key = if count == 1 {
        Key::SpeechModelsForYourLanguage
    } else {
        Key::SpeechModelsForYourLanguages
    };
    i18n::t(key, cx)
}

/// Localized average fit-score text (`N.N of 5`) and semantic theme color.
pub(super) fn fit_score_display(
    score: f32,
    locale: i18n::Locale,
    cx: &App,
) -> (String, gpui::Hsla) {
    let formatted = format_score_in(locale, score);
    let text = i18n::fmt(Key::SpeechModelsScoreOfFive, &[("score", &formatted)], cx);
    let color = if score >= 4.0 {
        cx.theme().success
    } else if score >= 2.5 {
        cx.theme().foreground
    } else {
        cx.theme().warning
    };
    (text, color)
}

/// Localized badge text and tone for one language on a speech model row.
pub(super) fn language_score_badge_parts(
    row: &ModelRow,
    lang: &str,
    cx: &App,
) -> (kit::BadgeTone, String) {
    let code = crate::model_catalog::normalize_lang_tag(lang).to_ascii_uppercase();
    match language_score(row, lang) {
        LanguageSupport::Score(n) => {
            let tone = if n >= 4 {
                kit::BadgeTone::Strong
            } else {
                kit::BadgeTone::Neutral
            };
            (tone, format!("{code} {n}/5"))
        }
        LanguageSupport::Unsupported => (
            kit::BadgeTone::Attention,
            i18n::fmt(Key::SpeechModelsLangNotSupported, &[("code", &code)], cx),
        ),
        LanguageSupport::Unmeasured => (
            kit::BadgeTone::Neutral,
            i18n::fmt(Key::SpeechModelsLangUnmeasured, &[("code", &code)], cx),
        ),
    }
}

/// Localized one-line helper-category description.
pub(super) fn helper_category_description(role: &str, cx: &App) -> Option<&'static str> {
    match role {
        ROLE_VAD => Some(i18n::t(Key::SpeechModelsHelperVadDesc, cx)),
        ROLE_DIARIZATION => Some(i18n::t(Key::SpeechModelsHelperDiarizationDesc, cx)),
        ROLE_SPEAKER_EMBEDDING => Some(i18n::t(Key::SpeechModelsHelperSpeakerDesc, cx)),
        ROLE_LIVE => Some(i18n::t(Key::SpeechModelsHelperLiveDesc, cx)),
        ROLE_TEXT_EMBEDDING => Some(i18n::t(Key::SpeechModelsHelperSearchDesc, cx)),
        _ => None,
    }
}

/// Total measured disk bytes across installed/present non-built-in models and
/// orphaned model directories, plus whether any size could not be measured.
pub(super) fn measured_models_disk_usage(list: &ModelsList) -> (u64, bool) {
    let mut total: u64 = 0;
    let mut has_unmeasured = list.orphaned_models_error.is_some();
    for row in &list.rows {
        if row.is_built_in {
            continue;
        }
        if let Some(disk) = row.disk_bytes {
            total = total.saturating_add(disk);
        } else if row.has_model_files {
            has_unmeasured = true;
        }
    }
    for orphan in &list.orphaned_models {
        if let Some(disk) = orphan.disk_bytes {
            total = total.saturating_add(disk);
        } else {
            has_unmeasured = true;
        }
    }
    (total, has_unmeasured)
}

impl SettingsView {
    pub(super) fn configured_speech_languages(&self, cx: &App) -> Vec<String> {
        self.state.read(cx).config().effective_preferred_languages()
    }

    /// Returns the IDs of ASR cards currently visible under the active filter.
    pub(super) fn visible_speech_card_ids(&self, cx: &App) -> Vec<String> {
        let state = self.state.read(cx);
        let active_asr = state.config().profile.asr.as_str();
        let langs = self.configured_speech_languages(cx);
        let filter = self.models.filter;
        let catalog = state.model_catalog().read(cx);
        let candidates: Vec<&ModelRow> = catalog
            .list()
            .rows
            .iter()
            .filter(|row| {
                row.has_role(ROLE_ASR) && (row.platform_supported || row.id == active_asr)
            })
            .collect();
        let ranked = rank_speech_models(&candidates, &langs);
        ranked
            .into_iter()
            .filter(|row| match filter {
                SpeechModelFilter::All => true,
                SpeechModelFilter::Downloaded => row.installed(),
                SpeechModelFilter::Recommended => {
                    row.platform_supported && is_recommended(row, &langs)
                }
            })
            .map(|row| row.id.clone())
            .collect()
    }

    /// Speech Models card UI inside `SpeechModelsCard::SpeechModels`.
    pub(super) fn render_speech_models_section(&self, cx: &mut Context<Self>) -> Div {
        let locale = i18n::locale(cx);
        let state = self.state.read(cx);
        let config = state.config();
        let active_asr = config.profile.asr.clone();
        let langs = self.configured_speech_languages(cx);
        let filter = self.models.filter;
        let catalog = state.model_catalog().read(cx);
        let list = catalog.list().clone();
        let loaded = catalog.loaded();
        let loading = catalog.loading();
        let error = catalog.error().is_some();
        let asr_test = catalog.asr_test().clone();
        let pulls = catalog.pulls().clone();
        let using_asr = catalog
            .using()
            .filter(|(role, _)| role == ROLE_ASR)
            .map(|(_, id)| id.to_owned());
        let removing = catalog.removing().map(str::to_owned);
        let removal = catalog
            .removal()
            .map(|(id, result)| (id.clone(), (result.kind, result.words_in(locale))));
        let busy = loading || self.model_actions_busy(cx);

        let candidates: Vec<&ModelRow> = list
            .rows
            .iter()
            .filter(|row| {
                row.has_role(ROLE_ASR) && (row.platform_supported || row.id == active_asr)
            })
            .collect();
        let ranked = rank_speech_models(&candidates, &langs);
        let recommended_id = recommended_speech_model(&ranked, &langs).map(str::to_owned);
        let visible_rows: Vec<&ModelRow> = ranked
            .into_iter()
            .filter(|row| match filter {
                SpeechModelFilter::All => true,
                SpeechModelFilter::Downloaded => row.installed(),
                SpeechModelFilter::Recommended => {
                    row.platform_supported && is_recommended(row, &langs)
                }
            })
            .collect();
        let visible_ids: Vec<&str> = visible_rows.iter().map(|r| r.id.as_str()).collect();

        // Active speech model banner ("In use") + "Test with 5 s of audio"
        let active_row = list.rows.iter().find(|r| r.id == active_asr);
        let banner = self.render_active_speech_banner(
            &list,
            &active_asr,
            active_row,
            &asr_test,
            busy,
            locale,
            cx,
        );

        // Filter bar + Your languages summary
        let filter_bar = self.render_speech_filter_bar(&langs, filter, cx);

        // Neutral FLEURS footnote (only when visible cards carry language scores or proxy notes)
        let has_scores = visible_rows
            .iter()
            .any(|row| !row.language_scores.is_empty() || row.score_proxy_note.is_some());
        let fleurs_note = has_scores.then(|| {
            let mut notes = vec![i18n::t(Key::SpeechModelsFleursNote, cx).to_owned()];
            for row in &visible_rows {
                if let Some(proxy) = row
                    .score_proxy_note
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let text = if row.is_built_in
                        && proxy == i18n::t_in(Locale::EnUs, Key::SpeechModelsFleursProxy)
                    {
                        i18n::t_in(locale, Key::SpeechModelsFleursProxy)
                    } else {
                        proxy
                    };
                    if !notes.iter().any(|existing| existing == text) {
                        notes.push(text.to_owned());
                    }
                }
            }
            muted("settings-speech-fleurs-note", notes.join(" "), cx)
        });

        // Surface standalone pull failures/cancellations or removal outcomes hidden by the active filter.
        let hidden_feedback =
            self.hidden_speech_feedback(&list, &visible_ids, &pulls, removal.as_ref(), cx);

        // Cards
        let mut cards = kit::stack().w_full().min_w_0().gap_2();
        if visible_rows.is_empty() && loaded && !error {
            let empty_key = match filter {
                SpeechModelFilter::Downloaded => Key::SpeechModelsEmptyDownloaded,
                SpeechModelFilter::Recommended => Key::SpeechModelsEmptyRecommended,
                SpeechModelFilter::All => Key::SpeechModelsEmptyAll,
            };
            cards = cards.child(muted(
                "settings-speech-cards-empty",
                i18n::t(empty_key, cx),
                cx,
            ));
        } else {
            for row in visible_rows {
                let pull = (using_asr.as_deref() != Some(row.id.as_str()))
                    .then(|| pulls.get(&row.id))
                    .flatten();
                let is_removing = removing.as_deref() == Some(row.id.as_str());
                let card_removal = removal
                    .as_ref()
                    .filter(|(removed_id, _)| removed_id == &row.id)
                    .map(|(_, outcome)| outcome);
                cards = cards.child(kit::focus_target(self.render_speech_model_card(
                    &list,
                    row,
                    &active_asr,
                    recommended_id.as_deref(),
                    &langs,
                    pull,
                    is_removing,
                    card_removal,
                    busy,
                    locale,
                    cx,
                )));
            }
        }

        kit::stack()
            .w_full()
            .min_w_0()
            .gap_3()
            .child(heading(
                "settings-speech-models",
                i18n::t(Key::SpeechModel, cx),
            ))
            .child(kit::focus_target(banner))
            .child(kit::focus_target(filter_bar))
            .children(fleurs_note)
            .children(hidden_feedback)
            .child(cards)
            .children(self.render_model_switch(ROLE_ASR, cx))
    }

    #[allow(clippy::too_many_arguments)]
    fn render_active_speech_banner(
        &self,
        list: &ModelsList,
        active_asr: &str,
        active_row: Option<&ModelRow>,
        asr_test: &AsrTestState,
        busy: bool,
        locale: i18n::Locale,
        cx: &mut Context<Self>,
    ) -> Div {
        let name = list.model_name_in(locale, active_asr);
        let mut facts = Vec::new();
        if let Some(row) = active_row {
            if row.bytes > 0 {
                facts.push(crate::ui::format::bytes_in(locale, row.bytes));
            }
            if let Some(lang_summary) = model_language_summary(row, cx) {
                facts.push(lang_summary);
            }
            let runtime = row
                .runtime_label
                .as_deref()
                .filter(|s| !s.is_empty())
                .or_else(|| (!row.runtime.is_empty()).then_some(row.runtime.as_str()));
            if let Some(runtime) = runtime {
                facts.push(runtime.to_owned());
            }
        }

        let is_running = matches!(asr_test, AsrTestState::Running { .. });
        let test_disabled_reason = if let Some(row) = active_row {
            if !row.platform_supported {
                Some(i18n::t(Key::SpeechModelsTestDisabledUnsupported, cx))
            } else if !row.installed() {
                Some(i18n::t(Key::SpeechModelsTestDisabledMissing, cx))
            } else if busy {
                Some(i18n::t(Key::SpeechModelsTestDisabledBusy, cx))
            } else {
                None
            }
        } else {
            Some(i18n::t(Key::SpeechModelsTestDisabledMissing, cx))
        };

        let active_id_for_click = active_asr.to_owned();
        let action_area = if is_running {
            div()
                .flex()
                .items_center()
                .flex_wrap()
                .gap_2()
                .child(kit::status_line(
                    "settings-speech-test-running",
                    StatusKind::Pending,
                    i18n::t(Key::SpeechModelsTesting, cx),
                    cx,
                ))
                .child(
                    Button::new("settings-speech-test-cancel")
                        .small()
                        .ghost()
                        .label(i18n::t(Key::CommonCancel, cx))
                        .on_click(cx.listener(|this, _, _, cx| {
                            let catalog = this.state.read(cx).model_catalog().clone();
                            catalog.update(cx, |catalog, cx| {
                                catalog.cancel_asr_test(true, cx);
                            });
                        })),
                )
        } else {
            let reason = test_disabled_reason.unwrap_or("");
            let test_focus = self.speech_card_focus(ROLE_ASR, SpeechCardFocusKind::Test5s, cx);
            div().flex().items_center().child(
                Button::new("settings-speech-test")
                    .small()
                    .outline()
                    .label(i18n::t(Key::SpeechModelsTest5s, cx))
                    .track_focus(&test_focus)
                    .map(|button| {
                        kit::disable_with_reason(button, test_disabled_reason.is_some(), reason, cx)
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.start_settings_asr_test(&active_id_for_click, cx);
                    })),
            )
        };

        let test_result = match asr_test {
            AsrTestState::Done(Ok(res)) if res.model == active_asr => {
                let text = if let Some(ms) = res.transcribe_ms {
                    let seconds = format_seconds_in(locale, ms);
                    i18n::fmt(
                        Key::SpeechModelsTestTranscribedIn,
                        &[("text", &res.transcript), ("seconds", &seconds)],
                        cx,
                    )
                } else {
                    i18n::fmt(
                        Key::SpeechModelsTestTranscribed,
                        &[("text", &res.transcript)],
                        cx,
                    )
                };
                Some(
                    div()
                        .id("settings-speech-test-result")
                        .spoken(Role::Status, text.clone())
                        .w_full()
                        .min_w_0()
                        .px_3()
                        .py_2()
                        .rounded(cx.theme().radius)
                        .bg(cx.theme().muted)
                        .text_role(TextRole::Caption)
                        .text_color(cx.theme().foreground)
                        .child(text)
                        .into_any_element(),
                )
            }
            AsrTestState::Done(Err(err)) => Some(
                kit::status_line(
                    "settings-speech-test-result",
                    StatusKind::Failed,
                    err.user_text_in(i18n::locale(cx)),
                    cx,
                )
                .into_any_element(),
            ),
            AsrTestState::Cancelled => Some(
                kit::status_line(
                    "settings-speech-test-result",
                    StatusKind::Info,
                    i18n::t(Key::SpeechModelsTestCancelled, cx),
                    cx,
                )
                .into_any_element(),
            ),
            _ => None,
        };

        kit::stack()
            .w_full()
            .min_w_0()
            .gap_2()
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .p_3()
                    .rounded(cx.theme().radius)
                    .border_1()
                    .border_color(cx.theme().border)
                    .bg(cx.theme().muted)
                    .flex()
                    .items_center()
                    .justify_between()
                    .flex_wrap()
                    .gap_3()
                    .child(
                        kit::stack()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(muted(
                                "settings-speech-banner-caption",
                                i18n::t(Key::SpeechModelsInUseBanner, cx),
                                cx,
                            ))
                            .child(
                                text_line("settings-speech-banner-name", Role::Label, name)
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_role(TextRole::Body),
                            )
                            .when(!facts.is_empty(), |col| {
                                col.child(muted(
                                    "settings-speech-banner-facts",
                                    facts.join(" · "),
                                    cx,
                                ))
                            }),
                    )
                    .child(action_area),
            )
            .children(test_result)
    }

    fn start_settings_asr_test(&mut self, expected_asr: &str, cx: &mut Context<Self>) {
        if self.model_actions_busy(cx) {
            return;
        }
        let state = self.state.read(cx);
        let active = state.config().profile.asr.clone();
        if active != expected_asr {
            return;
        }
        let catalog = state.model_catalog().clone();
        let ready = {
            let cat = catalog.read(cx);
            !cat.loading()
                && cat
                    .list()
                    .rows
                    .iter()
                    .any(|row| row.id == active && row.platform_supported && row.installed())
        };
        if !ready {
            return;
        }
        let wait_for = catalog.read(cx).asr_test_pending_cancel();
        catalog.update(cx, |cat, cx| {
            cat.start_asr_test(active, wait_for, cx);
        });
    }

    fn render_speech_filter_bar(
        &self,
        langs: &[String],
        active_filter: SpeechModelFilter,
        cx: &mut Context<Self>,
    ) -> Div {
        let codes_joined = langs
            .iter()
            .map(|tag| tag.to_ascii_uppercase())
            .collect::<Vec<_>>()
            .join(" · ");
        let locale = i18n::locale(cx);
        let spoken_names = langs
            .iter()
            .map(|tag| crate::ui::format::language_display_name_in(locale, tag))
            .collect::<Vec<_>>()
            .join(", ");
        let summary_a11y = i18n::fmt(
            Key::SpeechModelsYourLanguagesSummary,
            &[("languages", &spoken_names)],
            cx,
        );

        let all_focus = self.speech_card_focus(ROLE_ASR, SpeechCardFocusKind::FilterAll, cx);
        let all_btn = Button::new("settings-speech-filter-all")
            .small()
            .label(i18n::t(Key::SpeechModelsFilterAll, cx))
            .toggled(active_filter == SpeechModelFilter::All)
            .track_focus(&all_focus)
            .map(|b| {
                if active_filter == SpeechModelFilter::All {
                    b.outline()
                } else {
                    b.ghost()
                }
            })
            .on_click(cx.listener(|this, _, _, cx| {
                if this.models.filter != SpeechModelFilter::All {
                    this.models.filter = SpeechModelFilter::All;
                    cx.notify();
                }
            }));
        let downloaded_btn = Button::new("settings-speech-filter-downloaded")
            .small()
            .label(i18n::t(Key::SpeechModelsFilterDownloaded, cx))
            .toggled(active_filter == SpeechModelFilter::Downloaded)
            .map(|b| {
                if active_filter == SpeechModelFilter::Downloaded {
                    b.outline()
                } else {
                    b.ghost()
                }
            })
            .on_click(cx.listener(|this, _, _, cx| {
                if this.models.filter != SpeechModelFilter::Downloaded {
                    this.models.filter = SpeechModelFilter::Downloaded;
                    cx.notify();
                }
            }));
        let rec_focus =
            self.speech_card_focus(ROLE_ASR, SpeechCardFocusKind::FilterRecommended, cx);
        let recommended_btn = Button::new("settings-speech-filter-recommended")
            .small()
            .label(i18n::t(Key::SpeechModelsFilterRecommended, cx))
            .toggled(active_filter == SpeechModelFilter::Recommended)
            .track_focus(&rec_focus)
            .map(|b| {
                if active_filter == SpeechModelFilter::Recommended {
                    b.outline()
                } else {
                    b.ghost()
                }
            })
            .on_click(cx.listener(|this, _, _, cx| {
                if this.models.filter != SpeechModelFilter::Recommended {
                    this.models.filter = SpeechModelFilter::Recommended;
                    cx.notify();
                }
            }));

        div()
            .w_full()
            .min_w_0()
            .flex()
            .items_center()
            .justify_between()
            .flex_wrap()
            .gap_2()
            .child(
                div()
                    .id("settings-speech-filter")
                    .role(Role::Group)
                    .aria_label(i18n::t(Key::SpeechModelsFilterAria, cx))
                    .flex()
                    .items_center()
                    .flex_wrap()
                    .gap_1()
                    .child(all_btn)
                    .child(downloaded_btn)
                    .child(recommended_btn),
            )
            .child(
                div()
                    .debug_selector(|| "settings-speech-your-languages".into())
                    .min_w_0()
                    .max_w_full()
                    .flex()
                    .items_center()
                    .flex_wrap()
                    .gap_1p5()
                    .child(
                        div()
                            .id("settings-speech-languages-summary")
                            .spoken(Role::Label, summary_a11y)
                            .min_w_0()
                            .max_w_full()
                            .flex()
                            .items_center()
                            .flex_wrap()
                            .gap_1p5()
                            .text_role(TextRole::Caption)
                            .child(
                                div()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(i18n::t(Key::SpeechModelsYourLanguagesLabel, cx)),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .max_w_full()
                                    .font_family(cx.theme().mono_font_family.clone())
                                    .text_color(cx.theme().foreground)
                                    .child(codes_joined),
                            ),
                    )
                    .child(
                        Button::new("settings-speech-change-languages")
                            .xsmall()
                            .ghost()
                            .label(i18n::t(Key::SpeechModelsChangeLanguages, cx))
                            .accessibility_label(i18n::t(Key::SpeechModelsChangeLanguagesAria, cx))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.request_page(SettingsPage::General, true, window, cx);
                            })),
                    ),
            )
    }

    fn hidden_speech_feedback(
        &self,
        list: &ModelsList,
        visible_ids: &[&str],
        pulls: &BTreeMap<String, PullState>,
        removal: Option<&(String, (StatusKind, String))>,
        cx: &App,
    ) -> Vec<AnyElement> {
        let mut items = Vec::new();
        if let Some((removed_id, (kind, msg))) = removal {
            let is_asr = list
                .rows
                .iter()
                .any(|r| r.id == *removed_id && r.has_role(ROLE_ASR));
            if is_asr && !visible_ids.contains(&removed_id.as_str()) {
                items.push(
                    kit::status_line("settings-speech-hidden-removal", *kind, msg.clone(), cx)
                        .into_any_element(),
                );
            }
        }
        // Standalone pull failures/cancellations hidden by the active filter
        // (batch failures are already reported by the batch status banner).
        if self.models.batch.is_none() {
            for (id, state) in pulls {
                let is_asr = list
                    .rows
                    .iter()
                    .any(|r| r.id == *id && r.has_role(ROLE_ASR));
                if !is_asr || visible_ids.contains(&id.as_str()) {
                    continue;
                }
                let name = list.model_name_in(i18n::locale(cx), id);
                match state {
                    PullState::Failed(msg) => {
                        items.push(
                            kit::status_line(
                                format!("settings-speech-hidden-feedback-{id}"),
                                StatusKind::Failed,
                                i18n::fmt(
                                    Key::SpeechModelsPullFailedHidden,
                                    &[("model", &name), ("error", &msg.words_in(i18n::locale(cx)))],
                                    cx,
                                ),
                                cx,
                            )
                            .into_any_element(),
                        );
                    }
                    PullState::Cancelled => {
                        items.push(
                            kit::status_line(
                                format!("settings-speech-hidden-feedback-{id}"),
                                StatusKind::Info,
                                i18n::fmt(Key::SpeechModelsPullCancelled, &[("model", &name)], cx),
                                cx,
                            )
                            .into_any_element(),
                        );
                    }
                    _ => {}
                }
            }
        }
        items
    }

    #[allow(clippy::too_many_arguments)]
    fn render_speech_model_card(
        &self,
        list: &ModelsList,
        row: &ModelRow,
        active_asr: &str,
        recommended_id: Option<&str>,
        langs: &[String],
        pull: Option<&PullState>,
        is_removing: bool,
        removal: Option<&(StatusKind, String)>,
        busy: bool,
        locale: i18n::Locale,
        cx: &mut Context<Self>,
    ) -> Div {
        let name = list.model_name_in(locale, &row.id);
        let in_use = row.id == active_asr;
        let corrupt = row.is_corrupt();
        let incomplete = row.is_incomplete();
        let is_recommended_top = recommended_id == Some(row.id.as_str());
        let avg_fit = (!langs.is_empty()).then(|| fit_score(row, langs)).flatten();
        let dimmed = !row.platform_supported || avg_fit.is_some_and(|score| score < 2.0);
        let key = row.id.as_str();

        // Badges
        let mut badges = div().flex().items_center().flex_wrap().gap_1p5();
        if in_use {
            badges = badges.child(kit::state_badge(
                format!("speech-card-{key}-badge-active"),
                kit::BadgeTone::Strong,
                i18n::t(Key::SpeechModelsInUse, cx),
                cx,
            ));
            if corrupt {
                badges = badges.child(kit::state_badge(
                    format!("speech-card-{key}-badge-damaged"),
                    kit::BadgeTone::Failed,
                    i18n::t(Key::SpeechModelsDamaged, cx),
                    cx,
                ));
            } else if incomplete {
                badges = badges.child(kit::state_badge(
                    format!("speech-card-{key}-badge-incomplete"),
                    kit::BadgeTone::Attention,
                    i18n::t(Key::SpeechModelsIncompleteDownload, cx),
                    cx,
                ));
            } else if !row.installed() {
                badges = badges.child(kit::state_badge(
                    format!("speech-card-{key}-badge-missing"),
                    kit::BadgeTone::Attention,
                    i18n::t(Key::SpeechModelsNotDownloaded, cx),
                    cx,
                ));
            }
        } else if corrupt {
            badges = badges.child(kit::state_badge(
                format!("speech-card-{key}-badge-damaged"),
                kit::BadgeTone::Failed,
                i18n::t(Key::SpeechModelsDamaged, cx),
                cx,
            ));
        } else if row.installed() {
            badges = badges.child(kit::state_badge(
                format!("speech-card-{key}-badge-downloaded"),
                kit::BadgeTone::Neutral,
                i18n::t(Key::SpeechModelsDownloaded, cx),
                cx,
            ));
        } else if incomplete {
            badges = badges.child(kit::state_badge(
                format!("speech-card-{key}-badge-incomplete"),
                kit::BadgeTone::Attention,
                i18n::t(Key::SpeechModelsIncompleteDownload, cx),
                cx,
            ));
        }
        if !row.platform_supported {
            badges = badges.child(kit::state_badge(
                format!("speech-card-{key}-badge-unsupported"),
                kit::BadgeTone::Neutral,
                i18n::t(Key::SpeechModelsUnavailablePlatform, cx),
                cx,
            ));
        }
        if is_recommended_top {
            badges = badges.child(kit::state_badge(
                format!("speech-card-{key}-badge-recommended"),
                kit::BadgeTone::Strong,
                i18n::t(Key::SpeechModelsBestForYou, cx),
                cx,
            ));
        }

        // Actions
        let mut actions = div().flex().items_center().flex_wrap().gap_1p5();
        let mut pull_progress_bar = None;
        if let Some(PullState::Running(pct)) = pull {
            let id_cancel = row.id.clone();
            let pct_label = pct.map_or_else(
                || i18n::t(Key::SpeechModelsStarting, cx).to_owned(),
                |p| crate::ui::format::percent_in(locale, p),
            );
            pull_progress_bar = Some(
                div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .flex_wrap()
                    .gap_2()
                    .when_some(*pct, |bar, p| {
                        bar.child(
                            kit::progress(
                                format!("speech-card-{key}-progress"),
                                i18n::fmt(
                                    Key::SpeechDownloadProgress,
                                    &[("model", &name), ("percent", &pct_label)],
                                    cx,
                                ),
                                f32::from(p) / 100.,
                            )
                            .flex_1()
                            .min_w(gpui::rems(6.)),
                        )
                    })
                    .child(muted(format!("speech-card-{key}-percent"), pct_label, cx))
                    // Cancel stays ENABLED while Running (never gated by model_actions_busy).
                    .child(
                        Button::new(format!("speech-card-{key}-cancel"))
                            .small()
                            .ghost()
                            .label(i18n::t(Key::CommonCancel, cx))
                            .accessibility_label(i18n::fmt(
                                Key::SpeechModelsCancelDownloadModel,
                                &[("model", &name)],
                                cx,
                            ))
                            .on_click(
                                cx.listener(move |this, _, _, cx| this.cancel_pull(&id_cancel, cx)),
                            ),
                    ),
            );
        } else if matches!(pull, Some(PullState::Cancelling)) {
            actions = actions.child(kit::status_line(
                format!("speech-card-{key}-cancelling"),
                StatusKind::Pending,
                i18n::t(Key::SpeechCancellingDownload, cx),
                cx,
            ));
        } else if is_removing {
            actions = actions.child(kit::status_line(
                format!("speech-card-{key}-deleting"),
                StatusKind::Pending,
                i18n::t(Key::SpeechModelsDeleting, cx),
                cx,
            ));
        } else {
            let busy_reason = i18n::t(Key::SpeechModelsBusyWait, cx);
            if row.platform_supported && row.installed() && !in_use {
                let id_use = row.id.clone();
                let opener = self.speech_card_focus(&row.id, SpeechCardFocusKind::Use, cx);
                actions = actions.child(
                    Button::new(format!("speech-card-{key}-use"))
                        .small()
                        .outline()
                        .label(i18n::t(Key::SpeechModelsUse, cx))
                        .accessibility_label(i18n::fmt(
                            Key::SpeechModelsUseModel,
                            &[("model", &name)],
                            cx,
                        ))
                        .track_focus(&opener)
                        .map(|b| kit::disable_with_reason(b, busy, busy_reason, cx))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.request_model(
                                id_use.clone(),
                                Some(ROLE_ASR.into()),
                                false,
                                opener.clone(),
                                window,
                                cx,
                            );
                        })),
                );
            }
            if row.platform_supported && !row.installed() {
                let id_dl = row.id.clone();
                let opener = self.speech_card_focus(&row.id, SpeechCardFocusKind::Download, cx);
                let dl_label = if corrupt {
                    i18n::t(Key::SpeechModelsDownloadAgain, cx).to_owned()
                } else {
                    let size = crate::ui::format::bytes_in(locale, row.bytes);
                    i18n::fmt(Key::SpeechModelsDownloadSize, &[("size", &size)], cx)
                };
                actions = actions.child(
                    Button::new(format!("speech-card-{key}-download"))
                        .small()
                        .outline()
                        .label(dl_label)
                        .accessibility_label(i18n::fmt(
                            Key::SpeechModelsDownloadModel,
                            &[("model", &name)],
                            cx,
                        ))
                        .track_focus(&opener)
                        .map(|b| kit::disable_with_reason(b, busy, busy_reason, cx))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.request_model(
                                id_dl.clone(),
                                None,
                                false,
                                opener.clone(),
                                window,
                                cx,
                            );
                        })),
                );
            }
            if !row.is_built_in && row.has_model_files && row.active_for.is_empty() {
                let id_del = row.id.clone();
                let opener = self.speech_card_focus(&row.id, SpeechCardFocusKind::Delete, cx);
                let fallback = self.speech_card_focus(ROLE_ASR, SpeechCardFocusKind::FilterAll, cx);
                actions = actions.child(
                    Button::new(format!("speech-card-{key}-delete"))
                        .small()
                        .ghost()
                        .label(i18n::t(Key::SpeechModelsDelete, cx))
                        .accessibility_label(i18n::fmt(
                            Key::SpeechModelsDeleteModel,
                            &[("model", &name)],
                            cx,
                        ))
                        .track_focus(&opener)
                        .map(|b| kit::disable_with_reason(b, busy, busy_reason, cx))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.confirm_model_removal(
                                id_del.clone(),
                                opener.clone(),
                                fallback.clone(),
                                window,
                                cx,
                            );
                        })),
                );
            }
        }

        // License + download host line
        let license_line = (!row.license.is_empty() || !row.download_hosts.is_empty()).then(|| {
            let mut line = div()
                .flex()
                .items_center()
                .flex_wrap()
                .gap_1()
                .text_role(TextRole::Caption);
            if !row.license.is_empty() {
                let lic_text = if row.license_verified {
                    i18n::fmt(
                        Key::SpeechModelsLicenseVerified,
                        &[("license", &row.license)],
                        cx,
                    )
                } else {
                    i18n::fmt(
                        Key::SpeechModelsLicenseUnverified,
                        &[("license", &row.license)],
                        cx,
                    )
                };
                let color = if row.license_verified {
                    cx.theme().muted_foreground
                } else {
                    cx.theme().warning
                };
                line = line.child(
                    text_line(format!("speech-card-{key}-license"), Role::Label, lic_text)
                        .text_role(TextRole::Caption)
                        .text_color(color),
                );
            }
            if !row.download_hosts.is_empty() {
                let hosts = row.download_hosts.join(", ");
                let host_text = i18n::fmt(Key::SpeechModelsDownloadHost, &[("hosts", &hosts)], cx);
                if !row.license.is_empty() {
                    line = line.child(div().text_color(cx.theme().muted_foreground).child("·"));
                }
                line = line.child(muted(format!("speech-card-{key}-hosts"), host_text, cx));
            }
            line
        });

        // Metrics row (accuracy/speed meters omitted when None, size, languages, runtime + tooltip)
        let mut metrics = div()
            .w_full()
            .min_w_0()
            .flex()
            .items_center()
            .flex_wrap()
            .gap_3();
        if let Some(acc) = row.accuracy {
            let score_s = acc.to_string();
            metrics = metrics.child(
                div()
                    .id(format!("speech-card-{key}-accuracy"))
                    .spoken(
                        Role::Label,
                        i18n::fmt(Key::SpeechModelsAccuracyAria, &[("score", &score_s)], cx),
                    )
                    .child(five_bar_meter(
                        i18n::t(Key::SpeechModelsAccuracy, cx).to_owned(),
                        acc,
                        cx,
                    )),
            );
        }
        if let Some(spd) = row.speed {
            let score_s = spd.to_string();
            metrics = metrics.child(
                div()
                    .id(format!("speech-card-{key}-speed"))
                    .spoken(
                        Role::Label,
                        i18n::fmt(Key::SpeechModelsSpeedAria, &[("score", &score_s)], cx),
                    )
                    .child(five_bar_meter(
                        i18n::t(Key::SpeechModelsSpeed, cx).to_owned(),
                        spd,
                        cx,
                    )),
            );
        }
        if row.bytes > 0 {
            metrics = metrics.child(muted(
                format!("speech-card-{key}-size"),
                crate::ui::format::bytes_in(locale, row.bytes),
                cx,
            ));
        }
        if let Some(lang_summary) = model_language_summary(row, cx) {
            metrics = metrics.child(muted(format!("speech-card-{key}-langs"), lang_summary, cx));
        }
        let runtime_label = row
            .runtime_label
            .as_deref()
            .filter(|s| !s.is_empty())
            .or_else(|| (!row.runtime.is_empty()).then_some(row.runtime.as_str()));
        if let Some(runtime) = runtime_label {
            let tip = i18n::t(Key::SpeechModelsRuntimeTooltip, cx).to_owned();
            metrics = metrics.child(
                div()
                    .id(format!("speech-card-{key}-runtime"))
                    .spoken(Role::Label, runtime.to_owned())
                    .text_role(TextRole::Caption)
                    .font_family(cx.theme().mono_font_family.clone())
                    .text_color(cx.theme().muted_foreground)
                    .tooltip(move |window, cx| runtime_tooltip(tip.clone()).build(window, cx))
                    .child(runtime.to_owned()),
            );
        }

        // Per-language fit row (rendered whenever langs is non-empty, even if all unmeasured)
        let dedup_langs = crate::model_catalog::dedup_normalized_langs(langs);
        let lang_fit_row = (!dedup_langs.is_empty()).then(|| {
            let mut fit_row = div()
                .w_full()
                .min_w_0()
                .pt_2()
                .border_t_1()
                .border_color(cx.theme().border)
                .flex()
                .items_center()
                .flex_wrap()
                .gap_2()
                .child(muted(
                    format!("speech-card-{key}-for-lang"),
                    for_your_languages_label(dedup_langs.len(), cx),
                    cx,
                ));
            if let Some(score) = avg_fit {
                let (score_text, color) = fit_score_display(score, locale, cx);
                fit_row = fit_row.child(
                    text_line(format!("speech-card-{key}-score"), Role::Label, score_text)
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_role(TextRole::Caption)
                        .text_color(color),
                );
            }
            for (index, lang) in dedup_langs.iter().enumerate() {
                let (tone, badge_label) = language_score_badge_parts(row, lang, cx);
                fit_row = fit_row.child(
                    div()
                        .id(format!("speech-card-{key}-lang-{index}"))
                        .spoken(Role::Label, badge_label.clone())
                        .child(kit::badge(tone, badge_label, cx)),
                );
            }
            fit_row
        });

        // Standalone pull failure / cancellation & removal outcome
        let pull_feedback = match pull {
            Some(PullState::Failed(msg)) => Some(kit::status_line(
                format!("speech-card-{key}-pull-result"),
                StatusKind::Failed,
                msg.words_in(i18n::locale(cx)),
                cx,
            )),
            Some(PullState::Cancelled) => Some(kit::status_line(
                format!("speech-card-{key}-pull-result"),
                StatusKind::Info,
                i18n::fmt(Key::SpeechModelsPullCancelled, &[("model", &name)], cx),
                cx,
            )),
            _ => None,
        };
        let remove_feedback = removal.map(|(kind, msg)| {
            kit::status_line(
                format!("speech-card-{key}-remove-result"),
                *kind,
                msg.clone(),
                cx,
            )
        });

        div()
            .w_full()
            .min_w_0()
            .p_3()
            .rounded(cx.theme().radius)
            .border_1()
            .border_color(if in_use {
                cx.theme().primary
            } else {
                cx.theme().border
            })
            .bg(cx.theme().background)
            .when(dimmed, |card| card.opacity(0.75))
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .items_start()
                    .justify_between()
                    .flex_wrap()
                    .gap_2()
                    .child(
                        kit::stack()
                            .flex_1()
                            .min_w_0()
                            .gap_1()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .flex_wrap()
                                    .gap_2()
                                    .child(
                                        text_line(
                                            format!("speech-card-{key}-name"),
                                            Role::Label,
                                            name,
                                        )
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_role(TextRole::Body),
                                    )
                                    .child(badges),
                            )
                            .children(license_line)
                            .when(corrupt, |col| {
                                col.child(kit::status_line(
                                    format!("speech-card-{key}-damaged"),
                                    StatusKind::Failed,
                                    i18n::t(Key::SpeechModelsDamagedNote, cx),
                                    cx,
                                ))
                            }),
                    )
                    .child(actions),
            )
            .children(pull_progress_bar)
            .child(metrics)
            .children(lang_fit_row)
            .children(pull_feedback)
            .children(remove_feedback)
    }

    /// Checks whether `active_text_embedding` names a valid configured remote HTTP
    /// search provider (matching `render_search_model`'s exact eligibility check,
    /// including local-ID collision exclusion).
    pub(super) fn has_valid_remote_search_provider(
        &self,
        local_rows: &[&ModelRow],
        active: &str,
        cx: &App,
    ) -> bool {
        let config = self.state.read(cx).config();
        let providers = self.search_providers.read(cx);
        providers.rows().filter(|row| row.http).any(|row| {
            row.id == active
                && !local_rows.iter().any(|local| local.id == row.id)
                && !broscribe_core::config::is_retired_model(ROLE_TEXT_EMBEDDING, &row.id)
                && super::providers::http_configured(config.provider(&row.id))
                && broscribe_core::config::SearchDestination::remote(&row.name, config, &row.id)
                    .and_then(|dest| dest.preview().ok())
                    .and_then(|preview| preview.label)
                    .is_some()
        })
    }

    /// Synthetic "Off" row and remote/unavailable search notes for the
    /// `text_embedding` helper category.
    pub(super) fn render_helper_search_header(
        &self,
        local_rows: &[&ModelRow],
        busy: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let active = self.state.read(cx).config().profile.text_embedding.clone();
        let is_off = is_text_embedding_off(&active);
        let is_local = local_rows.iter().any(|r| r.id == active);
        let (providers_loaded, providers_failed) = {
            let providers = self.search_providers.read(cx);
            (providers.is_loaded(), providers.has_error())
        };
        let is_checking_remote = !is_off && !is_local && !providers_loaded;
        let is_lookup_failed = !is_off && !is_local && providers_loaded && providers_failed;
        let is_valid_remote = !is_off
            && !is_local
            && providers_loaded
            && !providers_failed
            && self.has_valid_remote_search_provider(local_rows, &active, cx);
        let is_unresolved =
            !is_off && !is_local && providers_loaded && !providers_failed && !is_valid_remote;
        let busy_reason = i18n::t(Key::SpeechModelsBusyWait, cx);

        let off_row = div()
            .w_full()
            .min_w_0()
            .py_1()
            .flex()
            .items_center()
            .justify_between()
            .flex_wrap()
            .gap_2()
            .child(
                kit::stack()
                    .flex_1()
                    .min_w_0()
                    .gap_0p5()
                    .child(
                        text_line(
                            "model-text_embedding-off-name",
                            Role::Label,
                            i18n::t(Key::SpeechModelsSearchOff, cx),
                        )
                        .font_weight(gpui::FontWeight::MEDIUM),
                    )
                    .child(muted(
                        "model-text_embedding-off-desc",
                        i18n::t(Key::SpeechModelsSearchOffDesc, cx),
                        cx,
                    )),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .flex_wrap()
                    .gap_1p5()
                    .child(muted(
                        "model-text_embedding-off-builtin",
                        i18n::t(Key::SpeechModelsBuiltIn, cx),
                        cx,
                    ))
                    .when(is_off, |actions| {
                        actions.child(
                            text_line(
                                "model-text_embedding-off-active",
                                Role::Label,
                                i18n::t(Key::SpeechModelsInUse, cx),
                            )
                            .text_role(TextRole::Caption),
                        )
                    })
                    .when(!is_off, |actions| {
                        let off_focus = self.speech_card_focus(
                            ROLE_TEXT_EMBEDDING,
                            SpeechCardFocusKind::SearchOff,
                            cx,
                        );
                        actions.child(
                            Button::new("model-text_embedding-off-action")
                                .small()
                                .label(i18n::t(Key::SpeechModelsUse, cx))
                                .accessibility_label(i18n::t(
                                    Key::SpeechModelsSearchOffActionAria,
                                    cx,
                                ))
                                .track_focus(&off_focus)
                                .map(|b| kit::disable_with_reason(b, busy, busy_reason, cx))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if this.model_actions_busy(cx) {
                                        return;
                                    }
                                    this.use_model(
                                        ROLE_TEXT_EMBEDDING.into(),
                                        TEXT_EMBEDDING_OFF.into(),
                                        false,
                                        None,
                                        cx,
                                    );
                                })),
                        )
                    }),
            );

        kit::stack()
            .w_full()
            .min_w_0()
            .gap_1()
            .child(kit::focus_target(off_row))
            .when(is_checking_remote, |col| {
                col.child(kit::status_line(
                    "settings-helper-search-checking",
                    StatusKind::Pending,
                    i18n::t(Key::SpeechModelsSearchCheckingNote, cx),
                    cx,
                ))
            })
            .when(is_lookup_failed, |col| {
                col.child(kit::status_line(
                    "settings-helper-search-lookup-failed",
                    StatusKind::Failed,
                    i18n::t(Key::SpeechModelsSearchLookupFailed, cx),
                    cx,
                ))
            })
            .when(is_valid_remote, |col| {
                col.child(muted(
                    "settings-helper-search-remote",
                    i18n::t(Key::SpeechModelsSearchRemoteNote, cx),
                    cx,
                ))
            })
            .when(is_unresolved, |col| {
                col.child(kit::status_line(
                    "settings-helper-search-unavailable",
                    StatusKind::Attention,
                    i18n::t(Key::SpeechModelsSearchUnavailableNote, cx),
                    cx,
                ))
            })
    }

    /// Orphaned model directories section (shown when orphans exist, enumeration
    /// failed, or a removal outcome targets an ID no longer in `list.rows`).
    pub(super) fn render_orphaned_models_section(
        &self,
        list: &ModelsList,
        busy: bool,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let catalog = self.state.read(cx).model_catalog().read(cx);
        let removing = catalog.removing().map(str::to_owned);
        let orphan_removal = catalog.removal().and_then(|(removed_id, result)| {
            (!list.rows.iter().any(|r| r.id == *removed_id))
                .then(|| (result.kind, result.words_in(i18n::locale(cx))))
        });
        if list.orphaned_models.is_empty()
            && list.orphaned_models_error.is_none()
            && orphan_removal.is_none()
        {
            return None;
        }
        let locale = i18n::locale(cx);
        let busy_reason = i18n::t(Key::SpeechModelsBusyWait, cx);
        let mut group = kit::stack()
            .w_full()
            .min_w_0()
            .gap_1()
            .mt_2()
            .child(crate::ui::subheading(
                "settings-orphaned-models",
                i18n::t(Key::SpeechModelsOrphansTitle, cx),
            ))
            .child(muted(
                "settings-orphaned-models-note",
                i18n::t(Key::SpeechModelsOrphansNote, cx),
                cx,
            ));

        // The CLI diagnostic may include a private directory path.
        if list.orphaned_models_error.is_some() {
            group = group.child(
                kit::status_line(
                    "settings-orphaned-models-error",
                    StatusKind::Attention,
                    i18n::t(Key::SpeechModelsOrphansFailed, cx),
                    cx,
                )
                .w_full(),
            );
        }

        for (index, orphan) in list.orphaned_models.iter().enumerate() {
            if index > 0 {
                group = group.child(div().w_full().border_t_1().border_color(cx.theme().border));
            }
            let orphan_id = orphan.id.clone();
            let opener = self.speech_card_focus(&orphan_id, SpeechCardFocusKind::OrphanDelete, cx);
            let fallback = self.models_reveal_focus.clone();
            let is_removing = removing.as_deref() == Some(orphan.id.as_str());
            let action = if is_removing {
                kit::status_line(
                    format!("orphan-state-{}", orphan.id),
                    StatusKind::Pending,
                    i18n::t(Key::SpeechModelsDeleting, cx),
                    cx,
                )
                .into_any_element()
            } else {
                Button::new(format!("orphan-remove-{}", orphan.id))
                    .ghost()
                    .small()
                    .label(i18n::t(Key::SpeechModelsDelete, cx))
                    .accessibility_label(i18n::fmt(
                        Key::SpeechModelsDeleteModel,
                        &[("model", &orphan.id)],
                        cx,
                    ))
                    .track_focus(&opener)
                    .map(|b| kit::disable_with_reason(b, busy, busy_reason, cx))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.confirm_orphan_removal(
                            orphan_id.clone(),
                            opener.clone(),
                            fallback.clone(),
                            window,
                            cx,
                        );
                    }))
                    .into_any_element()
            };
            group = group.child(kit::focus_target(
                div()
                    .w_full()
                    .min_w_0()
                    .py_1()
                    .flex()
                    .items_center()
                    .justify_between()
                    .flex_wrap()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .flex_wrap()
                            .gap_2()
                            .min_w_0()
                            .child(
                                text_line(
                                    format!("orphan-name-{}", orphan.id),
                                    Role::Label,
                                    orphan.id.clone(),
                                )
                                .font_family(cx.theme().mono_font_family.clone())
                                .text_role(TextRole::Caption),
                            )
                            .when_some(orphan.disk_bytes, |el, size| {
                                el.child(muted(
                                    format!("orphan-size-{}", orphan.id),
                                    crate::ui::format::bytes_in(locale, size),
                                    cx,
                                ))
                            }),
                    )
                    .child(action),
            ));
        }

        if let Some((kind, msg)) = orphan_removal {
            group = group.child(kit::status_line(
                "settings-orphaned-removal-result",
                kind,
                msg,
                cx,
            ));
        }

        Some(group)
    }

    /// Disk usage summary + localized Show folder button.
    pub(super) fn render_models_disk_footer(
        &self,
        list: &ModelsList,
        cx: &mut Context<Self>,
    ) -> Div {
        let locale = i18n::locale(cx);
        let (loaded, has_error) = {
            let catalog = self.state.read(cx).model_catalog().read(cx);
            (catalog.loaded(), catalog.error().is_some())
        };
        let disk_summary = (loaded && !has_error).then(|| {
            let (total, has_unmeasured) = measured_models_disk_usage(list);
            let size_str = crate::ui::format::bytes_in(locale, total);
            let disk_text = if has_unmeasured {
                i18n::fmt(
                    Key::SpeechModelsDiskUsageAtLeast,
                    &[("size", &size_str)],
                    cx,
                )
            } else {
                i18n::fmt(Key::SpeechModelsDiskUsage, &[("size", &size_str)], cx)
            };
            muted("settings-models-disk-usage", disk_text, cx)
                .min_w_0()
                .max_w_full()
                .whitespace_normal()
        });
        let models_dir = list.models_dir.clone();
        let data_dir = self.state.read(cx).paths().data_dir.clone();
        let reveal_label = i18n::reveal_label(NativePlatform::host_platform(), cx);

        div()
            .w_full()
            .min_w_0()
            .mt_2()
            .flex()
            .items_center()
            .justify_between()
            .flex_wrap()
            .gap_2()
            .children(disk_summary)
            .child(
                Button::new("settings-models-reveal")
                    .ghost()
                    .small()
                    .label(reveal_label)
                    .track_focus(&self.models_reveal_focus)
                    .on_click(move |_, _, cx| {
                        let path = models_dir
                            .as_ref()
                            .filter(|p| p.exists())
                            .cloned()
                            .unwrap_or_else(|| data_dir.clone());
                        cx.reveal_path(&path);
                    }),
            )
    }

    pub(super) fn confirm_orphan_removal(
        &mut self,
        id: String,
        opener: FocusHandle,
        fallback_focus: FocusHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let settings = cx.weak_entity();
        let folder = id.clone();
        kit::confirm_dialog(
            opener,
            window,
            cx,
            move |cx| {
                let mut spec = kit::ConfirmSpec::new(
                    kit::confirm_line(
                        "remove-orphan-title",
                        i18n::fmt(Key::SpeechModelsOrphanDeleteTitle, &[("id", &folder)], cx),
                    ),
                    "remove-orphan-confirm",
                    "remove-orphan-actions",
                    "remove-orphan-cancel",
                    kit::confirm_line(
                        "remove-orphan-accept",
                        i18n::t(Key::SpeechModelsOrphanDeleteAccept, cx),
                    ),
                );
                spec.irreversible = true;
                spec.success_focus = Some(fallback_focus.clone());
                spec.caveat = Some(kit::confirm_line(
                    "remove-orphan-caveat",
                    i18n::t(Key::SpeechModelsOrphanDeleteCaveat, cx),
                ));
                Some(spec)
            },
            |_, _| true,
            move |_, cx| {
                let _ = settings.update(cx, |this, cx| this.remove_model(id.clone(), cx));
                true
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model_catalog::{ModelRow, OrphanedModelRow, parse_models_list};
    use crate::views::settings::tests::{
        TestCli, click_button, draw_twice, settings_root_window_with,
    };
    use gpui::TestAppContext;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn sample_asr_row(id: &str, name: &str) -> ModelRow {
        ModelRow {
            id: id.into(),
            display_name: Some(name.into()),
            roles: vec![ROLE_ASR.into()],
            runtime: "whisper".into(),
            runtime_label: Some("whisper.cpp · GGML".into()),
            accuracy: Some(4),
            speed: Some(3),
            language_scores: [("pt".into(), 5), ("en".into(), 5)].into_iter().collect(),
            score_proxy_note: None,
            is_built_in: false,
            live_model: None,
            license: "MIT".into(),
            license_verified: true,
            bytes: 500_000_000,
            disk_bytes: Some(500_000_000),
            state: "installed".into(),
            active_for: Vec::new(),
            accepts_hotwords: Some(true),
            download_hosts: vec!["huggingface.co".into()],
            languages: vec!["*".into()],
            language_choices: Some(vec!["en".into(), "pt".into()]),
            has_model_files: true,
            platforms: vec!["macos".into(), "linux".into(), "windows".into()],
            platform_supported: true,
        }
    }

    #[test]
    fn p5_4_recommended_speech_model_skips_unsupported_active() {
        let mut unsupported_top = sample_asr_row("unsupported-top", "Unsupported Top");
        unsupported_top.platform_supported = false;
        unsupported_top.bytes = 100_000_000;

        let mut supported_second = sample_asr_row("supported-second", "Supported Second");
        supported_second.bytes = 400_000_000;

        let candidates = vec![&unsupported_top, &supported_second];
        let langs = vec!["pt-BR".to_owned()];
        let ranked = rank_speech_models(&candidates, &langs);
        assert_eq!(ranked[0].id, "unsupported-top");
        assert_eq!(
            recommended_speech_model(&ranked, &langs),
            Some("supported-second")
        );
        assert_eq!(recommended_speech_model(&ranked, &[]), None);
    }

    #[test]
    fn p5_4_disk_usage_sums_only_disk_bytes_skips_builtins_and_flags_unmeasured() {
        let mut builtin = sample_asr_row("webrtc-vad", "WebRTC VAD");
        builtin.roles = vec![ROLE_VAD.into()];
        builtin.is_built_in = true;
        builtin.bytes = 12_345;
        builtin.disk_bytes = Some(99_999);

        let mut partial = sample_asr_row("partial-asr", "Partial");
        partial.state = "missing".into();
        partial.has_model_files = true;
        partial.bytes = 900_000_000;
        partial.disk_bytes = None;

        let installed = sample_asr_row("ok-asr", "OK");

        let list = ModelsList {
            rows: vec![builtin, installed, partial],
            orphaned_models: vec![OrphanedModelRow {
                id: "old-retired".into(),
                disk_bytes: Some(25_000_000),
            }],
            ..ModelsList::default()
        };
        let (total, unmeasured) = measured_models_disk_usage(&list);
        // Must exclude built-in and never substitute partial.bytes (900 MB).
        assert_eq!(total, 525_000_000);
        assert!(unmeasured);

        // Once every on-disk model and orphan has measured disk_bytes, unmeasured is false.
        let mut clean = list;
        clean.rows[2].disk_bytes = Some(10_000_000);
        assert_eq!(measured_models_disk_usage(&clean), (535_000_000, false));

        // Orphan enumeration error marks usage unmeasured.
        clean.orphaned_models_error = Some("permission denied".into());
        assert_eq!(measured_models_disk_usage(&clean), (535_000_000, true));
    }

    #[gpui::test]
    fn p5_4_active_banner_5s_test_timing_cancel_and_error_states(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let test_calls = Arc::new(AtomicUsize::new(0));
        let calls_c = Arc::clone(&test_calls);
        let listing = serde_json::json!({
            "models_dir": dir.path().join("models").display().to_string(),
            "models": [{
                "id": "parakeet-tdt-0.6b-v3",
                "display_name": "Parakeet TDT",
                "roles": ["asr"],
                "runtime": "onnx",
                "runtime_label": "ONNX · int8",
                "accuracy": 4,
                "speed": 5,
                "bytes": 456_000_000,
                "disk_bytes": 456_000_000,
                "state": "installed",
                "active_for": ["asr"],
                "languages": ["en", "pt"],
                "license": "CC-BY-4.0",
                "license_verified": true
            }]
        });
        let list_for_cli = listing.clone();
        let cli = TestCli::fake(move |req, _| {
            let full = req.full_joined();
            if full.contains("setup try --model-example --asr-only") {
                calls_c.fetch_add(1, Ordering::SeqCst);
                return Ok(serde_json::json!({
                    "model": "parakeet-tdt-0.6b-v3",
                    "transcript": "synthetic five second sample",
                    "transcribe_ms": 620
                }));
            }
            if full.contains("providers list") {
                return Ok(serde_json::json!({"providers": []}));
            }
            if full.contains("models list") {
                return Ok(list_for_cli.clone());
            }
            Ok(serde_json::json!({}))
        });

        let mut cfg = Config::default();
        cfg.profile.asr = "parakeet-tdt-0.6b-v3".into();
        let (_, view, vcx) = settings_root_window_with(cx, dir.path(), cfg, cli);
        vcx.update(|window, cx| {
            view.update(cx, |this, cx| {
                this.set_page(SettingsPage::SpeechModels, window, cx);
                let list = parse_models_list(&listing);
                assert_eq!(list.models_dir, Some(dir.path().join("models")));
                this.state
                    .read(cx)
                    .model_catalog()
                    .clone()
                    .update(cx, |c, cx| c.set_list_for_tests(list, cx));
            });
        });
        vcx.run_until_parked();
        draw_twice(vcx);

        click_button(vcx, "settings-speech-test");
        vcx.run_until_parked();
        draw_twice(vcx);
        assert_eq!(test_calls.load(Ordering::SeqCst), 1);
        vcx.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let (role, text) = tree.read(tree.find("settings-speech-test-result"));
            assert_eq!(role, "Status");
            assert!(text.contains("synthetic five second sample"), "{text}");
            assert!(text.contains("0.6 s"), "{text}");
        });

        // Running state shows Testing… and Cancel button; Cancelled & Done(Err) render cleanly.
        vcx.update(|window, cx| {
            view.update(cx, |this, cx| {
                this.state
                    .read(cx)
                    .model_catalog()
                    .clone()
                    .update(cx, |c, cx| {
                        c.set_asr_test_for_tests(
                            AsrTestState::Running {
                                model: "parakeet-tdt-0.6b-v3".into(),
                            },
                            cx,
                        );
                    });
            });
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(!tree.all("settings-speech-test-cancel").is_empty());
            assert!(!tree.all("settings-speech-test-running").is_empty());
        });
        vcx.update(|window, cx| {
            view.update(cx, |this, cx| {
                this.state
                    .read(cx)
                    .model_catalog()
                    .clone()
                    .update(cx, |c, cx| {
                        c.set_asr_test_for_tests(AsrTestState::Cancelled, cx);
                    });
            });
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let (_, text) = tree.read(tree.find("settings-speech-test-result"));
            assert!(text.contains("canceled"), "{text}");
        });
        vcx.update(|window, cx| {
            view.update(cx, |this, cx| {
                this.state
                    .read(cx)
                    .model_catalog()
                    .clone()
                    .update(cx, |c, cx| {
                        c.set_asr_test_for_tests(
                            AsrTestState::Done(Err(crate::jobs::CliError::answered(
                                "synthetic",
                                "Model could not load.",
                            ))),
                            cx,
                        );
                    });
            });
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let (role, text) = tree.read(tree.find("settings-speech-test-result"));
            assert_eq!(role, "Alert");
            assert!(text.contains("Model could not load."), "{text}");
            crate::i18n::apply_locale(crate::i18n::Locale::FrFr, cx);
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let (_, text) = tree.read(tree.find("settings-speech-test-result"));
            assert_eq!(
                text,
                crate::i18n::t(crate::i18n::Key::FeedbackCauseRefusal, cx)
            );
        });
    }

    #[gpui::test]
    fn p5_4_speech_cards_filters_unmeasured_badges_and_hidden_feedback(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let listing = serde_json::json!({
            "models": [
                {
                    "id": "fast-eu",
                    "display_name": "Fast European",
                    "roles": ["asr"],
                    "runtime": "onnx",
                    "runtime_label": "ONNX · int8",
                    "accuracy": 4,
                    "speed": 5,
                    "language_scores": {"pt": 5},
                    "bytes": 456_000_000,
                    "disk_bytes": 456_000_000,
                    "state": "installed",
                    "active_for": ["asr"],
                    "languages": ["pt", "en"],
                    "license": "CC-BY-4.0",
                    "license_verified": true
                },
                {
                    "id": "balanced",
                    "display_name": "Balanced",
                    "roles": ["asr"],
                    "runtime": "whisper",
                    "runtime_label": "whisper.cpp · GGML",
                    "accuracy": 4,
                    "speed": 3,
                    "language_scores": {"pt": 5},
                    "bytes": 1_500_000_000,
                    "state": "missing",
                    "languages": ["*"],
                    "license": "MIT",
                    "license_verified": true
                },
                {
                    "id": "custom-unmeasured",
                    "display_name": "Custom Unmeasured",
                    "roles": ["asr"],
                    "runtime": "onnx",
                    "bytes": 100_000_000,
                    "state": "missing",
                    "languages": ["*"],
                    "license": "Apache-2.0",
                    "license_verified": true
                }
            ]
        });
        let list_for_cli = listing.clone();
        let cli = TestCli::fake(move |req, _| {
            if req.full_joined().contains("models list") {
                return Ok(list_for_cli.clone());
            }
            Ok(serde_json::json!({}))
        });

        let mut cfg = Config::default();
        cfg.profile.asr = "fast-eu".into();
        cfg.default_language = Some("pt-BR".into());
        let (_, view, vcx) = settings_root_window_with(cx, dir.path(), cfg, cli);
        vcx.update(|window, cx| {
            view.update(cx, |this, cx| {
                this.set_page(SettingsPage::SpeechModels, window, cx);
                let list = parse_models_list(&listing);
                this.state
                    .read(cx)
                    .model_catalog()
                    .clone()
                    .update(cx, |c, cx| c.set_list_for_tests(list, cx));
            });
        });
        vcx.run_until_parked();
        draw_twice(vcx);

        // On All: custom-unmeasured omits accuracy/speed meters and shows PT unmeasured badge.
        vcx.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(!tree.all("speech-card-fast-eu-accuracy").is_empty());
            assert!(
                tree.all("speech-card-custom-unmeasured-accuracy")
                    .is_empty()
            );
            assert!(tree.all("speech-card-custom-unmeasured-speed").is_empty());
            assert!(tree.nodes.iter().any(|n| n.name == "PT unmeasured"));
            let (_, summary) = tree.read(tree.find("settings-speech-languages-summary"));
            assert!(summary.contains("Portuguese"), "{summary}");
        });

        // Recommended filter shows both qualifying models (fast-eu + balanced), hides custom-unmeasured.
        click_button(vcx, "settings-speech-filter-recommended");
        draw_twice(vcx);
        vcx.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(!tree.all("speech-card-fast-eu-name").is_empty());
            assert!(!tree.all("speech-card-balanced-name").is_empty());
            assert!(tree.all("speech-card-custom-unmeasured-name").is_empty());
        });

        // Downloaded filter hides balanced; a failed pull on balanced still surfaces via hidden-feedback.
        vcx.update(|window, cx| {
            view.update(cx, |this, cx| {
                this.models.filter = SpeechModelFilter::Downloaded;
                this.state
                    .read(cx)
                    .model_catalog()
                    .clone()
                    .update(cx, |c, cx| {
                        c.pulls_mut_for_tests().insert(
                            "balanced".into(),
                            PullState::Failed(crate::model_catalog::DownloadFailure::new(
                                "Balanced",
                                crate::jobs::CliError::answered(
                                    "synthetic",
                                    "Network unreachable.",
                                ),
                            )),
                        );
                        cx.notify();
                    });
                cx.notify();
            });
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(tree.all("speech-card-balanced-name").is_empty());
            let (role, msg) = tree.read(tree.find("settings-speech-hidden-feedback-balanced"));
            assert_eq!(role, "Alert");
            assert!(msg.contains("Balanced"), "{msg}");
            assert!(msg.contains("Network unreachable."), "{msg}");
        });
    }

    #[gpui::test]
    fn unused_folder_scan_failure_hides_the_diagnostic_in_every_language(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let cli = TestCli::fake(|req, _| {
            if req.full_joined().contains("models list") {
                return Ok(serde_json::json!({
                    "models": [],
                    "orphaned_models": [],
                    "orphaned_models_error": "Access denied: /synthetic/private/models"
                }));
            }
            Ok(serde_json::json!({}))
        });
        let (_, view, vcx) = settings_root_window_with(cx, dir.path(), Config::default(), cli);
        vcx.update(|window, cx| {
            view.update(cx, |this, cx| {
                this.set_page(SettingsPage::SpeechModels, window, cx);
                this.models.advanced = true;
            });
        });
        vcx.run_until_parked();
        for locale in Locale::ALL {
            vcx.update(|_, cx| i18n::apply_locale(locale, cx));
            draw_twice(vcx);
            vcx.update(|window, cx| {
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                assert!(!tree.nodes.iter().any(|n| n.name.contains("/synthetic/")));
                assert_eq!(
                    tree.read(tree.find("settings-orphaned-models-error")).1,
                    i18n::t_in(locale, Key::SpeechModelsOrphansFailed)
                );
            });
        }
    }

    #[gpui::test]
    fn p5_4_helper_categories_builtin_vad_live_readonly_search_off_and_orphans(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("cli.log");
        let log_for_cli = log.clone();
        let listing = serde_json::json!({
            "models_dir": dir.path().join("models").display().to_string(),
            "models": [
                {
                    "id": "silero-vad-v5",
                    "display_name": "Silero VAD",
                    "roles": ["vad"],
                    "runtime": "onnx",
                    "bytes": 2_000_000,
                    "disk_bytes": 2_000_000,
                    "state": "installed",
                    "active_for": ["vad"],
                    "license": "MIT",
                    "license_verified": true
                },
                {
                    "id": "webrtc-vad",
                    "display_name": "WebRTC VAD",
                    "roles": ["vad"],
                    "runtime": "builtin",
                    "is_built_in": true,
                    "bytes": 0,
                    "state": "installed",
                    "has_model_files": false,
                    "license": "BSD-3-Clause",
                    "license_verified": true
                },
                {
                    "id": "live-preview-model",
                    "display_name": "Live Preview",
                    "roles": ["live"],
                    "runtime": "onnx",
                    "bytes": 27_000_000,
                    "disk_bytes": 27_000_000,
                    "state": "installed",
                    "license": "MIT",
                    "license_verified": true
                },
                {
                    "id": "multilingual-e5-small",
                    "display_name": "Multilingual E5",
                    "roles": ["text_embedding"],
                    "runtime": "rten",
                    "bytes": 118_000_000,
                    "disk_bytes": 118_000_000,
                    "state": "installed",
                    "active_for": ["text_embedding"],
                    "license": "MIT",
                    "license_verified": true
                }
            ],
            "orphaned_models": [
                { "id": "retired-whisper-base", "disk_bytes": 140_000_000 }
            ]
        });
        let after_orphan_removed = {
            let mut v = listing.clone();
            v["orphaned_models"] = serde_json::json!([]);
            v
        };
        let list_c = listing.clone();
        let after_c = after_orphan_removed.clone();
        let cli = TestCli::fake(move |req, _| {
            let full = req.full_joined();
            if full.contains("models remove") {
                std::fs::write(&log_for_cli, &full).unwrap();
                return Ok(serde_json::json!({"removed": true}));
            }
            if full.contains("providers list") {
                return Ok(serde_json::json!({"providers": []}));
            }
            if full.contains("models list") {
                return Ok(if log_for_cli.exists() {
                    after_c.clone()
                } else {
                    list_c.clone()
                });
            }
            Ok(serde_json::json!({}))
        });

        let mut cfg = Config::default();
        cfg.profile.text_embedding = "unresolved-search-id".into();
        let (_, view, vcx) = settings_root_window_with(cx, dir.path(), cfg, cli);
        vcx.update(|window, cx| {
            view.update(cx, |this, cx| {
                this.set_page(SettingsPage::SpeechModels, window, cx);
                this.models.advanced = true;
                let list = parse_models_list(&listing);
                this.state
                    .read(cx)
                    .model_catalog()
                    .clone()
                    .update(cx, |c, cx| c.set_list_for_tests(list, cx));
            });
        });
        vcx.run_until_parked();
        draw_twice(vcx);

        vcx.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            // Built-in WebRTC VAD: shows "Built in" + Use action, never Delete or "0 B".
            assert_eq!(
                tree.read(tree.find("model-vad-webrtc-vad-state")).1,
                "Built in"
            );
            assert!(tree.all("model-vad-webrtc-vad-size").is_empty());
            assert!(!tree.all("model-vad-webrtc-vad-action").is_empty());
            assert!(tree.all("model-vad-webrtc-vad-remove").is_empty());
            // Live role is read-only (installed -> no Use action button).
            assert!(tree.all("model-live-live-preview-model-action").is_empty());
            // Search category shows synthetic Off row + unavailable notice for unresolved ID.
            assert!(!tree.all("model-text_embedding-off-action").is_empty());
            assert!(!tree.all("settings-helper-search-unavailable").is_empty());
            // Orphan row displays folder ID (not "Unnamed model") and disk usage footer renders.
            assert_eq!(
                tree.read(tree.find("orphan-name-retired-whisper-base")).1,
                "retired-whisper-base"
            );
            assert!(!tree.all("settings-models-disk-usage").is_empty());
            assert!(!tree.all("settings-models-reveal").is_empty());
        });

        // Scroll to AdvancedModels and confirm orphan removal via orphan-specific dialog.
        vcx.update(|window, cx| {
            view.update(cx, |this, _| {
                this.page_scroll
                    .scroll_to_top_of_item(SpeechModelsCard::AdvancedModels.scroll_index());
                window.refresh();
            });
        });
        draw_twice(vcx);
        click_button(vcx, "orphan-remove-retired-whisper-base");
        for locale in [Locale::PtBr, Locale::FrFr, Locale::EnUs] {
            vcx.update(|_, cx| i18n::apply_locale(locale, cx));
            draw_twice(vcx);
            vcx.update(|window, cx| {
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                let title = i18n::fmt_in(
                    locale,
                    Key::SpeechModelsOrphanDeleteTitle,
                    &[("id", "retired-whisper-base")],
                );
                assert!(
                    tree.nodes
                        .iter()
                        .any(|n| n.role == "AlertDialog" && n.name == title)
                );
                assert_eq!(
                    tree.read(tree.find("remove-orphan-caveat")).1,
                    i18n::t_in(locale, Key::SpeechModelsOrphanDeleteCaveat)
                );
                assert_eq!(
                    tree.read(tree.find("remove-orphan-accept")).1,
                    i18n::t_in(locale, Key::SpeechModelsOrphanDeleteAccept)
                );
            });
        }
        // Escape closes the orphan confirmation without deleting.
        vcx.simulate_keystrokes("escape");
        draw_twice(vcx);
        assert!(!log.exists());
        click_button(vcx, "orphan-remove-retired-whisper-base");
        click_button(vcx, "remove-orphan-accept");
        vcx.run_until_parked();
        draw_twice(vcx);
        assert!(
            std::fs::read_to_string(&log)
                .unwrap()
                .contains("models remove --yes -- retired-whisper-base")
        );
        vcx.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let (_, feedback) = tree.read(tree.find("settings-orphaned-removal-result"));
            assert!(feedback.contains("retired-whisper-base"), "{feedback}");
            assert!(!feedback.contains("Unnamed model"), "{feedback}");
            // Post-deletion focus returns to the surviving reveal button.
            assert!(
                gpui::base::test_support::snapshots(window)
                    .into_iter()
                    .any(|node| {
                        node.path()
                            .last()
                            .is_some_and(|part| part.to_string() == "settings-models-reveal")
                            && node.focused() == Some(true)
                    }),
                "orphan deletion must restore focus to settings-models-reveal"
            );
        });
    }

    #[gpui::test]
    fn p5_4_remote_search_provider_loads_on_transcription_and_shows_active_note(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let listing = serde_json::json!({
            "models": [{
                "id": "multilingual-e5-small",
                "display_name": "Multilingual E5",
                "roles": ["text_embedding"],
                "runtime": "rten",
                "bytes": 118_000_000,
                "state": "missing",
                "license": "MIT",
                "license_verified": true
            }]
        });
        let list_c = listing.clone();
        let fail_providers = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let fail_providers_c = fail_providers.clone();
        let cli = TestCli::fake(move |req, _| {
            let full = req.full_joined();
            if full.contains("providers list") {
                if fail_providers_c.load(std::sync::atomic::Ordering::SeqCst) {
                    return Err(crate::jobs::CliError::new(
                        "failed",
                        "temporary provider lookup failure",
                    ));
                }
                return Ok(serde_json::json!({
                    "providers": [{
                        "id": "openai",
                        "name": "OpenAI",
                        "purpose": "text_embedding",
                        "runtime": "openai-compatible-http",
                        "enabled": true,
                        "consented": true,
                        "has_key": true
                    }]
                }));
            }
            if full.contains("models list") {
                return Ok(list_c.clone());
            }
            Ok(serde_json::json!({}))
        });

        let mut cfg = Config::default();
        cfg.profile.text_embedding = "openai".into();
        let prov = broscribe_core::config::ProviderConfig {
            enabled: true,
            consented_at: Some(broscribe_core::schema::now()),
            base_url: Some("https://api.example.test/v1".into()),
            model: Some("text-embedding-3-small".into()),
        };
        cfg.providers.insert("openai".into(), prov);

        let (_, view, vcx) = settings_root_window_with(cx, dir.path(), cfg, cli);
        vcx.update(|window, cx| {
            view.update(cx, |this, cx| {
                this.set_page(SettingsPage::SpeechModels, window, cx);
                this.models.advanced = true;
                let list = parse_models_list(&listing);
                this.state
                    .read(cx)
                    .model_catalog()
                    .clone()
                    .update(cx, |c, cx| c.set_list_for_tests(list, cx));
            });
        });
        vcx.run_until_parked();
        draw_twice(vcx);

        // First lookup failed: surface localized failure feedback instead of staying silent.
        vcx.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(
                !tree.all("settings-helper-search-lookup-failed").is_empty(),
                "failed provider lookup must surface localized lookup-failure feedback"
            );
            assert!(
                tree.all("settings-helper-search-remote").is_empty()
                    && tree.all("settings-helper-search-unavailable").is_empty(),
                "failed lookup must not misclassify as remote-active or unavailable"
            );
        });

        // Leaving and re-entering Speech models retries the failed provider lookup and recovers.
        fail_providers.store(false, std::sync::atomic::Ordering::SeqCst);
        vcx.update(|window, cx| {
            view.update(cx, |this, cx| {
                this.set_page(SettingsPage::General, window, cx);
                this.set_page(SettingsPage::SpeechModels, window, cx);
            });
        });
        vcx.run_until_parked();
        draw_twice(vcx);

        vcx.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(
                !tree.all("settings-helper-search-remote").is_empty(),
                "valid configured remote search provider must recover to remote-active note on Transcription"
            );
            assert!(
                tree.all("settings-helper-search-lookup-failed").is_empty()
                    && tree.all("settings-helper-search-unavailable").is_empty(),
                "recovered remote search provider must clear lookup-failure and unavailable notes"
            );
        });
    }

    #[gpui::test]
    fn p5_4_card_cancel_unverified_use_delete_gating_and_focus_restoration(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let remove_log = dir.path().join("remove.log");
        let remove_log_c = remove_log.clone();
        let listing = serde_json::json!({
            "models": [
                {
                    "id": "active-asr",
                    "display_name": "Active ASR",
                    "roles": ["asr"],
                    "runtime": "onnx",
                    "bytes": 400_000_000,
                    "disk_bytes": 400_000_000,
                    "state": "installed",
                    "active_for": ["asr"],
                    "has_model_files": true,
                    "license": "MIT",
                    "license_verified": true
                },
                {
                    "id": "inactive-removable",
                    "display_name": "Inactive Removable",
                    "roles": ["asr"],
                    "runtime": "whisper",
                    "bytes": 300_000_000,
                    "disk_bytes": 300_000_000,
                    "state": "installed",
                    "has_model_files": true,
                    "license": "Custom-Unverified",
                    "license_verified": false
                },
                {
                    "id": "pulling-asr",
                    "display_name": "Pulling ASR",
                    "roles": ["asr"],
                    "runtime": "whisper",
                    "bytes": 500_000_000,
                    "state": "missing",
                    "has_model_files": false,
                    "license": "MIT",
                    "license_verified": true
                }
            ]
        });
        let after_removed = {
            let mut v = listing.clone();
            v["models"][1]["state"] = serde_json::json!("missing");
            v["models"][1]["has_model_files"] = serde_json::json!(false);
            v
        };
        let list_c = listing.clone();
        let after_c = after_removed.clone();
        let cli = TestCli::fake(move |req, _| {
            let full = req.full_joined();
            if full.contains("models remove") {
                std::fs::write(&remove_log_c, &full).unwrap();
                return Ok(serde_json::json!({"removed": true}));
            }
            if full.contains("models list") {
                return Ok(if remove_log_c.exists() {
                    after_c.clone()
                } else {
                    list_c.clone()
                });
            }
            Ok(serde_json::json!({}))
        });

        let mut cfg = Config::default();
        cfg.profile.asr = "active-asr".into();
        let (_, view, vcx) = settings_root_window_with(cx, dir.path(), cfg, cli);
        vcx.update(|window, cx| {
            view.update(cx, |this, cx| {
                this.set_page(SettingsPage::SpeechModels, window, cx);
                let list = parse_models_list(&listing);
                this.state
                    .read(cx)
                    .model_catalog()
                    .clone()
                    .update(cx, |c, cx| c.set_list_for_tests(list, cx));
            });
        });
        vcx.run_until_parked();
        draw_twice(vcx);

        // Delete button shown ONLY for inactive model with files on disk (not active-asr, not missing pulling-asr).
        vcx.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(tree.all("speech-card-active-asr-delete").is_empty());
            assert!(tree.all("speech-card-pulling-asr-delete").is_empty());
            assert!(!tree.all("speech-card-inactive-removable-delete").is_empty());
        });

        // Running pull on visible card keeps Cancel enabled, suppresses duplicate top progress, and Cancelling renders pending status.
        vcx.update(|window, cx| {
            view.update(cx, |this, cx| {
                this.state
                    .read(cx)
                    .model_catalog()
                    .clone()
                    .update(cx, |c, cx| {
                        c.pulls_mut_for_tests()
                            .insert("pulling-asr".into(), PullState::Running(Some(42)));
                        cx.notify();
                    });
            });
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let cancel_idx = tree.find("speech-card-pulling-asr-cancel");
            assert!(tree.nodes[cancel_idx].name.contains("Pulling ASR"));
            assert!(
                tree.all("transcription-download-progress").is_empty(),
                "visible speech card must not duplicate progress bar in top status block"
            );
        });
        vcx.update(|window, cx| {
            view.update(cx, |this, cx| {
                this.state
                    .read(cx)
                    .model_catalog()
                    .clone()
                    .update(cx, |c, cx| {
                        c.pulls_mut_for_tests()
                            .insert("pulling-asr".into(), PullState::Cancelling);
                        cx.notify();
                    });
            });
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(!tree.all("speech-card-pulling-asr-cancelling").is_empty());
            assert!(tree.all("speech-card-pulling-asr-cancel").is_empty());
        });

        // Clear pull so card actions are enabled; Use on unverified-license model opens confirmation dialog.
        vcx.update(|_, cx| {
            view.update(cx, |this, cx| {
                this.state
                    .read(cx)
                    .model_catalog()
                    .clone()
                    .update(cx, |c, cx| {
                        c.pulls_mut_for_tests().clear();
                        cx.notify();
                    });
            });
        });
        draw_twice(vcx);
        click_button(vcx, "speech-card-inactive-removable-use");
        vcx.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(
                tree.nodes
                    .iter()
                    .any(|n| { n.role == "AlertDialog" && n.name.contains("unverified license") }),
                "unverified-license Use must open confirmation dialog"
            );
        });
        vcx.simulate_keystrokes("escape");
        draw_twice(vcx);

        // Confirming card Delete removes the model and restores focus to settings-speech-filter-all (with All models collapsed!).
        click_button(vcx, "speech-card-inactive-removable-delete");
        click_button(vcx, "remove-model-accept");
        vcx.run_until_parked();
        draw_twice(vcx);
        assert!(
            std::fs::read_to_string(&remove_log)
                .unwrap()
                .contains("models remove --yes -- inactive-removable")
        );
        vcx.update(|window, _| {
            assert!(
                gpui::base::test_support::snapshots(window)
                    .into_iter()
                    .any(|node| {
                        node.path()
                            .last()
                            .is_some_and(|part| part.to_string() == "settings-speech-filter-all")
                            && node.focused() == Some(true)
                    }),
                "speech card deletion must restore focus to surviving settings-speech-filter-all"
            );
        });
    }

    #[gpui::test]
    fn p5_4_setup_speech_model_choices_expose_visual_and_spoken_metrics(cx: &mut TestAppContext) {
        let mut with_metrics = sample_asr_row("parakeet", "Parakeet TDT");
        with_metrics.accuracy = Some(4);
        with_metrics.speed = Some(5);
        with_metrics.runtime_label = Some("ONNX · int8".into());
        with_metrics.language_scores = [("pt".into(), 5), ("ja".into(), 4)].into_iter().collect();

        let mut custom_no_metrics = sample_asr_row("custom-asr", "Custom ASR");
        custom_no_metrics.accuracy = None;
        custom_no_metrics.speed = None;
        custom_no_metrics.runtime_label = None;
        custom_no_metrics.runtime = String::new();
        custom_no_metrics.language_scores.clear();

        let mut low_fit = sample_asr_row("low-fit", "Low Fit ASR");
        low_fit.accuracy = Some(3);
        low_fit.speed = Some(4);
        low_fit.language_scores = [("pt".into(), 1), ("ja".into(), 0)].into_iter().collect();

        let list = ModelsList {
            rows: vec![with_metrics, low_fit, custom_no_metrics],
            ..ModelsList::default()
        };

        struct ProbeView {
            list: ModelsList,
            languages: Vec<String>,
            picked: Option<String>,
        }
        impl Render for ProbeView {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                crate::views::settings::speech_model_choices(
                    "setup-probe-choices",
                    &self.list,
                    "parakeet",
                    &self.languages,
                    false,
                    cx,
                    |this, id, cx| {
                        this.picked = Some(id);
                        cx.notify();
                    },
                )
            }
        }

        cx.update(gpui::init);
        let (view, vcx) = cx.add_window_view(|_, _| ProbeView {
            list,
            languages: vec!["pt-BR".into(), "pt-PT".into(), "ja".into()],
            picked: None,
        });
        vcx.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let parakeet = &tree.nodes[tree.find("speech-model-parakeet")];
            assert!(parakeet.name.contains("Best for you"), "{}", parakeet.name);
            assert!(parakeet.name.contains("ONNX · int8"), "{}", parakeet.name);
            assert!(parakeet.name.contains("Accuracy 4/5"), "{}", parakeet.name);
            assert!(parakeet.name.contains("Speed 5/5"), "{}", parakeet.name);
            assert!(
                parakeet.name.contains("For your languages 4.5 of 5"),
                "{}",
                parakeet.name
            );
            assert!(parakeet.name.contains("PT 5/5"), "{}", parakeet.name);
            assert!(parakeet.name.contains("JA 4/5"), "{}", parakeet.name);
            assert_eq!(
                parakeet.name.matches("PT 5/5").count(),
                1,
                "regional variants must collapse to one PT badge: {}",
                parakeet.name
            );

            let custom = &tree.nodes[tree.find("speech-model-custom-asr")];
            assert!(!custom.name.contains("Accuracy"), "{}", custom.name);
            assert!(!custom.name.contains("Speed"), "{}", custom.name);
            assert!(
                custom.name.contains("For your languages"),
                "{}",
                custom.name
            );
            assert!(custom.name.contains("PT unmeasured"), "{}", custom.name);
            assert!(custom.name.contains("JA unmeasured"), "{}", custom.name);

            let low = &tree.nodes[tree.find("speech-model-low-fit")];
            assert!(
                low.name.contains("For your languages 0.5 of 5"),
                "{}",
                low.name
            );
            assert!(low.name.contains("JA not supported"), "{}", low.name);
            let low_snap = gpui::base::test_support::snapshots(window)
                .into_iter()
                .find(|n| {
                    n.path()
                        .last()
                        .is_some_and(|p| p.to_string() == "speech-model-low-fit")
                })
                .expect("speech-model-low-fit radio snapshot");
            assert_ne!(
                low_snap.disabled(),
                Some(true),
                "dimmed < 2.0 option must stay selectable"
            );
        });
        let low_bounds = vcx.update(|window, _| {
            gpui::base::test_support::snapshots(window)
                .into_iter()
                .find(|n| {
                    n.path()
                        .last()
                        .is_some_and(|p| p.to_string() == "speech-model-low-fit")
                })
                .unwrap()
                .bounds()
        });
        vcx.simulate_click(low_bounds.center(), Default::default());
        vcx.run_until_parked();
        assert_eq!(
            view.read_with(vcx, |v, _| v.picked.clone()).as_deref(),
            Some("low-fit")
        );

        // Adding enough custom ASR models to reach 6+ options must keep rich
        // radio cards instead of degrading to ChoiceGroup's plain dropdown picker.
        view.update(vcx, |v, cx| {
            let template = v.list.rows[0].clone();
            for extra in 1..=3 {
                let mut row = template.clone();
                row.id = format!("extra-asr-{extra}");
                row.display_name = Some(format!("Extra ASR {extra}"));
                row.languages = vec!["en".into()];
                row.language_scores = BTreeMap::from([("en".into(), 3)]);
                row.accuracy = None;
                row.speed = None;
                row.state = "not_installed".into();
                v.list.rows.push(row);
            }
            cx.notify();
        });
        vcx.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let parakeet = &tree.nodes[tree.find("speech-model-parakeet")];
            assert_eq!(parakeet.role, "RadioButton");
            assert!(parakeet.name.contains("Best for you"), "{}", parakeet.name);
            let extra3 = &tree.nodes[tree.find("speech-model-extra-asr-3")];
            assert_eq!(extra3.role, "RadioButton");
            assert!(
                extra3.name.contains("PT not supported"),
                "6th ASR model must retain per-language score details: {}",
                extra3.name
            );
        });
    }

    #[gpui::test]
    fn p6_3_speech_models_uses_preferred_languages_badges_dimming_and_layout(
        cx: &mut TestAppContext,
    ) {
        use crate::i18n::Locale;
        use broscribe_core::config::{AppLanguage, ReadingSize, ThemeChoice};

        let dir = tempfile::tempdir().unwrap();
        let listing = serde_json::json!({
            "models": [
                {
                    "id": "best-multi",
                    "display_name": "Best Multi",
                    "roles": ["asr"],
                    "runtime": "onnx",
                    "bytes": 600_000_000,
                    "accuracy": 5,
                    "speed": 4,
                    "languages": ["pt", "en"],
                    "language_scores": { "pt": 5, "en": 5 },
                    "state": "not_installed",
                    "license": "Apache-2.0",
                    "license_verified": true,
                    "platform_supported": true
                },
                {
                    "id": "ja-only",
                    "display_name": "Japanese Only",
                    "roles": ["asr"],
                    "runtime": "whisper",
                    "bytes": 200_000_000,
                    "accuracy": 4,
                    "speed": 4,
                    "languages": ["ja"],
                    "language_scores": { "ja": 5 },
                    "state": "installed",
                    "active_for": [],
                    "license": "MIT",
                    "license_verified": true,
                    "platform_supported": true
                },
                {
                    "id": "active-en",
                    "display_name": "English Active",
                    "roles": ["asr"],
                    "runtime": "whisper",
                    "bytes": 300_000_000,
                    "accuracy": 4,
                    "speed": 5,
                    "languages": ["en"],
                    "language_scores": { "en": 5 },
                    "state": "installed",
                    "active_for": ["asr"],
                    "license": "MIT",
                    "license_verified": true,
                    "platform_supported": true
                }
            ]
        });
        let list_for_cli = listing.clone();
        let cli = TestCli::fake(move |req, _| {
            if req.full_joined().contains("models list") {
                return Ok(list_for_cli.clone());
            }
            Ok(serde_json::json!({}))
        });

        let mut cfg = Config::default();
        cfg.profile.asr = "active-en".into();
        cfg.default_language = None;
        cfg.set_preferred_languages(["pt-BR", "pt-PT", "en"])
            .unwrap();
        let (state, view, vcx) = settings_root_window_with(cx, dir.path(), cfg, cli);
        vcx.update(|window, cx| {
            crate::ui::follow_reading_size(&state, cx);
            view.update(cx, |this, cx| {
                this.set_page(SettingsPage::SpeechModels, window, cx);
                let list = parse_models_list(&listing);
                this.state
                    .read(cx)
                    .model_catalog()
                    .clone()
                    .update(cx, |c, cx| c.set_list_for_tests(list, cx));
            });
        });

        for (
            locale,
            expected_summary,
            expected_best,
            expected_for,
            expected_score,
            expected_unsupported,
        ) in [
            (
                Locale::EnUs,
                "Your languages: Português (Brasil) · Portuguese (Brazil), Português (Portugal) · Portuguese (Portugal), English",
                "Best for you",
                "For your languages",
                "0.0 of 5",
                "PT not supported",
            ),
            (
                Locale::FrFr,
                "Vos langues\u{00a0}: Português (Brasil) · Portugais (Brésil), Português (Portugal) · Portugais (Portugal), English · Anglais",
                "Le meilleur pour vous",
                "Pour vos langues",
                "0,0 sur 5",
                "PT non pris en charge",
            ),
        ] {
            for theme in [ThemeChoice::Light, ThemeChoice::Dark] {
                for size in [ReadingSize::Standard, ReadingSize::Largest] {
                    for width in [px(880.), px(1280.)] {
                        vcx.simulate_resize(gpui::size(width, px(900.)));
                        vcx.update(|window, cx| {
                            state.update(cx, |s, cx| {
                                let mut next = s.config().clone();
                                next.app.language = AppLanguage::Fixed(locale);
                                next.appearance.theme = theme;
                                next.appearance.reading_size = size;
                                s.set_config(next, cx);
                            });
                            crate::ui::apply_reading_size(size, cx);
                            crate::ui::theme::apply_theme_choice(theme, cx);
                            window.set_rem_size(cx.theme().font_size);
                        });
                        vcx.run_until_parked();
                        vcx.update(|window, cx| {
                            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                            assert_eq!(
                                tree.read(tree.find("settings-speech-languages-summary")).1,
                                expected_summary
                            );
                            assert_eq!(
                                tree.read(tree.find("speech-card-best-multi-badge-recommended"))
                                    .1,
                                expected_best
                            );
                            assert_eq!(
                                tree.read(tree.find("speech-card-best-multi-for-lang")).1,
                                expected_for
                            );
                            // Regional pt-BR + pt-PT deduplicate to one PT badge alongside EN.
                            assert_eq!(
                                tree.read(tree.find("speech-card-best-multi-lang-0")).1,
                                "PT 5/5"
                            );
                            assert_eq!(
                                tree.read(tree.find("speech-card-best-multi-lang-1")).1,
                                "EN 5/5"
                            );
                            assert!(tree.all("speech-card-best-multi-lang-2").is_empty());

                            // Low-scoring (< 2.0) model keeps Use enabled while showing not-supported badges.
                            assert_eq!(
                                tree.read(tree.find("speech-card-ja-only-score")).1,
                                expected_score
                            );
                            assert_eq!(
                                tree.read(tree.find("speech-card-ja-only-lang-0")).1,
                                expected_unsupported
                            );
                            let use_button = gpui::base::test_support::snapshots(window)
                                .into_iter()
                                .find(|node| {
                                    node.path().last().is_some_and(|part| {
                                        part.to_string() == "speech-card-ja-only-use"
                                    })
                                })
                                .expect("speech-card-ja-only-use button");
                            assert_ne!(use_button.disabled(), Some(true));
                        });
                        let content = vcx.debug_bounds("settings-page-content").unwrap();
                        let summary_row =
                            vcx.debug_bounds("settings-speech-your-languages").unwrap();
                        assert!(
                            summary_row.left() >= content.left()
                                && summary_row.right() <= content.right()
                                && summary_row.size.width > px(0.)
                                && summary_row.size.height > px(0.),
                            "{locale:?}/{theme:?}/{size:?}/{width:?}: summary row {summary_row:?} overflow {content:?}"
                        );
                    }
                }
            }
        }

        // Reset to English and update preferred_languages live to ["ja"].
        state.update(vcx, |s, cx| {
            let mut next = s.config().clone();
            next.app.language = AppLanguage::Fixed(Locale::EnUs);
            next.appearance.theme = ThemeChoice::Light;
            next.appearance.reading_size = ReadingSize::Standard;
            next.set_preferred_languages(["ja"]).unwrap();
            s.set_config(next, cx);
        });
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("settings-speech-languages-summary")).1,
                "Your languages: 日本語 · Japanese"
            );
            assert_eq!(
                tree.read(tree.find("speech-card-ja-only-badge-recommended"))
                    .1,
                "Best for you"
            );
            assert_eq!(
                tree.read(tree.find("speech-card-ja-only-for-lang")).1,
                "For your language"
            );
            assert_eq!(
                tree.read(tree.find("speech-card-ja-only-lang-0")).1,
                "JA 5/5"
            );
        });

        // Clicking "Change" navigates to Settings › General (which contains Your languages)
        // and keeps keyboard focus inside the newly opened page instead of dropping it.
        click_button(vcx, "settings-speech-change-languages");
        draw_twice(vcx);
        vcx.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(!tree.all("settings-your-languages").is_empty());
            let (pane_focus, page) = view.read(cx).page_focus_for_test();
            assert_eq!(page, Some(SettingsPage::General));
            assert!(
                pane_focus.contains_focused(window, cx),
                "navigating via Change must land keyboard focus in General settings"
            );
        });
    }
}
