use super::*;
use crate::i18n::{self, Key};

impl SetupAssistant {
    pub(in crate::views::setup) fn model_wait(
        &self,
        purpose: CapturePurpose,
        cx: &Context<Self>,
    ) -> Option<Div> {
        if self.models_ready(purpose, cx) {
            return None;
        }
        let profile = &self.state.read(cx).config().profile;
        if let Some(percent) = self
            .download(cx)
            .read(cx)
            .percent_for_speech_profile(profile)
        {
            return Some(row().child(kit::status_line(
                "setup-models-wait",
                kit::StatusKind::Pending,
                i18n::fmt(
                    Key::SetupStepsModelsWait,
                    &[(
                        "percent",
                        &crate::ui::format::percent_in(i18n::locale(cx), percent),
                    )],
                    cx,
                ),
                cx,
            )));
        }
        Some(
            row()
                .flex_wrap()
                .child(kit::status_line(
                    "setup-models-wait",
                    kit::StatusKind::Attention,
                    i18n::t(Key::SetupStepsModelsFirst, cx),
                    cx,
                ))
                .child(kit::focus_target(
                    Button::new("setup-go-models")
                        .label(i18n::t(Key::SetupStepsLanguageGo, cx))
                        .outline()
                        .track_focus(&self.models_link_focus)
                        .tab_stop(true)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.models_link_focus.focus(window, cx);
                            this.request_departure(Departure::Step(Step::Models), window, cx)
                        })),
                )),
        )
    }

    pub(in crate::views::setup) fn render_models(&self, cx: &mut Context<Self>) -> AnyElement {
        use kit::StatusKind::{Attention, Failed, Pending};
        let mut body = kit::stack().items_start();
        let state = self.state.read(cx);
        let profile = state.config().profile.clone();
        let catalog = state.model_catalog().read(cx);
        if let Some(error) = catalog.error() {
            return kit::retry_line(
                "setup-models-state",
                failure_text(
                    i18n::t(Key::FeedbackSettingsListModels, cx),
                    &error.user_text_in(i18n::locale(cx)),
                    "",
                ),
                cx,
                |this: &mut Self, _, cx| this.load_models(cx),
            )
            .into_any_element();
        }
        if !catalog.list_matches_profile(&profile) {
            return body
                .child(kit::status_line(
                    "setup-models-state",
                    Pending,
                    i18n::t(Key::SpeechChecking, cx),
                    cx,
                ))
                .into_any_element();
        }
        let list = catalog.list();
        let download = state.model_downloads().read(cx);
        let preferred_languages = state.config().effective_preferred_languages();
        let profile_status = if let Some(notice) = &self.profile_notice {
            Some(outcome_line(
                "setup-profile-status",
                Role::Status,
                notice,
                cx,
            ))
        } else if let Some((role, id)) = catalog.using()
            && role == "asr"
        {
            let name = list.model_name_in(i18n::locale(cx), id);
            let words = match catalog.pulls().get(id) {
                Some(PullState::Running(Some(pct))) => i18n::fmt(
                    Key::SpeechDownloadProgress,
                    &[
                        ("model", &name),
                        (
                            "percent",
                            &crate::ui::format::percent_in(i18n::locale(cx), *pct),
                        ),
                    ],
                    cx,
                ),
                Some(PullState::Running(None)) => {
                    i18n::fmt(Key::SpeechDownloading, &[("model", &name)], cx)
                }
                Some(PullState::Cancelling) => i18n::t(Key::SpeechCancellingDownload, cx).into(),
                _ => i18n::fmt(Key::SpeechSwitching, &[("model", &name)], cx),
            };
            Some(kit::status_line("setup-profile-status", Pending, words, cx))
        } else {
            catalog.role_outcome("asr").map(|result| {
                kit::status_line(
                    "setup-profile-status",
                    result.kind,
                    result.words_in(i18n::locale(cx)),
                    cx,
                )
            })
        };
        body = body
            .child(
                kit::field(
                    "setup-profiles-caption",
                    i18n::t(Key::SpeechModel, cx),
                    None,
                    |_| {
                        crate::views::settings::speech_model_choices(
                            "setup-profile-choices",
                            list,
                            &profile.asr,
                            &preferred_languages,
                            self.busy
                                || self.preferred_languages_saving
                                || self.advancing
                                || catalog.is_busy(cx),
                            cx,
                            |this, model_id, cx| this.choose_speech_model(model_id, cx),
                        )
                    },
                    cx,
                )
                .w_full()
                .min_w_0(),
            )
            .child(muted(
                "setup-profiles-note",
                i18n::t(Key::SpeechKeepsVoices, cx),
                cx,
            ))
            .children(profile_status)
            .when(
                !self.busy
                    && catalog.has_action_in_flight()
                    && !matches!(catalog.using(), Some((role, _)) if role == "asr"),
                |el| {
                    el.child(kit::status_line(
                        "setup-settings-busy",
                        Pending,
                        i18n::t(Key::SpeechWaitingSettings, cx),
                        cx,
                    ))
                },
            );
        let rows = match setup_models(list) {
            Ok(rows) => rows,
            Err(error) => {
                let error = error.text_in(i18n::locale(cx));
                return body
                    .child(error_line("setup-profile-models-error", error, cx))
                    .into_any_element();
            }
        };
        let needed = rows
            .iter()
            .filter(|row| !row.installed())
            .map(|row| row.bytes)
            .sum::<u64>();
        let free = self.machine.as_ref().and_then(|info| info.free_disk);
        let bytes = |n| crate::ui::format::bytes_in(i18n::locale(cx), n);
        if self
            .machine
            .as_ref()
            .is_some_and(|m| broscribe_platform::model_download_low_memory(Some(m.memory)))
        {
            body = body.child(kit::status_line(
                "setup-machine-memory",
                Attention,
                i18n::t(Key::SetupStepsMemory, cx),
                cx,
            ));
        }
        body = body.children(self.render_download(DownloadTarget::SpeechProfile, cx));
        if needed > 0 && !download.running_for_speech_profile(&profile) {
            let space = free.map_or_else(
                || i18n::t(Key::SetupStepsSpaceUnknown, cx).into(),
                |n| {
                    i18n::fmt(
                        Key::SettingsStorageDiskFreeOnDisk,
                        &[("free", &bytes(n))],
                        cx,
                    )
                },
            );
            body = body.child(text_line(
                "setup-download-size",
                Role::Label,
                i18n::fmt(
                    Key::SetupStepsSize,
                    &[("size", &bytes(needed)), ("space", &space)],
                    cx,
                ),
            ));
        }
        if self.low_disk(needed)
            && let Some(free) = free
        {
            body = body.child(kit::status_line(
                "setup-download-space",
                Failed,
                i18n::fmt(
                    Key::SetupStepsSpaceLow,
                    &[("needed", &bytes(needed)), ("free", &bytes(free))],
                    cx,
                ),
                cx,
            ));
        }
        let missing = || rows.iter().filter(|row| !row.installed());
        for model in missing().filter(|row| !row.platform_supported) {
            let error = crate::jobs::CliError::answered("unsupported", "");
            let why = DownloadFailure::new(list.registry_name(&model.id), error);
            body = body.child(kit::status_line(
                format!("setup-unsupported-{}", model.id),
                Failed,
                why.words_in(i18n::locale(cx)),
                cx,
            ));
        }
        for model in missing().filter(|row| !row.license_verified) {
            body = body.child(
                row()
                    .flex_wrap()
                    .child(kit::status_line(
                        format!("setup-licence-{}", model.id),
                        Attention,
                        i18n::fmt(
                            Key::SetupStepsLicense,
                            &[("model", &list.model_name_in(i18n::locale(cx), &model.id))],
                            cx,
                        ),
                        cx,
                    ))
                    .child(self.settings_link(
                        crate::state::SettingsPage::SpeechModels,
                        Key::SpeechOpenSettings,
                        cx,
                    )),
            );
        }
        body = body.child(kit::disclosure(
            "setup-model-disclosure",
            i18n::fmt(
                Key::SpeechModelsCount,
                &[(
                    "count",
                    &crate::ui::format::integer_in(i18n::locale(cx), rows.len()),
                )],
                cx,
            ),
            self.models_expanded,
            cx,
            |this, _, cx| {
                this.models_expanded = !this.models_expanded;
                cx.notify();
            },
        ));
        if self.models_expanded {
            body = body.children(rows.iter().map(|model| {
                text_line(
                    format!("setup-model-{}", model.id),
                    Role::Label,
                    format!(
                        "{} · {} · {} · {}",
                        model
                            .roles
                            .iter()
                            .map(|role| role_label_in(role, i18n::locale(cx)))
                            .collect::<Vec<_>>()
                            .join(", "),
                        list.model_name_in(i18n::locale(cx), &model.id),
                        bytes(model.bytes),
                        model.state_label(i18n::locale(cx))
                    ),
                )
            }));
        }
        let ready = list
            .rows
            .iter()
            .any(|row| row.id == profile.asr && row.installed());
        let asr_test = catalog.asr_test();
        let testing = matches!(asr_test, AsrTestState::Running { .. });
        body = body
            .when(!testing, |body| {
                body.child(
                    row()
                        .child(kit::focus_target(
                            Button::new("test-transcription")
                                .outline()
                                .tab_stop(true)
                                .label(i18n::t(Key::SpeechTest, cx))
                                .disabled(self.busy || catalog.is_busy(cx) || !ready)
                                .on_click(
                                    cx.listener(|this, _, _, cx| this.test_transcription(cx)),
                                ),
                        ))
                        .when(!ready, |el| {
                            el.child(muted(
                                "setup-sample-unavailable",
                                i18n::t(Key::SpeechTestUnavailable, cx),
                                cx,
                            ))
                        }),
                )
            })
            .child(muted(
                "setup-sample-note",
                i18n::t(Key::SpeechTestNote, cx),
                cx,
            ));
        match asr_test {
            AsrTestState::Done(Ok(res)) => {
                body = body
                    .child(kit::status_line(
                        "sample-result",
                        kit::StatusKind::Done,
                        i18n::t(Key::SpeechTestDone, cx),
                        cx,
                    ))
                    .child(transcript_box(
                        "sample-transcript",
                        i18n::t(Key::SpeechExample, cx),
                        &res.transcript,
                        cx,
                    ))
            }
            AsrTestState::Running { .. } => {
                body = body.child(
                    row()
                        .child(kit::status_line(
                            "sample-result",
                            Pending,
                            i18n::t(Key::SpeechTesting, cx),
                            cx,
                        ))
                        .child(kit::focus_target(
                            Button::new("sample-transcribe-cancel")
                                .outline()
                                .label(i18n::t(Key::CommonCancel, cx))
                                .tab_stop(true)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.cancel_sample_from_ui(cx);
                                })),
                        )),
                )
            }
            AsrTestState::Cancelled => {
                body = body.child(kit::status_line(
                    "sample-result",
                    kit::StatusKind::Attention,
                    i18n::t(Key::SetupCanceled, cx),
                    cx,
                ))
            }
            AsrTestState::Done(Err(error)) => {
                body = body.child(kit::retry_line(
                    "sample-result",
                    failure_text(
                        i18n::t(Key::FeedbackModelTest, cx),
                        &sentence(&error.user_text_in(i18n::locale(cx))),
                        "",
                    ),
                    cx,
                    |this: &mut Self, _, cx| this.test_transcription(cx),
                ))
            }
            AsrTestState::Idle => {}
        }
        body.into_any_element()
    }

    pub(in crate::views::setup) fn render_download(
        &self,
        target: DownloadTarget,
        cx: &Context<Self>,
    ) -> Option<Div> {
        use kit::StatusKind::{Attention, Done, Failed, Pending};
        let state = self.state.read(cx);
        let config = state.config();
        let profile = &config.profile;
        let catalog = state.model_catalog().read(cx);
        let downloads = state.model_downloads().read(cx);
        let bytes = |n| crate::ui::format::bytes_in(i18n::locale(cx), n);
        let mut body = kit::stack().items_start();

        match target {
            DownloadTarget::SpeechProfile => {
                // 1. Active matching speech-profile transfer.
                if downloads.is_speech_profile(profile)
                    && let DownloadStatus::Running { percent, total } = downloads.status
                {
                    let can_cancel = downloads.can_cancel();
                    let stopping = downloads.stopping();
                    let current = (total as u128 * percent as u128 / 100) as u64;
                    let mut status_row = row().flex_wrap().child(kit::status_line(
                        "setup-download-state",
                        Pending,
                        i18n::fmt(
                            Key::SpeechProgress,
                            &[
                                ("current", &bytes(current)),
                                ("total", &bytes(total)),
                                (
                                    "percent",
                                    &crate::ui::format::percent_in(i18n::locale(cx), percent),
                                ),
                            ],
                            cx,
                        ),
                        cx,
                    ));
                    if can_cancel || stopping {
                        status_row = status_row.child(kit::focus_target(
                            Button::new("cancel-download-profile")
                                .outline()
                                .tab_stop(true)
                                .label(if stopping {
                                    i18n::t(Key::SpeechCancelling, cx)
                                } else {
                                    i18n::t(Key::SpeechCancelDownload, cx)
                                })
                                .disabled(stopping)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.download(cx).clone().update(cx, ModelDownloads::cancel)
                                })),
                        ));
                    }
                    body = body.child(status_row).child(
                        kit::progress(
                            "setup-download",
                            i18n::t(Key::SpeechDownload, cx),
                            f32::from(percent) / 100.,
                        )
                        .max_w(gpui::rems(30.)),
                    );
                    return Some(body);
                }

                // 2. Authoritative catalog & profile-resolution check.
                if catalog.error().is_some() || !catalog.list_matches_profile(profile) {
                    return None;
                }
                let Ok(rows) = required_profile_models(catalog.list()) else {
                    return None;
                };

                // 3. Confirmed installation + separate completion-save error.
                if !rows.is_empty() && rows.iter().all(|row| row.installed()) {
                    let total: u64 = rows.iter().map(|row| row.bytes).sum();
                    body = body.child(kit::status_line(
                        "setup-download-state",
                        Done,
                        i18n::fmt(Key::SpeechInstalled, &[("size", &bytes(total))], cx),
                        cx,
                    ));
                    if !Step::Models.completed(config)
                        && let Some(err) = downloads.completion_save_error_for(profile)
                    {
                        let fp = profile.speech_profile_fingerprint();
                        let retry_disabled = downloads.saving_completion()
                            || downloads.running()
                            || self.busy
                            || catalog.has_action_in_flight();
                        body = body
                            .child(kit::status_line(
                                "setup-models-save-error",
                                Failed,
                                err.text_in(i18n::locale(cx)),
                                cx,
                            ))
                            .child(kit::focus_target(
                                Button::new("setup-retry-save-models")
                                    .outline()
                                    .label(i18n::t(Key::SpeechRetrySave, cx))
                                    .tab_stop(true)
                                    .disabled(retry_disabled)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let state = this.state.clone();
                                        let fp = fp.clone();
                                        this.download(cx).clone().update(cx, |d, cx| {
                                            d.retry_save_completion(state, fp, cx);
                                        });
                                    })),
                            ));
                    }
                    return Some(body);
                }

                // 4. Active non-matching transfer while speech models are missing.
                if downloads.running() && !downloads.is_speech_profile(profile) {
                    let can_cancel = downloads.can_cancel();
                    let stopping = downloads.stopping();
                    let mut status_row = row().flex_wrap().child(kit::status_line(
                        "setup-download-state",
                        Pending,
                        i18n::t(Key::SpeechWaitingDownload, cx),
                        cx,
                    ));
                    if can_cancel || stopping {
                        status_row = status_row.child(kit::focus_target(
                            Button::new("cancel-download-profile")
                                .outline()
                                .tab_stop(true)
                                .label(if stopping {
                                    i18n::t(Key::SpeechCancelling, cx)
                                } else {
                                    i18n::t(Key::SpeechCancelDownload, cx)
                                })
                                .disabled(stopping)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.download(cx).clone().update(cx, ModelDownloads::cancel)
                                })),
                        ));
                    }
                    body = body.child(status_row);
                    return Some(body);
                }

                // 5. Terminal failure/cancel for missing models.
                if !downloads.is_speech_profile(profile) {
                    return None;
                }
                match &downloads.status {
                    DownloadStatus::Cancelled => {
                        body = body.child(kit::status_line(
                            "setup-download-state",
                            Attention,
                            i18n::t(Key::SpeechCancelled, cx),
                            cx,
                        ));
                        Some(body)
                    }
                    DownloadStatus::Failed(message) => {
                        body = body.child(kit::status_line(
                            "setup-download-state",
                            Failed,
                            message.words_in(i18n::locale(cx)),
                            cx,
                        ));
                        let mut missing = rows.into_iter().filter(|row| !row.installed());
                        if self.step == Step::Models && missing.all(setup_can_download) {
                            let retry_disabled =
                                self.busy || downloads.running() || catalog.has_action_in_flight();
                            body = body.child(kit::focus_target(
                                Button::new("setup-download-retry")
                                    .outline()
                                    .label(i18n::t(Key::SpeechRetry, cx))
                                    .tab_stop(true)
                                    .disabled(retry_disabled)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.download_profile(cx);
                                    })),
                            ));
                        }
                        Some(body)
                    }
                    _ => None,
                }
            }
            DownloadTarget::LinuxOcr => {
                if !downloads.is_linux_ocr() {
                    return None;
                }
                match &downloads.status {
                    DownloadStatus::Running { percent, total } => {
                        let can_cancel = downloads.can_cancel();
                        let stopping = downloads.stopping();
                        let current = (*total as u128 * *percent as u128 / 100) as u64;
                        let mut status_row = row().flex_wrap().child(kit::status_line(
                            "setup-linux-ocr-download-state",
                            Pending,
                            i18n::fmt(
                                Key::SetupStepsOcrProgress,
                                &[
                                    ("current", &bytes(current)),
                                    ("total", &bytes(*total)),
                                    (
                                        "percent",
                                        &crate::ui::format::percent_in(i18n::locale(cx), *percent),
                                    ),
                                ],
                                cx,
                            ),
                            cx,
                        ));
                        if can_cancel || stopping {
                            status_row = status_row.child(kit::focus_target(
                                Button::new("cancel-download-linux-ocr")
                                    .outline()
                                    .tab_stop(true)
                                    .label(if stopping {
                                        i18n::t(Key::SpeechCancelling, cx)
                                    } else {
                                        i18n::t(Key::SpeechCancelDownload, cx)
                                    })
                                    .disabled(stopping)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.download(cx).clone().update(cx, ModelDownloads::cancel)
                                    })),
                            ));
                        }
                        body = body.child(status_row).child(
                            kit::progress(
                                "setup-linux-ocr-download",
                                i18n::t(Key::SetupStepsOcrDownload, cx),
                                f32::from(*percent) / 100.,
                            )
                            .max_w(gpui::rems(30.)),
                        );
                        Some(body)
                    }
                    DownloadStatus::Cancelled => {
                        let retry_disabled =
                            self.busy || downloads.running() || catalog.has_action_in_flight();
                        body = body
                            .child(kit::status_line(
                                "setup-linux-ocr-download-state",
                                Attention,
                                i18n::t(Key::SetupStepsOcrCanceled, cx),
                                cx,
                            ))
                            .child(kit::focus_target(
                                Button::new("setup-linux-ocr-retry")
                                    .outline()
                                    .label(i18n::t(Key::SpeechRetry, cx))
                                    .tab_stop(true)
                                    .disabled(retry_disabled)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.download_linux_ocr(cx);
                                    })),
                            ));
                        Some(body)
                    }
                    DownloadStatus::Failed(message) => {
                        let retry_disabled =
                            self.busy || downloads.running() || catalog.has_action_in_flight();
                        body = body
                            .child(kit::status_line(
                                "setup-linux-ocr-download-state",
                                Failed,
                                message.words_in(i18n::locale(cx)),
                                cx,
                            ))
                            .child(kit::focus_target(
                                Button::new("setup-linux-ocr-retry")
                                    .outline()
                                    .label(i18n::t(Key::SpeechRetry, cx))
                                    .tab_stop(true)
                                    .disabled(retry_disabled)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.download_linux_ocr(cx);
                                    })),
                            ));
                        Some(body)
                    }
                    DownloadStatus::Idle | DownloadStatus::Done(_) => None,
                }
            }
        }
    }
}
