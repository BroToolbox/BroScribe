//! Settings pane and control rendering.

use super::*;
use crate::i18n::{self, Key};

fn download_progress_in(locale: i18n::Locale, model: &str, percent: &str) -> String {
    i18n::fmt_in(
        locale,
        Key::SettingsModelsDownloadProgress,
        &[("model", model), ("percent", percent)],
    )
}

impl SettingsView {
    // ---- rendering ----

    fn library_switch_status(&self, cx: &App) -> Option<Stateful<Div>> {
        let text = match &self.library_switch {
            LibrarySwitch::Idle => return None,
            LibrarySwitch::Opening => i18n::t(Key::SettingsModelsLibraryOpening, cx).to_owned(),
            LibrarySwitch::Cancelling => {
                i18n::t(Key::SettingsModelsLibraryCanceling, cx).to_owned()
            }
            LibrarySwitch::Waiting(path) => {
                let key = if self.has_unsaved_edits(cx)
                    || self.speaker_grouping_has_unresolved_failure()
                    || super::other_window_drafts(cx)
                {
                    Key::SettingsModelsLibraryEdits
                } else {
                    Key::SettingsModelsLibraryWaiting
                };
                i18n::fmt(key, &[("name", &folder_name(path))], cx)
            }
        };
        Some(kit::status_line(
            "settings-library-switching",
            StatusKind::Pending,
            text,
            cx,
        ))
    }

    pub(super) fn render_language_picker_control(
        &self,
        label: SharedString,
        cx: &mut Context<Self>,
    ) -> crate::ui::select::Picker {
        let config = self.state.read(cx).config();
        let preferred_languages = config.effective_preferred_languages();
        let language = self.language.read(cx).value();
        crate::ui::select::Picker::languages(
            "settings-language-picker",
            label,
            &preferred_languages,
            &language,
            cx,
            |this, value, window, cx| {
                this.language.update(cx, |input, cx| {
                    input.set_value(value.to_owned(), window, cx)
                });
                this.save_language(window, cx);
            },
        )
    }

    #[cfg(test)]
    fn render_default_language(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let warning_desc = self.speech_language_warning(cx);
        let heading = i18n::t(Key::SettingsSpeechLanguageHeading, cx);
        let picker = self.render_language_picker_control(heading.into(), cx);
        kit::field(
            "settings-language-title",
            heading,
            Some((
                "settings-language-note".into(),
                i18n::t(Key::SettingsSpeechLanguageNote, cx).into(),
            )),
            move |_| row().child(div().min_w_0().w(gpui::rems(18.)).child(picker)),
            cx,
        )
        .children(warning_desc.map(|(model, lang)| {
            kit::status_line(
                "settings-language-support",
                StatusKind::Attention,
                i18n::fmt(
                    Key::SettingsSpeechLanguageSupport,
                    &[("model", &model), ("language", &lang)],
                    cx,
                ),
                cx,
            )
        }))
        .children(self.setting_notice("language", cx))
    }

    pub(super) fn use_vertical_fields(&self, cx: &App) -> bool {
        matches!(
            self.state.read(cx).config().appearance.reading_size,
            ReadingSize::Larger | ReadingSize::Largest
        )
    }

    #[cfg(test)]
    fn render_general(&self, cx: &mut Context<Self>) -> impl IntoElement {
        kit::section(
            "settings-general",
            i18n::t(Key::SettingsPageGeneralTitle, cx),
            true,
            div()
                .flex()
                .flex_col()
                .gap(kit::GROUP_GAP)
                .child(self.render_library_setting(cx))
                .child(self.render_default_language(cx))
                .child(self.render_mic(cx))
                .child(self.render_login(cx))
                .when(
                    broscribe_platform_native::NativePlatform::host_platform()
                        == broscribe_platform::HostPlatform::MacOs,
                    |el| el.child(self.render_status_item(cx)),
                )
                .child(self.render_consent_reminder(cx))
                .child(self.render_theme_choice(cx))
                .child(self.render_reading_size(None, cx))
                .child(self.render_live_identity(cx))
                .child(self.render_speaker_activity(cx))
                .child(self.render_visual_fallback(cx))
                .child(
                    Button::new("open-updates")
                        .self_start()
                        .label("Software updates")
                        .accessibility_label("Open software updates")
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.state.update(cx, |_, cx| {
                                cx.emit(crate::state::AppEvent::OpenSettings(Some(
                                    SettingsPage::Updates,
                                )))
                            });
                        })),
                ),
        )
    }

    pub(super) fn render_speech_model_status(&self, cx: &mut Context<Self>) -> Div {
        let locale = i18n::locale(cx);
        let m = &self.models;
        let state = self.state.read(cx);
        let profile = &state.config().profile;
        let catalog = state.model_catalog().read(cx);
        let setup_downloads = state.model_downloads().read(cx);
        let running = self.model_actions_busy(cx);
        let matches_profile = catalog.list_matches_profile(profile);
        let missing: Vec<&ModelRow> = if matches_profile {
            required_profile_models(catalog.list())
                .map(|rows| rows.into_iter().filter(|row| !row.installed()).collect())
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let confirmed_ready = matches_profile && catalog.list().all_profile_models_installed();
        let current_fp = profile.speech_profile_fingerprint();
        let shown_batch_status = m
            .batch_status
            .as_ref()
            .filter(|(fp, kind, _)| {
                *fp == current_fp && (*kind != StatusKind::Done || confirmed_ready)
            })
            .map(|(_, kind, text)| (*kind, text.text_in(locale)));
        let all_ready = confirmed_ready && shown_batch_status.is_none() && !running;
        let on_models_page = self.window_page == Some(SettingsPage::SpeechModels);
        let visible_asr_cards = if on_models_page {
            self.visible_speech_card_ids(cx)
        } else {
            Vec::new()
        };
        let active_pulls: Vec<(String, String, PullState)> = catalog
            .pulls()
            .iter()
            .filter_map(|(id, pull_state)| {
                if !pull_state.in_progress() {
                    return None;
                }
                if m.batch.is_none() {
                    if on_models_page
                        && let Some((using_role, using_id)) = catalog.using()
                        && using_id == id
                        && matches!(
                            using_role.as_str(),
                            "asr" | "speaker_embedding" | "text_embedding"
                        )
                    {
                        return None;
                    }
                    if visible_asr_cards.iter().any(|visible| visible == id) {
                        return None;
                    }
                    if let Some(row) = catalog.list().rows.iter().find(|r| r.id == *id) {
                        let is_speech_or_helper = row.roles.iter().any(|r| {
                            matches!(
                                r.as_str(),
                                "vad" | "asr" | "live" | "diarization" | "speaker_embedding"
                            )
                        });
                        if !is_speech_or_helper {
                            return None;
                        }
                    }
                }
                Some((
                    id.clone(),
                    catalog.list().model_name_in(locale, id),
                    pull_state.clone(),
                ))
            })
            .collect();
        // In the Speech and voices card a content-sized status line can
        // collapse to the width of its icon. Give the text the whole row.
        kit::stack()
            .w_full()
            .items_stretch()
            .when_some(
                setup_downloads.percent_for_speech_profile(profile),
                |group, percent| {
                    group.child(kit::status_line(
                        "settings-setup-download",
                        StatusKind::Pending,
                        i18n::fmt_in(
                            locale,
                            Key::SettingsModelsSetupProgress,
                            &[("percent", &crate::ui::format::percent_in(locale, percent))],
                        ),
                        cx,
                    ))
                },
            )
            .when_some(transcription_block_in(locale, &missing), |group, words| {
                group
                    .child(
                        kit::status_line("transcription-blocked", StatusKind::Attention, words, cx)
                            .debug_selector(|| "transcription-blocked".into()),
                    )
                    .child(
                        Button::new("transcription-download-all")
                            .label(i18n::t_in(locale, Key::SettingsModelsDownloadAll))
                            .map(|button| kit::primary(button, catalog.loading() || running, cx))
                            .self_start()
                            .track_focus(&self.download_all_focus)
                            .disabled(catalog.loading() || running)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.start_batch_download(window, cx);
                            })),
                    )
            })
            .when(!active_pulls.is_empty(), |group| {
                group.children(active_pulls.into_iter().map(|(id, name, state)| {
                    let progress = match state {
                        PullState::Running(pct) => pct,
                        _ => None,
                    };
                    let words = match progress {
                        Some(pct) => download_progress_in(
                            locale,
                            &name,
                            &crate::ui::format::percent_in(locale, pct),
                        ),
                        None if state == PullState::Cancelling => {
                            format!(
                                "{name} · {}",
                                i18n::t_in(locale, Key::SpeechCancellingDownload)
                            )
                        }
                        None => i18n::fmt_in(locale, Key::SpeechDownloading, &[("model", &name)]),
                    };
                    kit::stack()
                        .items_stretch()
                        .child(kit::status_line(
                            "transcription-download-progress",
                            StatusKind::Pending,
                            words.clone(),
                            cx,
                        ))
                        .children(progress.map(|pct| {
                            kit::progress(
                                "transcription-progress-bar",
                                words,
                                f32::from(pct) / 100.,
                            )
                        }))
                        .child(
                            Button::new("transcription-download-cancel")
                                .label(i18n::t_in(locale, Key::CommonCancel))
                                .small()
                                .self_start()
                                .disabled(state == PullState::Cancelling)
                                .on_click(
                                    cx.listener(move |this, _, _, cx| this.cancel_pull(&id, cx)),
                                ),
                        )
                }))
            })
            .when_some(shown_batch_status, |group, (kind, text)| {
                group.child(kit::status_line(
                    "transcription-download-result",
                    kind,
                    text,
                    cx,
                ))
            })
            .when(all_ready, |group| {
                group.child(kit::status_line(
                    "transcription-models-ready",
                    StatusKind::Done,
                    i18n::t_in(locale, Key::SpeechReady),
                    cx,
                ))
            })
            .when_some(
                catalog.error().map(|error| error.user_text_in(locale)),
                |group, cause| {
                    group.child(kit::retry_line(
                        "speech-model-list-error",
                        failure_text(i18n::t(Key::FeedbackSettingsListModels, cx), &cause, ""),
                        cx,
                        |this, _, cx| this.load_models(cx),
                    ))
                },
            )
            .when(catalog.loading() && !catalog.loaded(), |group| {
                group.child(kit::status_line(
                    "speech-model-list-loading",
                    StatusKind::Pending,
                    crate::i18n::t(crate::i18n::Key::SpeechChecking, cx),
                    cx,
                ))
            })
            .flex_none()
    }

    fn render_speech_models(&self, cx: &mut Context<Self>) -> Div {
        self.render_speech_models_section(cx)
    }

    fn local_model_option(
        list: &ModelsList,
        model: &ModelRow,
        role: &str,
        language: Option<&str>,
        locale: i18n::Locale,
    ) -> crate::ui::select::OptionItem {
        let mut details = Vec::new();
        if role == "text_embedding" {
            details.push(i18n::t_in(locale, Key::SpeechModelsLocal).to_owned());
        }
        let languages = &model.languages;
        if languages.iter().any(|language| language == "*") {
            details.push(i18n::t_in(locale, Key::SpeechModelsMultilingual).into());
        } else if let [language] = languages.as_slice() {
            details.push(crate::ui::format::language_name_in(locale, language));
        } else if !languages.is_empty() {
            details.push(i18n::fmt_in(
                locale,
                Key::SpeechLanguages,
                &[(
                    "count",
                    &crate::ui::format::integer_in(locale, languages.len()),
                )],
            ));
        }
        if let Some(language) = language.filter(|_| !languages.is_empty()) {
            let base = language.split('-').next().unwrap_or(language);
            if !languages.iter().any(|listed| {
                listed == "*"
                    || listed.eq_ignore_ascii_case(language)
                    || listed.eq_ignore_ascii_case(base)
            }) {
                details.push(i18n::fmt_in(
                    locale,
                    Key::SpeechModelsMissingLanguage,
                    &[(
                        "language",
                        &crate::ui::format::language_name_in(locale, language),
                    )],
                ));
            }
        }
        details.push(crate::ui::format::bytes_in(locale, model.bytes));
        details.push(model.state_label(locale).into());
        let mut option =
            crate::ui::select::OptionItem::new(&model.id, list.model_name_in(locale, &model.id))
                .detail(Some(details.join(" · ")));
        option.disabled = !model.platform_supported;
        option
    }

    fn model_picker_fallback(
        catalog: &crate::model_catalog::ModelCatalog,
        active: &str,
        cx: &App,
    ) -> crate::ui::select::OptionItem {
        let label = if catalog.loading() && !catalog.loaded() {
            i18n::t(Key::CommonLoading, cx)
        } else if active.is_empty() {
            i18n::t(Key::SpeechModelsNoneSelected, cx)
        } else {
            active
        };
        let mut current = crate::ui::select::OptionItem::new(active, label.to_owned());
        current.disabled = true;
        current
    }

    fn render_local_model_picker(
        &self,
        id: &'static str,
        title: &'static str,
        role: &'static str,
        active: &str,
        cx: &mut Context<Self>,
    ) -> Div {
        let state = self.state.read(cx);
        let config = state.config();
        let catalog = state.model_catalog().read(cx);
        let language = (role == "asr")
            .then_some(config.default_language.as_deref())
            .flatten();
        let mut options: Vec<_> = catalog
            .list()
            .rows
            .iter()
            .filter(|model| model.roles.iter().any(|name| name == role))
            .map(|model| {
                Self::local_model_option(catalog.list(), model, role, language, i18n::locale(cx))
            })
            .collect();
        if !options.iter().any(|option| option.value == active) {
            options.push(Self::model_picker_fallback(catalog, active, cx));
        }
        let focus = Rc::new(RefCell::new(None));
        let capture = focus.clone();
        let disabled = catalog.loading() || self.model_actions_busy(cx);
        let picker = crate::ui::select::Picker::new(
            format!("{id}-picker"),
            title,
            options,
            active,
            cx,
            move |this, choice, window, cx| {
                let profile = &this.state.read(cx).config().profile;
                let active = if role == "asr" {
                    &profile.asr
                } else {
                    &profile.speaker_embedding
                };
                if choice != active
                    && let Some(opener) = focus.borrow().clone()
                {
                    this.request_model(choice.into(), Some(role.into()), false, opener, window, cx);
                }
            },
        )
        .track_control_focus(capture)
        .disabled(disabled);
        let control = if role == "asr" {
            kit::stack()
                .items_stretch()
                .child(heading(id, title))
                .child(
                    muted(
                        "settings-speech-models-help",
                        i18n::t(Key::SettingsModelsLocalSpeech, cx),
                        cx,
                    )
                    .text_role(TextRole::Body),
                )
                .child(div().max_w(gpui::rems(26.)).child(picker))
        } else {
            kit::field_row(
                id,
                title,
                None,
                self.use_vertical_fields(cx),
                |_| picker,
                cx,
            )
        };
        kit::stack()
            .w_full()
            .child(control)
            .children(self.render_model_switch(role, cx))
    }

    pub(super) fn render_model_switch(
        &self,
        role: &str,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement> {
        let locale = i18n::locale(cx);
        let catalog = self.state.read(cx).model_catalog().read(cx);
        let pending = catalog.using().filter(|(target, _)| target == role);
        if pending.is_none() && !catalog.outcomes().keys().any(|(target, _)| target == role) {
            return None;
        }
        let mut group = kit::stack().w_full().gap_1();
        if let Some((_, id)) = pending {
            let name = catalog.list().model_name_in(locale, id);
            let pull = catalog.pulls().get(id);
            let words = match pull {
                Some(PullState::Running(Some(pct))) => i18n::fmt_in(
                    locale,
                    Key::SpeechDownloadProgress,
                    &[
                        ("model", &name),
                        ("percent", &crate::ui::format::percent_in(locale, *pct)),
                    ],
                ),
                Some(PullState::Running(None)) => {
                    i18n::fmt_in(locale, Key::SpeechDownloading, &[("model", &name)])
                }
                Some(PullState::Cancelling) => {
                    i18n::t_in(locale, Key::SpeechCancellingDownload).to_owned()
                }
                _ => i18n::fmt_in(locale, Key::SpeechSwitching, &[("model", &name)]),
            };
            group = group.child(kit::status_line(
                format!("{role}-model-switching"),
                StatusKind::Pending,
                words,
                cx,
            ));
            if matches!(pull, Some(PullState::Running(_))) {
                let id = id.clone();
                group = group.child(
                    Button::new(format!("{role}-model-switch-cancel"))
                        .label(i18n::t_in(locale, Key::CommonCancel))
                        .small()
                        .on_click(cx.listener(move |this, _, _, cx| this.cancel_pull(&id, cx))),
                );
            }
        }
        for ((target, id), result) in catalog.outcomes() {
            if target != role {
                continue;
            }
            if let Some(PullState::Failed(error)) = catalog.pulls().get(id) {
                group = group.child(kit::status_line(
                    format!("{role}-model-failure-{id}"),
                    StatusKind::Failed,
                    error.words_in(locale),
                    cx,
                ));
            }
            group = group.child(kit::status_line(
                format!("{role}-model-result-{id}"),
                result.kind,
                result.words_in(locale),
                cx,
            ));
        }
        Some(group)
    }

    fn render_advanced_models(&self, cx: &mut Context<Self>) -> impl IntoElement {
        kit::stack()
            .w_full()
            .child(kit::disclosure(
                "settings-models-advanced",
                i18n::t(Key::SettingsModelsAll, cx),
                self.models.advanced,
                cx,
                |this, _, cx| {
                    this.models.advanced = !this.models.advanced;
                    cx.notify();
                },
            ))
            .when(self.models.advanced, |group| {
                group.child(self.render_models(cx))
            })
    }

    fn render_models(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let locale = i18n::locale(cx);
        let (error, loading, loaded, doctor_running, doctor, list) = {
            let catalog = self.state.read(cx).model_catalog().read(cx);
            (
                catalog.error().map(|error| error.user_text_in(locale)),
                catalog.loading(),
                catalog.loaded(),
                catalog.doctor_running(),
                catalog.doctor().cloned(),
                catalog.list().clone(),
            )
        };
        let mut roles: Vec<String> = crate::model_catalog::HELPER_MODEL_ROLE_ORDER
            .iter()
            .map(|r| (*r).to_owned())
            .collect();
        for r in list.rows.iter().flat_map(|r| r.roles.iter()) {
            if !roles.contains(r) {
                roles.push(r.clone());
            }
        }
        let busy = loading || self.model_actions_busy(cx);
        let active_text_embedding = self.state.read(cx).config().profile.text_embedding.clone();
        let mut el = kit::stack()
            .w_full()
            .min_w_0()
            .gap_2()
            .debug_selector(|| "model-catalog".to_owned())
            .child(muted(
                "settings-models-note",
                i18n::t_in(locale, Key::SettingsModelsNote),
                cx,
            ));
        if let Some(e) = &error {
            el = el.child(kit::retry_line(
                "settings-models-error",
                failure_text(i18n::t(Key::FeedbackSettingsListModels, cx), e, ""),
                cx,
                |this, _, cx| this.load_models(cx),
            ));
        } else if loading || !loaded {
            el = el.child(kit::status_line(
                "settings-models-loading",
                StatusKind::Pending,
                i18n::t(Key::SpeechChecking, cx),
                cx,
            ));
        }
        for role in roles {
            let rows: Vec<&ModelRow> = list
                .rows
                .iter()
                .filter(|r| r.roles.contains(&role))
                .collect();
            let is_search_role = role == "text_embedding";
            let show_search_role = is_search_role
                && (!rows.is_empty()
                    || !broscribe_core::config::is_text_embedding_off(&active_text_embedding));
            if rows.is_empty() && !show_search_role {
                continue;
            }
            let mut group =
                kit::stack()
                    .w_full()
                    .min_w_0()
                    .gap_1()
                    .mt_2()
                    .child(crate::ui::subheading(
                        SharedString::from(format!("settings-models-role-{role}")),
                        role_label_in(&role, locale),
                    ));
            if let Some(desc) = speech_models::helper_category_description(&role, cx) {
                group = group.child(muted(format!("settings-models-role-{role}-desc"), desc, cx));
            }
            if is_search_role {
                group = group.child(self.render_helper_search_header(&rows, busy, cx));
            }
            for (index, model) in rows.into_iter().enumerate() {
                if index > 0 || is_search_role {
                    group =
                        group.child(div().w_full().border_t_1().border_color(cx.theme().border));
                }
                group = group.child(kit::focus_target(self.model_row(model, &role, cx)));
            }
            if is_search_role {
                group = group.children(self.render_model_switch("text_embedding", cx));
            }
            el = el.child(group);
        }
        el = el
            .children(self.render_orphaned_models_section(&list, busy, cx))
            .child(self.render_models_disk_footer(&list, cx));
        el = el.child(
            row().mt_2().child(
                kit::wrapping_action(
                    Button::new("models-doctor"),
                    i18n::t_in(
                        locale,
                        if doctor_running {
                            Key::SettingsModelsVerifying
                        } else {
                            Key::SettingsModelsVerify
                        },
                    ),
                    kit::CONTROL_MD,
                )
                .map(|button| {
                    crate::ui::kit::disable_with_reason(
                        button,
                        doctor_running || self.model_actions_busy(cx),
                        if doctor_running {
                            i18n::t_in(locale, Key::SettingsModelsVerifyBusy)
                        } else {
                            i18n::t_in(locale, Key::SpeechModelsBusyWait)
                        },
                        cx,
                    )
                })
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.run_doctor(cx))),
            ),
        );
        match &doctor {
            Some(Ok(v)) => {
                let ok = v["ok"].as_bool().unwrap_or(false);
                el = el.child(if ok {
                    kit::status_line(
                        "settings-models-verified",
                        StatusKind::Done,
                        i18n::t_in(locale, Key::SettingsModelsVerifyOk),
                        cx,
                    )
                } else {
                    kit::status_line(
                        "settings-models-verified",
                        StatusKind::Failed,
                        i18n::t_in(locale, Key::SettingsModelsVerifyFailed),
                        cx,
                    )
                });
                if let Some(rows) = v["models"].as_array() {
                    for (i, r) in rows.iter().enumerate() {
                        el = el.child(muted(
                            ("settings-models-verified-row", i),
                            i18n::fmt_in(
                                locale,
                                Key::SettingsModelsVerificationResult,
                                &[
                                    (
                                        "model",
                                        &list.model_name_in(
                                            locale,
                                            r["id"].as_str().unwrap_or_default(),
                                        ),
                                    ),
                                    (
                                        "state",
                                        model_state_label(
                                            r["state"].as_str().unwrap_or_default(),
                                            locale,
                                        ),
                                    ),
                                ],
                            ),
                            cx,
                        ));
                    }
                }
            }
            Some(Err(e)) => {
                el = el.child(kit::status_line(
                    "settings-models-verified",
                    StatusKind::Failed,
                    crate::model_catalog::verify_failure_in(locale, &e.user_text_in(locale)),
                    cx,
                ))
            }
            None => {}
        }
        el
    }

    pub(super) fn model_row_focus(&self, key: String, cx: &App) -> FocusHandle {
        self.models
            .row_focus
            .borrow_mut()
            .entry(key)
            .or_insert_with(|| cx.focus_handle())
            .clone()
    }

    pub(super) fn speech_card_focus(
        &self,
        id: &str,
        action: speech_models::SpeechCardFocusKind,
        cx: &App,
    ) -> FocusHandle {
        let suffix = match action {
            speech_models::SpeechCardFocusKind::Use => "use",
            speech_models::SpeechCardFocusKind::Download => "download",
            speech_models::SpeechCardFocusKind::Delete => "delete",
            speech_models::SpeechCardFocusKind::OrphanDelete => "orphan-remove",
            speech_models::SpeechCardFocusKind::Test5s => "test-5s",
            speech_models::SpeechCardFocusKind::FilterAll => "filter-all",
            speech_models::SpeechCardFocusKind::FilterRecommended => "filter-recommended",
            speech_models::SpeechCardFocusKind::SearchOff => "search-off",
        };
        self.model_row_focus(format!("speech-card-{id}-{suffix}"), cx)
    }

    fn model_row(&self, r: &ModelRow, role: &str, cx: &mut Context<Self>) -> impl IntoElement {
        let locale = i18n::locale(cx);
        let catalog = self.state.read(cx).model_catalog().read(cx);
        let active = r.active_for.iter().any(|a| a == role);
        let name = catalog.list().model_name_in(locale, &r.id);
        let pull = catalog.pulls().get(&r.id);
        let running = pull.is_some_and(PullState::in_progress);
        let key = format!("model-{role}-{}", r.id);
        let busy = catalog.loading() || self.model_actions_busy(cx);
        let details = self.models.details.as_ref() == Some(&key);
        let mut state = row().min_w_0().max_w_full().gap_1();
        let mut actions = row().min_w_0().max_w_full().gap_1();
        let details_focus = self.model_row_focus(format!("{key}-details"), cx);
        if let Some(PullState::Running(pct)) = pull {
            if let Some(pct) = pct {
                let pct_text = crate::ui::format::percent_in(locale, *pct);
                state = state
                    .child(
                        kit::progress(
                            format!("pull-{role}-{}", r.id),
                            download_progress_in(locale, &name, &pct_text),
                            f32::from(*pct) / 100.,
                        )
                        .max_w(gpui::rems(5.)),
                    )
                    .child(muted(format!("{key}-percent"), pct_text, cx));
            } else {
                state = state.child(kit::status_line(
                    format!("{key}-starting"),
                    StatusKind::Pending,
                    i18n::t_in(locale, Key::SpeechModelsStarting),
                    cx,
                ));
            }
            let id = r.id.clone();
            actions = actions.child(
                Button::new(format!("pull-cancel-{role}-{}", r.id))
                    .small()
                    .label(i18n::t_in(locale, Key::CommonCancel))
                    .on_click(cx.listener(move |this, _, _, cx| this.cancel_pull(&id, cx))),
            );
        } else if matches!(pull, Some(PullState::Cancelling)) {
            state = state.child(kit::status_line(
                format!("{key}-state"),
                StatusKind::Pending,
                i18n::t_in(locale, Key::SpeechCancellingDownload),
                cx,
            ));
        } else if catalog.removing() == Some(r.id.as_str()) {
            state = state.child(kit::status_line(
                format!("{key}-state"),
                StatusKind::Pending,
                i18n::t_in(locale, Key::SpeechModelsDeleting),
                cx,
            ));
        } else {
            if active {
                state = state.child(
                    text_line(
                        format!("{key}-active"),
                        Role::Label,
                        i18n::t(Key::SpeechModelsInUse, cx),
                    )
                    .text_role(TextRole::Caption),
                );
            }
            let label = if !r.platform_supported {
                i18n::t(Key::SpeechModelsUnavailablePlatform, cx)
            } else if r.is_built_in {
                i18n::t(Key::SpeechModelsBuiltIn, cx)
            } else if r.state == "missing" && r.has_model_files {
                i18n::t(Key::SpeechModelsIncompleteDownload, cx)
            } else {
                r.state_label(locale)
            };
            if !(active && r.installed() && r.platform_supported && !r.is_built_in) {
                state = state.child(muted(format!("{key}-state"), label, cx));
            }
            let needs_download = !r.is_built_in && !r.installed();
            if r.platform_supported && (needs_download || (!active && role_usable(role))) {
                let id = r.id.clone();
                let use_for = (!active && role_usable(role)).then(|| role.to_owned());
                let (label, spoken) = match (
                    r.is_built_in || r.installed(),
                    use_for.is_some(),
                    r.state.starts_with("corrupt:"),
                ) {
                    (true, _, _) => (Key::SpeechModelsUse, Key::SpeechModelsUseModel),
                    (false, true, _) => (
                        Key::SettingsModelsDownloadUse,
                        Key::SettingsModelsDownloadUseModel,
                    ),
                    (false, false, true) => (
                        Key::SpeechModelsDownloadAgain,
                        Key::SettingsModelsDownloadAgainModel,
                    ),
                    _ => (Key::CommonDownload, Key::SpeechModelsDownloadModel),
                };
                let opener = self.model_row_focus(format!("{key}-use"), cx);
                actions = actions.child(
                    kit::wrapping_action(
                        Button::new(format!("{key}-action")).small(),
                        i18n::t_in(locale, label),
                        kit::CONTROL_SM,
                    )
                    .accessibility_label(i18n::fmt_in(locale, spoken, &[("model", &name)]))
                    .track_focus(&opener)
                    .map(|button| {
                        kit::disable_with_reason(
                            button,
                            busy,
                            i18n::t_in(locale, Key::SpeechModelsBusyWait),
                            cx,
                        )
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.request_model(
                            id.clone(),
                            use_for.clone(),
                            false,
                            opener.clone(),
                            window,
                            cx,
                        );
                    })),
                );
            }
            if !r.is_built_in && r.has_model_files && r.active_for.is_empty() {
                let id = r.id.clone();
                let opener = self.model_row_focus(format!("{key}-delete"), cx);
                let success = details_focus.clone();
                actions = actions.child(
                    Button::new(format!("{key}-remove"))
                        .ghost()
                        .small()
                        .label(i18n::t_in(locale, Key::SpeechModelsDelete))
                        .accessibility_label(i18n::fmt_in(
                            locale,
                            Key::SpeechModelsDeleteModel,
                            &[("model", &name)],
                        ))
                        .track_focus(&opener)
                        .map(|button| {
                            kit::disable_with_reason(
                                button,
                                busy,
                                i18n::t_in(locale, Key::SpeechModelsBusyWait),
                                cx,
                            )
                        })
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.confirm_model_removal(
                                id.clone(),
                                opener.clone(),
                                success.clone(),
                                window,
                                cx,
                            );
                        })),
                );
            }
        }

        let detail_key = key.clone();
        actions = actions.child(
            Button::new(format!("{key}-details"))
                .ghost()
                .small()
                .icon(gpui::assets::IconName::Info)
                .aria_expanded(details)
                .track_focus(&details_focus)
                .tooltip(i18n::t_in(
                    locale,
                    if details {
                        Key::SettingsModelsHide
                    } else {
                        Key::SettingsModelsShow
                    },
                ))
                .accessibility_label(i18n::fmt_in(
                    locale,
                    if details {
                        Key::SettingsModelsHideFor
                    } else {
                        Key::SettingsModelsShowFor
                    },
                    &[("model", &name)],
                ))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.models.details = (!details).then(|| detail_key.clone());
                    cx.notify();
                })),
        );

        let identity = div()
            .flex_grow_1()
            .flex_shrink_1()
            .flex_basis(gpui::rems(9.))
            .min_w_0()
            .max_w_full()
            .overflow_hidden()
            .child(
                text_line(format!("{key}-name"), Role::Label, name.clone())
                    .text_role(TextRole::Label)
                    .tooltip(kit::title_tooltip(name)),
            )
            .when(!r.license_verified, |element| {
                element.child(muted(
                    format!("{key}-unverified"),
                    i18n::t_in(locale, Key::SettingsModelsUnverified),
                    cx,
                ))
            });
        let row_id = format!("{key}-row");
        let row = kit::list_row(row_id.clone(), false, false, cx)
            .debug_selector(move || row_id)
            .min_w_0()
            .flex_wrap()
            .items_center()
            .gap_x_3()
            .gap_y_1()
            .py_1()
            .child(identity)
            .child(state.when(!r.is_built_in, |state| {
                state.child(muted(
                    format!("model-{role}-{}-size", r.id),
                    crate::ui::format::bytes_in(locale, r.bytes),
                    cx,
                ))
            }))
            .child(actions);
        kit::stack()
            .w_full()
            .min_w_0()
            .gap_1()
            .child(row)
            .when(details, |el| {
                let mut info = kit::stack().w_full().min_w_0().gap_1().px_2().pb_1().child(
                    muted(format!("{key}-id"), r.id.clone(), cx)
                        .w_full()
                        .min_w_0()
                        .text_role(TextRole::Mono)
                        .font_family(cx.theme().mono_font_family.clone())
                        .truncate()
                        .tooltip(kit::title_tooltip(r.id.clone())),
                );
                if !r.download_hosts.is_empty() {
                    info = info.child(
                        muted(
                            format!("{key}-host"),
                            i18n::fmt_in(
                                locale,
                                Key::SettingsModelsSource,
                                &[("hosts", &r.download_hosts.join(", "))],
                            ),
                            cx,
                        )
                        .w_full()
                        .min_w_0()
                        .overflow_hidden(),
                    );
                }
                if !r.license.is_empty() {
                    info = info.child(
                        muted(
                            format!("{key}-licence"),
                            i18n::fmt_in(
                                locale,
                                Key::SettingsModelsLicense,
                                &[("license", &r.license)],
                            ),
                            cx,
                        )
                        .w_full()
                        .min_w_0()
                        .overflow_hidden(),
                    );
                }
                if !r.languages.is_empty() && !r.languages.iter().any(|lang| lang == "*") {
                    let languages = r
                        .languages
                        .iter()
                        .map(|lang| crate::ui::format::language_name_in(locale, lang))
                        .collect::<Vec<_>>()
                        .join(", ");
                    info = info.child(muted(format!("{key}-languages"), languages, cx).w_full());
                }
                el.child(info)
            })
            .when_some(
                match pull {
                    Some(PullState::Failed(e)) => Some((StatusKind::Failed, e.words_in(locale))),
                    Some(PullState::Cancelled) => Some((
                        StatusKind::Done,
                        i18n::t(Key::SpeechCancelled, cx).to_owned(),
                    )),
                    _ => None,
                },
                |el, (kind, words)| {
                    el.child(
                        kit::status_line(format!("{key}-pull-result"), kind, words, cx).w_full(),
                    )
                },
            )
            .when(!running, |el| {
                el.children(
                    catalog
                        .outcomes()
                        .get(&(role.to_owned(), r.id.clone()))
                        .map(|result| {
                            kit::status_line(
                                format!("{key}-use-result"),
                                result.kind,
                                result.words_in(locale),
                                cx,
                            )
                            .w_full()
                        }),
                )
            })
            .when_some(
                catalog.removal().filter(|(id, _)| id == &r.id),
                |el, (_, result)| {
                    el.child(
                        kit::status_line(
                            format!("{key}-remove-result"),
                            result.kind,
                            result.words_in(locale),
                            cx,
                        )
                        .w_full(),
                    )
                },
            )
    }

    pub(super) fn render_speaker_model_row(&self, cx: &mut Context<Self>) -> Div {
        self.render_local_model_picker(
            "settings-speaker-model",
            i18n::t(Key::SettingsModelsSpeakerModel, cx),
            "speaker_embedding",
            &self
                .state
                .read(cx)
                .config()
                .profile
                .speaker_embedding
                .clone(),
            cx,
        )
    }

    #[cfg(test)]
    fn render_your_voice(&self, cx: &mut Context<Self>) -> Div {
        kit::stack()
            .w_full()
            .child(self.render_speaker_model_row(cx))
            .child(self.render_your_voice_reading(cx))
    }

    pub(super) fn render_your_voice_reading(&self, cx: &mut Context<Self>) -> Div {
        let locale = i18n::locale(cx);
        let e = &self.enrollment;
        let bytes: u64 = e.files.iter().map(|(_, b)| b).sum();
        let mut el =
            kit::stack()
                .w_full()
                .child(heading(
                    "settings-enrollment-heading",
                    i18n::t_in(locale, Key::PeopleSectionEnrollment),
                ))
                .child(muted(
                    "settings-enrollment-note",
                    i18n::t_in(locale, Key::SettingsModelsReadingNote),
                    cx,
                ))
                .child(
                    kit::wrapping_action(
                        Button::new("settings-voice-record"),
                        i18n::t_in(
                            locale,
                            if e.saved {
                                Key::SetupVoiceRecordAgain
                            } else {
                                Key::SettingsModelsRecord
                            },
                        ),
                        kit::CONTROL_MD,
                    )
                    .self_start()
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.open_setup_step(Step::Voice, window, cx)
                    })),
                )
                .child(kit::disclosure(
                    "settings-voice-details",
                    i18n::t_in(locale, Key::SettingsModelsMoreReadings),
                    e.details,
                    cx,
                    |this, _, cx| {
                        this.enrollment.details = !this.enrollment.details;
                        cx.notify();
                    },
                ))
                .when(e.details, |el| {
                    el.child(muted(
                        "settings-voice-retention",
                        i18n::t_in(locale, Key::SettingsModelsReadingRetention),
                        cx,
                    ))
                });
        if let Some(err) = &e.error {
            el = el.child(kit::status_line(
                "settings-enrollment-state",
                StatusKind::Failed,
                err.text_in(locale),
                cx,
            ));
        } else if !e.loaded {
            el = el.child(kit::status_line(
                "settings-enrollment-state",
                StatusKind::Pending,
                i18n::t_in(locale, Key::SettingsModelsCheckingReading),
                cx,
            ));
        } else if e.files.is_empty() {
            el = el.child(muted(
                "settings-enrollment-state",
                if e.saved {
                    i18n::t_in(locale, Key::SettingsModelsReadingRemoved)
                } else {
                    i18n::t_in(locale, Key::SettingsModelsNotRecorded)
                },
                cx,
            ));
        } else {
            let reading = i18n::plural_in(
                locale,
                i18n::PluralKey::SettingsModelsReadingsKept,
                e.files.len() as u64,
            );
            el = el.child(text_line(
                "settings-enrollment-state",
                Role::Label,
                format!("{reading} · {}", crate::ui::format::bytes_in(locale, bytes)),
            ));
            el = el.child(
                kit::wrapping_action(
                    Button::new("enrollment-delete").outline(),
                    i18n::t_in(
                        locale,
                        if e.deleting {
                            Key::SpeechModelsDeleting
                        } else {
                            Key::SettingsModelsDeleteReading
                        },
                    ),
                    kit::CONTROL_MD,
                )
                .self_start()
                .track_focus(&self.enrollment_delete_focus)
                .map(|button| {
                    crate::ui::kit::disable_with_reason(
                        button,
                        e.deleting,
                        i18n::t_in(locale, Key::SettingsModelsDeletingReading),
                        cx,
                    )
                })
                .on_click(cx.listener(|this, _, window, cx| {
                    this.confirm_enrollment_delete(window, cx);
                })),
            );
        }
        el.children(self.setting_notice("enrollment", cx))
            .children(self.setting_notice("setup", cx))
    }

    #[cfg(test)]
    fn render_privacy(&self, cx: &mut Context<Self>) -> Div {
        self.render_privacy_sections(cx)
    }

    fn render_search_model(&self, cx: &mut Context<Self>) -> impl IntoElement {
        use crate::ui::select::{OptionItem, Picker};
        use broscribe_core::config::{TEXT_EMBEDDING_OFF, is_text_embedding_off};
        let locale = i18n::locale(cx);
        let state = self.state.read(cx);
        let config = state.config();
        let catalog = state.model_catalog().read(cx);
        let active = config.profile.text_embedding.as_str();
        let providers = self.search_providers.read(cx);
        let local: Vec<_> = catalog
            .list()
            .rows
            .iter()
            .filter(|row| row.roles.iter().any(|role| role == "text_embedding"))
            .collect();
        let mut options: Vec<_> = local
            .iter()
            .map(|row| {
                Self::local_model_option(catalog.list(), row, "text_embedding", None, locale)
            })
            .collect();
        let mut active_value = if is_text_embedding_off(active) {
            TEXT_EMBEDDING_OFF.to_owned()
        } else {
            active.to_owned()
        };
        let mut remote_active = false;
        for row in providers.rows().filter(|row| row.http) {
            if local.iter().any(|local| local.id == row.id)
                || broscribe_core::config::is_retired_model("text_embedding", &row.id)
                || !super::providers::http_configured(config.provider(&row.id))
            {
                continue;
            }
            let Some(destination) =
                broscribe_core::config::SearchDestination::remote(&row.name, config, &row.id)
            else {
                continue;
            };
            let Ok(preview) = destination.preview() else {
                continue;
            };
            let Some(label) = preview.label else {
                continue;
            };
            // The picker carries the disclosure's token even if it redraws.
            let value = format!("{}/{}", row.id, preview.token);
            if row.id == active {
                active_value.clone_from(&value);
                remote_active = true;
            }
            options.push(
                OptionItem::new(value, label)
                    .detail(Some(i18n::t(Key::SpeechModelsRemoteSearch, cx).into())),
            );
        }
        options.push(
            OptionItem::new(TEXT_EMBEDDING_OFF, i18n::t(Key::SpeechModelsSearchOff, cx))
                .detail(Some(i18n::t(Key::SpeechModelsSearchOffDesc, cx).into())),
        );
        let local_active = local.into_iter().find(|row| row.id == active);
        if !options.iter().any(|option| option.value == active_value) {
            options.push(Self::model_picker_fallback(catalog, active, cx));
        }
        let focus = Rc::new(RefCell::new(None));
        let capture = focus.clone();
        let download_focus = focus.clone();
        kit::stack()
            .w_full()
            .child(heading(
                "settings-search-model",
                i18n::t_in(locale, Key::SettingsSpeechSearchTitle),
            ))
            .child(kit::field_row(
                "settings-search-by-meaning",
                i18n::t_in(locale, Key::SettingsSpeechSearchTitle),
                Some((
                    "settings-search-description".into(),
                    i18n::t_in(locale, Key::SettingsModelsSearchDescription).into(),
                )),
                self.use_vertical_fields(cx),
                |label| {
                    Picker::new(
                        "settings-search-picker",
                        label,
                        options,
                        active_value,
                        cx,
                        move |this, value, window, cx| {
                            if value == TEXT_EMBEDDING_OFF {
                                if !is_text_embedding_off(
                                    &this.state.read(cx).config().profile.text_embedding,
                                ) && !this.model_actions_busy(cx)
                                {
                                    this.use_model(
                                        "text_embedding".into(),
                                        TEXT_EMBEDDING_OFF.into(),
                                        false,
                                        None,
                                        cx,
                                    );
                                }
                                return;
                            }
                            if let Some((id, expected)) = value.split_once('/') {
                                if id != this.state.read(cx).config().profile.text_embedding
                                    && !this.model_actions_busy(cx)
                                {
                                    this.use_model(
                                        "text_embedding".into(),
                                        id.into(),
                                        false,
                                        Some(expected),
                                        cx,
                                    );
                                }
                                return;
                            }
                            let id = value;
                            let selected =
                                id == this.state.read(cx).config().profile.text_embedding;
                            let should_request = this
                                .state
                                .read(cx)
                                .model_catalog()
                                .read(cx)
                                .list()
                                .rows
                                .iter()
                                .find(|row| row.id == id)
                                .is_some_and(|row| !selected || !row.installed());
                            if should_request && let Some(opener) = focus.borrow().clone() {
                                this.request_model(
                                    id.into(),
                                    Some("text_embedding".into()),
                                    false,
                                    opener,
                                    window,
                                    cx,
                                );
                            }
                        },
                    )
                    .track_control_focus(capture)
                    .disabled(catalog.loading() || self.model_actions_busy(cx))
                },
                cx,
            ))
            .when(remote_active, |group| {
                group.child(muted(
                    "search-provider-privacy",
                    i18n::t_in(locale, Key::SettingsModelsSearchPrivacy),
                    cx,
                ))
            })
            .when_some(
                local_active.filter(|row| {
                    row.platform_supported
                        && !row.installed()
                        && !catalog
                            .using()
                            .is_some_and(|(role, id)| role == "text_embedding" && id == &row.id)
                }),
                |group, row| {
                    let id = row.id.clone();
                    let name = catalog.list().model_name_in(locale, &id);
                    let downloading = catalog.pulls().get(&id).is_some_and(PullState::in_progress);
                    let cancel = id.clone();
                    group
                        .child(kit::status_line(
                            "search-model-download-needed",
                            StatusKind::Attention,
                            i18n::fmt(
                                Key::SpeechModelsSearchNeeded,
                                &[
                                    ("name", &name),
                                    ("size", &crate::ui::format::bytes_in(locale, row.bytes)),
                                ],
                                cx,
                            ),
                            cx,
                        ))
                        .child(
                            Button::new("search-model-download")
                                .label(i18n::t(
                                    if downloading {
                                        Key::CommonCancel
                                    } else {
                                        Key::CommonDownload
                                    },
                                    cx,
                                ))
                                .map(|button| {
                                    kit::primary(
                                        button,
                                        self.model_actions_busy(cx) && !downloading,
                                        cx,
                                    )
                                })
                                .track_focus(&self.search_model_focus)
                                .disabled(self.model_actions_busy(cx) && !downloading)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    if downloading {
                                        this.cancel_pull(&cancel, cx);
                                    } else {
                                        let opener = download_focus
                                            .borrow()
                                            .clone()
                                            .unwrap_or_else(|| this.search_model_focus.clone());
                                        opener.focus(window, cx);
                                        this.request_model(
                                            id.clone(),
                                            Some("text_embedding".into()),
                                            false,
                                            opener,
                                            window,
                                            cx,
                                        );
                                    }
                                })),
                        )
                },
            )
            .when(
                self.state
                    .read(cx)
                    .jobs()
                    .active
                    .iter()
                    .any(|job| job.kind.as_deref() == Some(broscribe_core::queue::VECTORS_KIND)),
                |group| {
                    group.child(kit::status_line(
                        "search-model-pending",
                        StatusKind::Pending,
                        i18n::t_in(locale, Key::SettingsModelsRefreshSearch),
                        cx,
                    ))
                },
            )
            .children(self.render_model_switch("text_embedding", cx))
    }
}

pub(super) fn switch_with_words(
    id: &'static str,
    label: &str,
    enabled: bool,
    control: impl IntoElement,
    cx: &App,
) -> Div {
    let words = crate::i18n::t(
        if enabled {
            crate::i18n::Key::CommonOn
        } else {
            crate::i18n::Key::CommonOff
        },
        cx,
    );
    row().child(kit::focus_target(control)).child(
        div()
            .id(id)
            .spoken(Role::Label, format!("{label} · {words}"))
            .text_role(TextRole::Caption)
            .text_color(cx.theme().muted_foreground)
            .child(words),
    )
}

pub(super) fn switch_setting(
    label_id: &'static str,
    state_id: &'static str,
    label: impl Into<SharedString>,
    note: (&'static str, impl Into<SharedString>),
    enabled: impl Into<Option<bool>>,
    control: Switch,
    cx: &App,
) -> Div {
    let label: SharedString = label.into();
    let note_text: SharedString = note.1.into();
    // Pending changes keep the focused switch mounted without announcing a stale state.
    let words = enabled.into().map(|enabled| {
        crate::i18n::t(
            if enabled {
                crate::i18n::Key::CommonOn
            } else {
                crate::i18n::Key::CommonOff
            },
            cx,
        )
    });
    let help = muted(note.0, note_text, cx);
    #[cfg(test)]
    let help = gpui::base::TestSupportExt::test_support(help);
    kit::stack().items_stretch().w_full().child(
        div()
            .flex()
            .justify_between()
            .gap(kit::SPACE_3)
            .items_start()
            .child(
                kit::stack()
                    .items_stretch()
                    .gap_0()
                    .flex_1()
                    .min_w_0()
                    .child(
                        row()
                            .gap(kit::SPACE_1)
                            .child(
                                text_line(label_id, Role::Label, label.clone())
                                    .min_w_0()
                                    .max_w_full()
                                    .whitespace_normal()
                                    .text_role(TextRole::Label),
                            )
                            .children(words.map(|words| {
                                div()
                                    .id(state_id)
                                    .spoken(Role::Label, format!("{label} · {words}"))
                                    .text_role(TextRole::Caption)
                                    .text_color(cx.theme().muted_foreground)
                                    .child(words)
                            })),
                    )
                    .child(help),
            )
            .child(
                div()
                    .flex_none()
                    .pt(kit::SPACE_HALF)
                    .child(kit::focus_target(control.accessibility_label(label))),
            ),
    )
}

/// A settings group: a card on the settings pane's desk.
pub(super) fn settings_group(cx: &App) -> Div {
    kit::as_card(div(), cx)
        .flex()
        .flex_col()
        .flex_none()
        .gap(kit::SPACE_3)
        .p(kit::SPACE_4)
        .min_w_0()
}

/// A padded-row card on the settings pane's desk without inner padding,
/// keeping outer focus halos unclipped.
pub(super) fn settings_card(cx: &App) -> Div {
    kit::as_card(div(), cx)
        .flex()
        .flex_col()
        .flex_none()
        .gap_0()
        .p_0()
        .min_w_0()
}

pub(super) fn settings_card_row(divided: bool, cx: &App) -> Div {
    kit::stack()
        .items_stretch()
        .px(kit::SPACE_4)
        .py(kit::SPACE_3)
        .min_w_0()
        .when(divided, |el| {
            el.border_t_1().border_color(cx.theme().border)
        })
}

pub(super) fn settings_section(
    heading_id: &'static str,
    title: impl Into<SharedString>,
    subtitle: Option<(&'static str, SharedString)>,
    card: Div,
    cx: &App,
) -> Div {
    kit::stack()
        .flex_none()
        .items_stretch()
        .gap(kit::SPACE_2)
        .child(
            kit::stack()
                .items_stretch()
                .gap(kit::SPACE_HALF)
                .child(heading(heading_id, title))
                .when_some(subtitle, |el, (id, text)| el.child(muted(id, text, cx))),
        )
        .child(card)
}

pub(super) fn settings_row_list(cx: &App) -> Div {
    kit::as_inset(kit::stack(), cx)
        .items_stretch()
        .gap_0()
        .border_1()
        .border_color(cx.theme().border)
}

pub(super) fn settings_list_row(divided: bool, cx: &App) -> Div {
    kit::stack()
        .items_stretch()
        .p(kit::SPACE_4)
        .py(kit::SPACE_3)
        .when(divided, |row| {
            row.border_t_1().border_color(cx.theme().border)
        })
}

const SETTINGS_CONTENT_WIDTH: gpui::Rems = gpui::rems(42.);

pub(super) fn pane_intro_in(locale: crate::i18n::Locale, page: SettingsPage) -> &'static str {
    use crate::i18n::Key;
    match page {
        SettingsPage::General => crate::i18n::t_in(locale, Key::SettingsPaneIntroGeneral),
        SettingsPage::Recording => crate::i18n::t_in(locale, Key::SettingsPaneIntroRecording),
        SettingsPage::SpeechAndVoices => {
            crate::i18n::t_in(locale, Key::SettingsPaneIntroSpeechAndVoices)
        }
        SettingsPage::SpeechModels => crate::i18n::t_in(locale, Key::SettingsPaneIntroSpeechModels),
        SettingsPage::Dictation => crate::i18n::t_in(locale, Key::SettingsPaneIntroDictation),
        SettingsPage::Storage => crate::i18n::t_in(locale, Key::SettingsPaneIntroStorage),
        SettingsPage::SummariesAndAi => {
            crate::i18n::t_in(locale, Key::SettingsPaneIntroSummariesAndAi)
        }
        SettingsPage::SummaryTemplates => {
            crate::i18n::t_in(locale, Key::SettingsPaneIntroSummaryTemplates)
        }
        SettingsPage::Notifications => {
            crate::i18n::t_in(locale, Key::SettingsPaneIntroNotifications)
        }
        SettingsPage::About => crate::i18n::t_in(locale, Key::SettingsPaneIntroAbout),
        _ => page.description_in(locale),
    }
}

/// The Settings page's Main landmark. Its name differs from the page title it
/// holds, so a screen reader never reads "Settings" twice on arrival.
pub(super) fn settings_landmark_in(locale: crate::i18n::Locale) -> Stateful<Div> {
    div()
        .id("settings")
        .role(Role::Main)
        .aria_label(crate::i18n::t_in(
            locale,
            crate::i18n::Key::SettingsLandmarkAria,
        ))
}

#[cfg(test)]
pub(super) fn settings_landmark() -> Stateful<Div> {
    settings_landmark_in(crate::i18n::Locale::EnUs)
}

impl SettingsView {
    fn render_page_header(&self, page: SettingsPage, cx: &App) -> Div {
        let locale = crate::i18n::locale(cx);
        kit::stack()
            .gap(kit::SPACE_1)
            .flex_none()
            .items_stretch()
            .child(title("settings-page-title", page.title_in(locale)).aria_level(2))
            .child(
                muted("settings-page-description", pane_intro_in(locale, page), cx)
                    .text_role(TextRole::Body),
            )
    }

    fn render_window_page(
        &self,
        page: SettingsPage,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let locale = crate::i18n::locale(cx);
        let mut content = kit::scroll_y("settings-page-content")
            .track_scroll(&self.page_scroll)
            .track_focus(&self.pane_focus)
            .flex()
            .flex_col()
            .gap(kit::SPACE_6)
            .p(kit::DESK_PADDING)
            .w_full()
            .max_w(SETTINGS_CONTENT_WIDTH)
            .flex_1()
            .min_w_0()
            .min_h_0()
            .debug_selector(|| "settings-page-content".into())
            .when(
                page != SettingsPage::Calendars
                    && (page != SettingsPage::Updates || self.updates.is_none()),
                |pane| pane.child(self.render_page_header(page, cx)),
            );
        // The pane is the desk; each settings group is a card on it.
        let group = settings_group;
        content = match page {
            SettingsPage::General => self.append_general_pane(content, false, window, cx),
            SettingsPage::Recording => self.append_recording_pane(content, cx),
            SettingsPage::SpeechAndVoices => self.append_speech_and_voices_pane(content, cx),
            SettingsPage::SpeechModels => content
                .children(SpeechModelsCard::ORDER.map(|card| {
                    let card_group = group(cx);
                    match card {
                        SpeechModelsCard::ModelStatus => self.render_speech_model_status(cx),
                        SpeechModelsCard::SpeechModels => {
                            card_group.child(self.render_speech_models(cx))
                        }
                        SpeechModelsCard::AdvancedModels => {
                            card_group.child(self.render_advanced_models(cx))
                        }
                    }
                }))
                .child(group(cx).child(self.render_search_model(cx)))
                .child(self.search_providers.clone())
                .child(
                    group(cx)
                        .child(heading(
                            "settings-search-index-help",
                            crate::i18n::t_in(
                                locale,
                                crate::i18n::Key::SettingsSpeechSearchIndexHeading,
                            ),
                        ))
                        .child(muted(
                            "settings-search-index-description",
                            crate::i18n::t_in(
                                locale,
                                crate::i18n::Key::SettingsSpeechSearchIndexDescription,
                            ),
                            cx,
                        ))
                        .child(
                            kit::text_action(
                                "settings-search-index-open",
                                crate::i18n::fmt_in(
                                    locale,
                                    crate::i18n::Key::SettingsOpenSection,
                                    &[("section", SettingsPage::About.title_in(locale))],
                                ),
                                cx,
                                |this, window, cx| {
                                    this.request_page(SettingsPage::About, true, window, cx);
                                },
                            )
                            .self_start(),
                        ),
                ),
            SettingsPage::Dictation => self.append_dictation_pane(content, cx),
            SettingsPage::Storage => self.append_storage_pane(content, cx),
            SettingsPage::SummariesAndAi => self.append_summaries_and_ai_pane(content, cx),
            SettingsPage::SummaryTemplates => content.child(
                kit::stack()
                    .items_stretch()
                    .id("summary-settings-templates")
                    .track_focus(&self.summary_section_focus[2])
                    .child(self.templates.clone()),
            ),
            SettingsPage::Calendars => content
                .child(self.integrations.clone())
                .child(self.render_calendars_in_meetings_card(cx)),
            SettingsPage::Notifications => self.append_notifications_pane(content, cx),
            SettingsPage::AiTools => content.child(self.agents.clone()),
            SettingsPage::Privacy => self.append_privacy_pane(content, cx),
            SettingsPage::Updates => content.children(self.updates.iter().cloned()),
            SettingsPage::About => self.append_about_pane(content, cx),
        };
        settings_landmark_in(locale)
            .size_full()
            .flex()
            .flex_col()
            .min_h_0()
            .bg(cx.theme().background)
            .children(
                self.library_switch_status(cx)
                    .map(|status| status.flex_none().p(kit::SPACE_4)),
            )
            .when(
                matches!(
                    page,
                    SettingsPage::Storage
                        | SettingsPage::Updates
                        | SettingsPage::About
                        | SettingsPage::General
                        | SettingsPage::Privacy
                ) && crate::views::meeting::pending_notes(cx).is_some(),
                |pane| {
                    pane.child(
                        div().flex_none().px(kit::SPACE_4).child(
                            Button::new("settings-review-notes")
                                .label(i18n::t_in(locale, Key::MeetingNotesReview))
                                .outline()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    let Some(id) = crate::views::meeting::pending_notes(cx) else {
                                        return;
                                    };
                                    if !crate::ui::settings_window::leave_to(
                                        crate::ui::PendingLeaveAction::ReviewNotes(id.clone()),
                                        cx,
                                    ) {
                                        this.state.update(cx, |state, cx| {
                                            state.review_notes(&id);
                                            state.navigate(crate::state::Route::meeting(id), cx);
                                        });
                                    }
                                })),
                        ),
                    )
                },
            )
            .child(content)
            .into_any_element()
    }
}

impl Render for SettingsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if std::mem::take(&mut self.your_voice_pending) {
            let anchor = self.your_voice_focus.clone();
            let scroll = self.page_scroll.clone();
            let visit = self.your_voice_visit;
            let view = cx.weak_entity();
            window.on_next_frame(move |window, cx| {
                let still_your_voice = view
                    .read_with(cx, |this, _| {
                        this.active
                            && this.window_page == Some(SettingsPage::SpeechAndVoices)
                            && this.your_voice_visit == visit
                    })
                    .unwrap_or(false);
                if !still_your_voice {
                    return;
                }
                scroll.scroll_to_top_of_item(SpeechAndVoicesCard::YourVoice.scroll_index());
                if anchor.is_focused(window) {
                    window.focus_next(cx);
                    if !anchor.contains_focused(window, cx) {
                        anchor.focus(window, cx);
                    }
                }
                window.refresh();
            });
        }
        if std::mem::take(&mut self.first_control_pending) {
            // This frame draws the page; the next one starts with focus on
            // its first control, unless something else took focus meanwhile.
            let anchor = self.pane_focus.clone();
            window.on_next_frame(move |window, cx| {
                if anchor.is_focused(window) {
                    window.focus_next(cx);
                    if !anchor.contains_focused(window, cx) {
                        anchor.focus(window, cx);
                    }
                }
            });
        }
        if let Some(page) = self.window_page {
            if page == SettingsPage::Storage
                && std::mem::take(&mut self.maintenance.reveal_retention_receipt)
            {
                self.retention_receipt_anchor.scroll_to(window, cx);
                window.on_next_frame(|window, _| window.refresh());
            }
            return self.render_window_page(page, window, cx);
        }
        #[cfg(not(test))]
        return self.render_window_page(SettingsPage::General, window, cx);

        #[cfg(test)]
        self.render_all_controls_for_tests(cx)
    }
}

#[cfg(test)]
impl SettingsView {
    // The existing control fixtures render several independent sections together.
    fn render_all_controls_for_tests(&self, cx: &mut Context<Self>) -> AnyElement {
        let config = self.state.read(cx).config().clone();
        let handling_status = self.setting_notice("import-handling", cx);
        let storage = storage_section(
            &config,
            &self.retention_days,
            &self.retention,
            cx,
            |this: &mut Self, h, cx| this.set_handling(h, cx),
            |this: &mut Self, r, trigger, window, cx| this.set_retention(r, trigger, window, cx),
            handling_status,
        );
        kit::ScrollArea::from_div(settings_landmark())
            .flex()
            .flex_col()
            .gap_2()
            .flex_1()
            .p_4()
            .child(
                row()
                    .child(title(
                        "settings-title",
                        crate::i18n::t_in(
                            crate::i18n::Locale::EnUs,
                            crate::i18n::Key::SettingsTitle,
                        ),
                    ))
                    .child(
                        Button::new("open-setup")
                            .label(i18n::t(Key::SettingsGeneralSetupLabel, cx))
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                this.open_setup(window, cx)
                            })),
                    ),
            )
            .children(self.setting_notice("retention", cx))
            .children(self.library_switch_status(cx))
            .child(self.render_general(cx))
            .child(heading("settings-storage", "Storage & retention").mt_3())
            .child(storage)
            .child(self.render_models(cx))
            .child(heading(
                "settings-privacy",
                i18n::t(Key::SettingsPagePrivacyTitle, cx),
            ))
            .child(self.render_privacy(cx))
            .child(self.render_your_voice(cx))
            .child(self.providers.clone())
            .child(self.render_summaries_section(cx))
            .child(
                heading(
                    "settings-templates-heading",
                    crate::i18n::t_in(
                        crate::i18n::Locale::EnUs,
                        crate::i18n::Key::SettingsTemplatesHeading,
                    ),
                )
                .mt_3(),
            )
            .child(self.templates.clone())
            .child(muted(
                "settings-integrations-hint",
                crate::views::integrations::calendar_settings_hint(),
                cx,
            ))
            .into_any_element()
    }
}
