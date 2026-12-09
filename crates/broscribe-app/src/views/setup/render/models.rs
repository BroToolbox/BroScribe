use super::*;

impl SetupAssistant {
    pub(in crate::views::setup) fn model_wait(
        &self,
        purpose: CapturePurpose,
        cx: &Context<Self>,
    ) -> Option<Div> {
        if self.models_ready(purpose, cx) {
            return None;
        }
        if let Some(percent) = self.download(cx).read(cx).percent() {
            return Some(row().child(kit::status_line(
                "setup-models-wait",
                kit::StatusKind::Pending,
                format!(
                    "Waiting for the speech models · {}",
                    crate::ui::format::percent(percent)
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
                    "Download the speech models first.",
                    cx,
                ))
                .child(kit::focus_target(
                    Button::new("setup-go-models")
                        .label("Go to the language step")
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
        let Some(models) = &self.models else {
            return body
                .child(kit::status_line(
                    "setup-models-state",
                    Pending,
                    "Checking models…",
                    cx,
                ))
                .into_any_element();
        };
        let list = match models {
            Ok(list) => list,
            Err(error) => {
                return kit::retry_line(
                    "setup-models-state",
                    failure_text("Couldn't list the models.", &sentence(error), ""),
                    cx,
                    |this: &mut Self, _, cx| this.load_models(cx),
                )
                .into_any_element();
            }
        };
        let download = self.download(cx).read(cx);
        body = body.child(kit::field(
            "setup-profiles-caption", "Speech model", None,
            |_| crate::views::settings::speech_model_choices(
                "setup-profile-choices", list, Some(self.language.read(cx).value().as_ref()).filter(|value| !value.is_empty()), self.busy || download.running(), cx,
                |this, profile, cx| this.choose_profile(profile, cx),
            ), cx,
        )).child(muted("setup-profiles-note",
            "These options use the same speaker recognition model, so switching keeps your saved voices.", cx))
            .children(self.profile_notice.as_ref().map(|notice| outcome_line("setup-profile-status", Role::Status, notice, cx)));
        let rows = match required_models(list) {
            Ok(rows) => rows,
            Err(error) => {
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
        let bytes = crate::ui::format::bytes;
        if self
            .machine
            .as_ref()
            .is_some_and(|m| broscribe_platform::model_download_low_memory(Some(m.memory)))
        {
            body = body.child(kit::status_line(
                "setup-machine-memory",
                Attention,
                "Transcription may be slow with this amount of memory.",
                cx,
            ));
        }
        body = body.children(self.render_download(cx));
        if needed > 0 && !download.running() {
            let space = free.map_or_else(
                || "free disk space unavailable".into(),
                |n| format!("{} free on this disk", bytes(n)),
            );
            body = body.child(text_line(
                "setup-download-size",
                Role::Label,
                format!("{} to download · {space}", bytes(needed)),
            ));
        }
        if self.low_disk(needed)
            && let Some(free) = free
        {
            body = body.child(kit::status_line(
                "setup-download-space",
                Failed,
                format!(
                    "Not enough free space. {} needed, {} free on this disk.",
                    bytes(needed),
                    bytes(free)
                ),
                cx,
            ));
        }
        for model in rows
            .iter()
            .filter(|row| !row.installed() && !row.license_verified)
        {
            body = body.child(
                row()
                    .flex_wrap()
                    .child(kit::status_line(
                        format!("setup-licence-{}", model.id),
                        Attention,
                        format!(
                            "The licence of {} isn't verified yet.",
                            list.model_name(&model.id)
                        ),
                        cx,
                    ))
                    .child(self.settings_link(
                        crate::state::SettingsPage::Transcription,
                        "Open Transcription settings",
                        cx,
                    )),
            );
        }
        body = body.child(kit::disclosure(
            "setup-model-disclosure",
            format!("Models ({})", rows.len()),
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
                            .map(|role| role_label(role))
                            .collect::<Vec<_>>()
                            .join(", "),
                        list.model_name(&model.id),
                        bytes(model.bytes),
                        model.state_label()
                    ),
                )
            }));
        }
        let asr = &self.state.read(cx).config().profile.asr;
        let ready = list
            .rows
            .iter()
            .any(|row| &row.id == asr && row.installed());
        let testing = self.sample == TryState::Running;
        body = body.when(!testing, |body| body.child(row().child(
            kit::focus_target(Button::new("test-transcription").outline().tab_stop(true)
                .label("Test the speech model")
                .disabled(self.busy || !ready)
                .on_click(cx.listener(|this, _, _, cx| this.test_transcription(cx)))),).when(!ready, |el| el.child(muted("setup-sample-unavailable",
            "Available once the speech model is downloaded.", cx)))))
        .child(muted("setup-sample-note",
            "Transcribes a short example recording that came with the model. Your microphone isn't used and nothing is saved.", cx));
        match &self.sample {
            TryState::Done(Ok(text)) => {
                body = body
                    .child(kit::status_line(
                        "sample-result",
                        kit::StatusKind::Done,
                        "The speech model transcribed the example.",
                        cx,
                    ))
                    .child(transcript_box(
                        "sample-transcript",
                        "Example transcription",
                        text,
                        cx,
                    ))
            }
            TryState::Running => {
                body = body.child(
                    row()
                        .child(kit::status_line(
                            "sample-result",
                            Pending,
                            "Transcribing the example…",
                            cx,
                        ))
                        .child(kit::focus_target(
                            Button::new("sample-transcribe-cancel")
                                .outline()
                                .label("Cancel")
                                .tab_stop(true)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.cancel_sample(cx);
                                    this.sample = TryState::Cancelled;
                                    cx.notify();
                                })),
                        )),
                )
            }
            TryState::Cancelled => {
                body = body.child(kit::status_line(
                    "sample-result",
                    kit::StatusKind::Attention,
                    TEST_CANCELLED,
                    cx,
                ))
            }
            TryState::Done(Err(error)) => {
                body = body.child(kit::retry_line(
                    "sample-result",
                    failure_text(
                        "Couldn't transcribe the example audio.",
                        &sentence(error),
                        "",
                    ),
                    cx,
                    |this: &mut Self, _, cx| this.test_transcription(cx),
                ))
            }
            TryState::Idle => {}
        }
        body.into_any_element()
    }

    pub(in crate::views::setup) fn render_download(&self, cx: &Context<Self>) -> Option<Div> {
        use kit::StatusKind::{Attention, Done, Failed, Pending};
        let downloads = self.download(cx).read(cx);
        let bytes = crate::ui::format::bytes;
        let mut body = kit::stack().items_start();
        match &downloads.status {
            DownloadStatus::Idle => {
                let rows = required_models(self.models.as_ref()?.as_ref().ok()?).ok()?;
                if rows.iter().any(|model| !model.installed()) {
                    return None;
                }
                let total = rows.iter().map(|row| row.bytes).sum();
                body = body.child(kit::status_line(
                    "setup-download-state",
                    Done,
                    format!("Speech models downloaded · {}", bytes(total)),
                    cx,
                ));
            }
            DownloadStatus::Running { percent, total } => {
                let stopping = downloads.stopping();
                let current = (*total as u128 * *percent as u128 / 100) as u64;
                body = body
                    .child(
                        row()
                            .flex_wrap()
                            .child(kit::status_line(
                                "setup-download-state",
                                Pending,
                                format!(
                                    "Downloading speech models · {} of {} · {}",
                                    bytes(current),
                                    bytes(*total),
                                    crate::ui::format::percent(*percent)
                                ),
                                cx,
                            ))
                            .child(kit::focus_target(
                                Button::new("cancel-download-profile")
                                    .outline()
                                    .tab_stop(true)
                                    .label(if stopping {
                                        "Cancelling…"
                                    } else {
                                        "Cancel download"
                                    })
                                    .disabled(stopping)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.download(cx).clone().update(cx, ModelDownloads::cancel)
                                    })),
                            )),
                    )
                    .child(
                        kit::progress(
                            "setup-download",
                            "Speech model download",
                            f32::from(*percent) / 100.,
                        )
                        .max_w(gpui::rems(30.)),
                    );
            }
            DownloadStatus::Done(total) => {
                body = body.child(kit::status_line(
                    "setup-download-state",
                    Done,
                    format!("Speech models downloaded · {}", bytes(*total)),
                    cx,
                ))
            }
            DownloadStatus::Cancelled => {
                body = body.child(kit::status_line(
                    "setup-download-state",
                    Attention,
                    "Download cancelled. Models already downloaded stay installed.",
                    cx,
                ))
            }
            DownloadStatus::Failed(message) => {
                body = body.child(kit::status_line(
                    "setup-download-state",
                    Failed,
                    message.clone(),
                    cx,
                ));
                if self.step == Step::Models {
                    body = body.child(kit::focus_target(
                        Button::new("setup-download-retry")
                            .outline()
                            .label("Try again")
                            .tab_stop(true)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.download_profile(cx);
                            })),
                    ));
                }
            }
        }
        Some(body)
    }
}
