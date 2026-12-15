//! Settings pane and control rendering.

use super::*;
use crate::ui::kit::{InSet as _, SetSize as _};

fn saved_word_tooltip(word: String) -> gpui::component::tooltip::Tooltip {
    gpui::component::tooltip::Tooltip::new(word)
        .max_w(gpui::rems(22.5))
        .whitespace_normal()
}

impl SettingsView {
    // ---- rendering ----

    fn render_library_setting(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let state = self.state.read(cx);
        let root = state.library().root().display().to_string();
        let env_locked = state.paths().library_from_env.is_some();
        let capacity = if self.use_vertical_fields(cx) { 32 } else { 48 };
        let shown = if root.chars().count() > capacity {
            let left: String = root.chars().take(capacity / 3).collect();
            let right: String = root
                .chars()
                .skip(root.chars().count() - (capacity * 2 / 3))
                .collect();
            format!("{left}…{right}")
        } else {
            root.clone()
        };
        let label = "Library folder";
        let folder = div()
            .id("settings-library-folder")
            .spoken(Role::Label, format!("{label}: {root}"))
            .tooltip(kit::title_tooltip(root))
            .flex()
            .flex_col()
            .gap(kit::SPACE_HALF)
            .when_else(
                self.use_vertical_fields(cx),
                |folder| folder.w_full(),
                |folder| folder.flex_1().min_w(gpui::rems(12.)),
            )
            .child(div().text_role(TextRole::Label).child(label))
            .child(
                div()
                    .text_role(TextRole::Mono)
                    .font_family(cx.theme().mono_font_family.clone())
                    .child(shown),
            );
        kit::stack()
            .items_stretch()
            .child(
                row().child(folder).child(
                    row()
                        .max_w_full()
                        .child(
                            Button::new("reveal-library")
                                .label(NativePlatform::host_platform().reveal_label())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    let path = this.state.read(cx).library().root().to_owned();
                                    cx.reveal_path(&path);
                                })),
                        )
                        .child(
                            Button::new("choose-library")
                                .label("Change…")
                                .track_focus(&self.library_change_focus)
                                .disabled(env_locked || self.library_switch != LibrarySwitch::Idle)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.choose_library(window, cx)
                                })),
                        ),
                ),
            )
            .when(env_locked, |el| {
                el.child(muted(
                    "settings-library-env",
                    "This library was chosen when BroScribe started, so you can't change it here.",
                    cx,
                ))
            })
            .children(self.setting_notice("library", cx))
    }

    fn library_switch_status(&self, cx: &App) -> Option<Stateful<Div>> {
        let text = match &self.library_switch {
            LibrarySwitch::Idle => return None,
            LibrarySwitch::Opening => {
                "Opening the selected library. You can quit when it finishes.".into()
            }
            LibrarySwitch::Cancelling => {
                "Cancelling the library switch. You can quit when it finishes.".into()
            }
            LibrarySwitch::Waiting(path) => {
                let name = folder_name(path);
                if self.has_unsaved_edits(cx) || super::other_window_drafts(cx) {
                    format!(
                        "Save or discard your edits in People, Settings or Recording controls to finish switching to “{name}”. Keep Settings open."
                    )
                } else {
                    format!(
                        "Switches to “{name}” when recording and background jobs finish. Keep Settings open."
                    )
                }
            }
        };
        Some(kit::status_line(
            "settings-library-switching",
            StatusKind::Pending,
            text,
            cx,
        ))
    }

    fn render_disk_use(&self, cx: &App) -> impl IntoElement {
        kit::stack()
            .child(heading("storage-disk-use", "Disk use"))
            .child(match self.disk_use {
                None => kit::status_line(
                    "storage-disk-use-value",
                    StatusKind::Pending,
                    "Measuring…",
                    cx,
                ),
                Some((library, free)) => {
                    muted("storage-disk-use-value", disk_usage_text(library, free), cx)
                }
            })
    }

    fn render_default_language(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let config = self.state.read(cx).config();
        let preferred_languages = config.effective_preferred_languages();
        let catalog = self.state.read(cx).model_catalog().read(cx);
        let active_profile = catalog
            .list()
            .profiles
            .iter()
            .find(|profile| profile.asr == config.profile.asr);
        let language = self.language.read(cx).value();
        let warning = active_profile.filter(|profile| {
            !language.is_empty()
                && !profile.languages.iter().any(|code| {
                    code == "*"
                        || code.eq_ignore_ascii_case(language.as_ref())
                        || language
                            .split_once('-')
                            .is_some_and(|(base, _)| code.eq_ignore_ascii_case(base))
                })
        });
        kit::field(
            "settings-language-title", "Meeting language",
            Some(("settings-language-note".into(),
                "Used when a recording or import doesn't name its language, and to choose the passage you read in Your voice.".into())),
            |label| row()
                .child(div().min_w_0().w(gpui::rems(18.)).child(
                    crate::ui::select::Picker::languages(
                        "settings-language-picker", label,
                        &preferred_languages, &language, cx,
                        |this, value, window, cx| {
                            this.language.update(cx, |input, cx| input.set_value(value.to_owned(), window, cx));
                            this.save_language(window, cx);
                        },
                    )
                )),
            cx,
        ).children(warning.map(|profile| kit::status_line(
            "settings-language-support", StatusKind::Attention,
            format!("{} doesn't list {}. Choose a multilingual speech model under Transcription.",
                profile.description, crate::ui::format::language_display_name(&language)),
            cx,
        ))).children(self.setting_notice("language", cx))
    }

    pub(super) fn use_vertical_fields(&self, cx: &App) -> bool {
        matches!(
            self.state.read(cx).config().appearance.reading_size,
            ReadingSize::Larger | ReadingSize::Largest
        )
    }

    fn render_consent_reminder(&self, cx: &Context<Self>) -> impl IntoElement {
        let enabled = self.state.read(cx).config().consent_reminder;
        let control = Switch::new("consent-reminder")
            .when(self.use_vertical_fields(cx), |switch| switch.large())
            .checked(enabled)
            .disabled(self.saving.contains("consent-reminder"))
            .on_change(cx.listener(|this, checked, _, cx| {
                let enabled = *checked;
                this.apply_setting(
                    "consent-reminder",
                    move |config| config.consent_reminder = enabled,
                    cx,
                );
            }));
        switch_setting(
            "consent-reminder-label",
            "consent-reminder-state",
            "Consent reminder",
            ("consent-reminder-help", "Shows “Let everyone know this meeting is being recorded.” in the recording controls."),
            enabled,
            control,
            cx,
        ).children(self.setting_notice("consent-reminder", cx))
    }

    #[cfg(test)]
    fn render_general(&self, cx: &mut Context<Self>) -> impl IntoElement {
        kit::section(
            "settings-general",
            "General",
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
                .child(self.render_reading_size(false, cx))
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

    /// `[live] identity`, read by the recording agent while it records.
    fn render_live_identity(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let on = self.state.read(cx).config().live_identity_enabled();
        let control = Switch::new("live-identity")
            .when(self.use_vertical_fields(cx), |switch| switch.large())
            .checked(on)
            .disabled(self.saving.contains("live-identity"))
            .on_change(cx.listener(|this, checked, _, cx| this.set_live_identity(*checked, cx)));
        switch_setting(
            "settings-live-identity-title",
            "settings-live-identity-state",
            "Live speaker recognition",
            ("settings-live-identity-note", "While recording, the live transcript shows provisional voices and suggested names. Turning it off leaves recording, live transcription and final speaker recognition active."),
            on,
            control,
            cx,
        ).children(self.setting_notice("live-identity", cx))
    }

    /// `[readers] speaker_activity` (`auto` | `suggest` | `off`).
    fn render_speaker_activity(&self, cx: &mut Context<Self>) -> impl IntoElement {
        use broscribe_core::config::UiSpeakerNaming;
        let current = self.state.read(cx).config().readers.speaker_activity_mode();
        let saving = self.saving.contains("speaker-activity");
        let mut group = ChoiceGroup::new(
            kit::choice_row(),
            "settings-speaker-activity",
            "Name speakers from meeting app",
        );
        for (ix, (choice, label)) in [
            (UiSpeakerNaming::Auto, "Automatic"),
            (UiSpeakerNaming::Suggest, "Suggest only"),
            (UiSpeakerNaming::Off, "Off"),
        ]
        .into_iter()
        .enumerate()
        {
            group = group.option(kit::radio_option(
                ("speaker-activity", ix),
                label,
                choice == current,
                !saving,
                cx,
                move |this, _, cx| this.set_speaker_activity(choice, cx),
            ));
        }
        kit::field_heading(
            "settings-speaker-activity-title",
            "Name speakers from meeting app",
            Some((
                "settings-speaker-activity-note".into(),
                "Uses who is shown speaking in Zoom, Meet, Teams or Slack when live captions are off. Confirmed names and rejections always win.".into(),
            )),
            |_| group,
            cx,
        )
        .children(self.setting_notice("speaker-activity", cx))
    }

    /// `[readers] visual_fallback` (`true` | `false`).
    fn render_visual_fallback(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let on = self
            .state
            .read(cx)
            .config()
            .readers
            .visual_fallback_enabled();
        let host = broscribe_platform_native::NativePlatform::host_platform();
        let note = match host {
            broscribe_platform::HostPlatform::MacOs => {
                "When Screen Recording is already granted and a meeting app does not expose speaking cues over Accessibility, BroScribe inspects tile badges and nameplates in memory only (never prompts or writes images to disk)."
            }
            broscribe_platform::HostPlatform::Windows => {
                "When a meeting app does not expose speaking cues or tile names over Accessibility, BroScribe inspects tile badges and runs local Windows OCR in memory only (never prompts or writes images to disk)."
            }
            broscribe_platform::HostPlatform::Linux => {
                "On X11, when a meeting app does not expose speaking cues or tile names over Accessibility, BroScribe inspects tile badges in memory and uses the optional local OCR model for unnamed tiles (Wayland uses Accessibility only; never writes images to disk)."
            }
        };
        let control = Switch::new("visual-fallback")
            .when(self.use_vertical_fields(cx), |switch| switch.large())
            .checked(on)
            .disabled(self.saving.contains("visual-fallback"))
            .on_change(cx.listener(|this, checked, _, cx| this.set_visual_fallback(*checked, cx)));
        switch_setting(
            "settings-visual-fallback-title",
            "settings-visual-fallback-state",
            "Visual speaker fallback",
            ("settings-visual-fallback-note", note),
            on,
            control,
            cx,
        )
        .children(self.setting_notice("visual-fallback", cx))
        .when(host == broscribe_platform::HostPlatform::Linux, |el| {
            el.child(self.render_linux_ocr_install(cx))
        })
    }

    /// Optional local OCR model install status & action on Linux.
    fn render_linux_ocr_install(&self, cx: &mut Context<Self>) -> Div {
        use broscribe_platform::visual::{LINUX_OCR_MODEL_BYTES, LINUX_OCR_MODEL_ID};
        let catalog = self.state.read(cx).model_catalog().read(cx);
        let row = catalog
            .list()
            .rows
            .iter()
            .find(|r| r.id == LINUX_OCR_MODEL_ID);
        let installed = row.is_some_and(ModelRow::installed);
        let size = row.map_or(LINUX_OCR_MODEL_BYTES, |r| r.bytes);
        let pull = catalog.pulls().get(LINUX_OCR_MODEL_ID);
        let busy = self.model_actions_busy(cx);
        let mut box_el = div().flex().flex_col().gap_1().pt_1();
        match pull {
            Some(PullState::Running(pct)) => {
                let label = match pct {
                    Some(p) => format!(
                        "Downloading Linux tile OCR model… {}",
                        crate::ui::format::percent(*p)
                    ),
                    None => "Downloading Linux tile OCR model…".into(),
                };
                box_el = box_el.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_2()
                        .child(kit::status_line(
                            "settings-linux-ocr-status",
                            kit::StatusKind::Pending,
                            label,
                            cx,
                        ))
                        .child(
                            Button::new("settings-linux-ocr-cancel")
                                .label("Cancel")
                                .outline()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.cancel_pull(LINUX_OCR_MODEL_ID, cx);
                                })),
                        ),
                );
            }
            Some(PullState::Cancelling) => {
                box_el = box_el.child(kit::status_line(
                    "settings-linux-ocr-status",
                    kit::StatusKind::Pending,
                    "Cancelling OCR download…",
                    cx,
                ));
            }
            _ if installed => {
                box_el = box_el.child(kit::status_line(
                    "settings-linux-ocr-status",
                    kit::StatusKind::Done,
                    "Linux tile OCR model installed",
                    cx,
                ));
            }
            _ if !broscribe_platform_native::NativePlatform::window_titles_available() => {
                box_el = box_el.child(kit::status_line(
                    "settings-linux-ocr-status",
                    kit::StatusKind::Attention,
                    "Tile OCR is unavailable on Wayland or headless sessions (Accessibility only).",
                    cx,
                ));
            }
            _ => {
                let bytes = crate::ui::format::bytes(size);
                box_el = box_el.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_2()
                        .child(kit::status_line(
                            "settings-linux-ocr-status",
                            kit::StatusKind::Attention,
                            format!(
                                "Optional tile OCR model not installed ({bytes}, CC-BY-SA-4.0)"
                            ),
                            cx,
                        ))
                        .child(
                            Button::new("settings-linux-ocr-download")
                                .label("Download OCR model")
                                .outline()
                                .disabled(busy)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.pull_model(
                                        LINUX_OCR_MODEL_ID.into(),
                                        false,
                                        None,
                                        false,
                                        cx,
                                    );
                                })),
                        ),
                );
                if let Some(PullState::Failed(err)) = pull {
                    box_el = box_el.child(kit::status_line(
                        "settings-linux-ocr-error",
                        kit::StatusKind::Failed,
                        err.clone(),
                        cx,
                    ));
                }
            }
        }
        box_el
    }

    fn mic_choices(&self, label: SharedString, cx: &Context<Self>) -> crate::ui::select::Picker {
        let pinned = self.state.read(cx).config().audio.pinned_mic.as_deref();
        let options = mic_options(self.mics.devices.as_deref(), pinned)
            .into_iter()
            .map(|option| {
                crate::ui::select::OptionItem::new(option.target.unwrap_or_default(), option.label)
            })
            .collect();
        crate::ui::select::Picker::new(
            "settings-mic-options",
            label,
            options,
            pinned.unwrap_or_default(),
            cx,
            |this, id, _, cx| this.pin_mic((!id.is_empty()).then(|| id.to_owned()), cx),
        )
        .disabled(self.mics.pinning)
    }

    fn render_mic(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let m = &self.mics;
        kit::stack()
            .id("settings-mic")
            .w_full()
            .child(kit::stack().items_stretch().gap(kit::SPACE_2)
                .w_full().max_w(gpui::rems(26.))
                .child(crate::ui::subheading("settings-mic-title", "Microphone")
                    .text_role(TextRole::Section))
                .child(self.mic_choices("Microphone".into(), cx))
                .child(muted("settings-mic-note",
                    "Used for the Me track. A chosen microphone is used only while it’s connected. The Others track uses the call’s audio.",
                    cx)))
            .when(m.pinning, |el| {
                el.child(kit::status_line(
                    "settings-mic-changing",
                    StatusKind::Pending,
                    "Switching microphone…",
                    cx,
                ))
            })
            .when_some(
                self.state
                    .read(cx)
                    .config()
                    .audio
                    .pinned_mic
                    .as_deref()
                    .filter(|id| {
                        m.devices
                            .as_ref()
                            .is_some_and(|devices| devices.iter().all(|d| d.id != *id))
                    }),
                |el, id| {
                    el.child(kit::status_line(
                        "settings-mic-disconnected",
                        StatusKind::Attention,
                        format!("{id} isn’t connected, so recordings use the system default."),
                        cx,
                    ))
                },
            )
            .when(m.loading && m.devices.is_none(), |el| {
                el.child(kit::status_line(
                    "settings-mic-loading",
                    StatusKind::Pending,
                    "Looking for microphones…",
                    cx,
                ))
            })
            .when_some(m.error.clone(), |el, e| {
                el.child(kit::retry_line(
                    "settings-mic-error",
                    e,
                    cx,
                    |this, _, cx| this.load_mics(cx),
                ))
            })
            .when_some(m.result.clone(), |el, result| {
                let (kind, text) = outcome(result);
                el.child(kit::status_line("settings-mic-result", kind, text, cx))
            })
    }

    fn render_meeting_apps(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let mut group = kit::stack()
            .items_stretch()
            .child(heading("recording-meeting-apps", "Meeting apps"))
            .child(muted(
                "recording-meeting-apps-help",
                "What BroScribe does when a meeting starts in each app.",
                cx,
            ));
        let apps = match &self.meeting_apps {
            None => {
                return group.child(kit::status_line(
                    "meeting-apps-loading",
                    StatusKind::Pending,
                    "Checking meeting apps…",
                    cx,
                ));
            }
            Some(Err(cause)) => {
                return group.child(kit::retry_line(
                    "meeting-apps-error",
                    cause.clone(),
                    cx,
                    |this, _, cx| this.load_meeting_apps(cx),
                ));
            }
            Some(Ok(apps)) => apps,
        };
        group = group.when_some(
            setup::meeting_apps_notice(apps, self.detection_off),
            |group, text| {
                group.child(kit::status_line(
                    "meeting-apps-attention",
                    StatusKind::Attention,
                    text,
                    cx,
                ))
            },
        );
        let mut app_rows = settings_row_list(cx);
        for (index, app) in apps.iter().enumerate() {
            let id = app.id.clone();
            let status = self.detection_results.get(&id);
            let picker = crate::ui::select::Picker::new(
                format!("meeting-policy-{id}"),
                format!("{} meetings", app.name),
                [
                    ("auto", "Record automatically"),
                    ("ask", "Ask me"),
                    ("off", "Don’t record"),
                ]
                .into_iter()
                .map(|(id, label)| crate::ui::select::OptionItem::new(id, label))
                .collect(),
                app.policy.as_deref().unwrap_or_default(),
                cx,
                move |this, policy, _, cx| {
                    this.change_meeting_policy(id.clone(), policy.to_owned(), cx)
                },
            )
            .disabled(status.is_some_and(|(kind, _)| *kind == StatusKind::Pending));
            let installed = match app.installed {
                Some(true) => "Installed",
                Some(false) => "Not installed",
                None => "Installation status unavailable",
            };
            app_rows = app_rows.child(
                settings_list_row(index != 0, cx)
                    .child(kit::field_row(
                        format!("meeting-app-{}", app.id),
                        app.name.clone(),
                        Some((
                            format!("meeting-app-status-{}", app.id).into(),
                            installed.into(),
                        )),
                        self.use_vertical_fields(cx),
                        |_| div().w(gpui::rems(11.5)).max_w_full().child(picker),
                        cx,
                    ))
                    .children(status.map(|(kind, text)| {
                        kit::status_line(
                            format!("meeting-app-result-{}", app.id),
                            *kind,
                            text.clone(),
                            cx,
                        )
                    })),
            );
        }
        group.child(app_rows)
    }

    fn render_system_checks(&self, cx: &mut Context<Self>) -> impl IntoElement {
        use broscribe_platform::{HostPlatform, SettingsPane, SystemSettingsOpener as _};
        let opener = NativePlatform::system_settings();
        let platform = opener.host_platform();
        let mut group = kit::stack().child(heading("recording-system-checks", "System checks"));
        for (id, label, pane) in [
            ("microphone", "Microphone", SettingsPane::Microphone),
            ("system_audio", "System audio", SettingsPane::SystemAudio),
            (
                "accessibility",
                "Accessibility (optional)",
                SettingsPane::Accessibility,
            ),
            (
                "notifications",
                "Notifications",
                SettingsPane::Notifications,
            ),
        ] {
            if !opener.supports(pane) {
                continue;
            }
            let value = self
                .permissions
                .as_ref()
                .and_then(|result| result.as_ref().ok());
            let words = if pane == SettingsPane::Accessibility {
                if NativePlatform::app_ui_reader().is_trusted() {
                    "Allowed"
                } else {
                    "Not allowed"
                }
            } else {
                match if pane == SettingsPane::Notifications {
                    self.notifications_permission
                } else {
                    value.and_then(|v| v[id].as_str())
                } {
                    Some("granted") => "Allowed",
                    Some("denied" | "restricted") => "Not allowed",
                    Some("not_determined") => "Not asked yet",
                    _ => "Unknown",
                }
            };
            group = group.child(kit::field_row(
                format!("system-check-{id}"),
                label,
                Some((format!("system-check-{id}-state").into(), words.into())),
                self.use_vertical_fields(cx),
                |_| {
                    Button::new(format!("system-check-{id}-open"))
                        .label(if platform == HostPlatform::Windows {
                            "Open privacy settings"
                        } else {
                            "Open System Settings"
                        })
                        .tooltip(format!("System permissions for {label}"))
                        .on_click(cx.listener(move |_, _, _, cx| {
                            let task = cx
                                .background_executor()
                                .spawn(async move { NativePlatform::system_settings().open(pane) });
                            cx.spawn(async move |this, cx| {
                                if let Err(e) = task.await {
                                    let _ = this.update(cx, |this, cx| {
                                        this.report_setting(
                                            "system-checks",
                                            Err(failure_text(
                                                "Couldn’t open system settings.",
                                                &core_user_text(&e),
                                                "",
                                            )),
                                            cx,
                                        )
                                    });
                                }
                            })
                            .detach();
                        }))
                },
                cx,
            ));
        }
        let audio = match &self.audio_check_names {
            Some((mic, output)) => format!("Measured with {mic} and {output}"),
            None if !self.state.read(cx).config().audio_checks.is_empty() => {
                "Measured on a device pair whose names are unavailable.".into()
            }
            None => "Not run".into(),
        };
        group
            .child(kit::field_row(
                "recording-audio-check",
                "Audio check",
                Some(("recording-audio-check-state".into(), audio.into())),
                self.use_vertical_fields(cx),
                |_| {
                    kit::primary(
                        Button::new("recording-run-audio-check").label("Run audio check"),
                        false,
                        cx,
                    )
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.open_setup_step(Step::AudioCheck, window, cx)
                    }))
                },
                cx,
            ))
            .children(self.setting_notice("system-checks", cx))
            .children(self.setting_notice("setup", cx))
    }

    fn render_word_list(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let config = self.state.read(cx).config();
        let count = config.hotwords.len();
        let saving = self.saving.contains("word-list");
        kit::stack()
            .w_full()
            .child(heading("settings-word-list", "Word list"))
            .when_some(
                hotword_note(
                    self.state.read(cx).model_catalog().read(cx).list(),
                    &config.profile.asr,
                ),
                |group, note| {
                    group.child(kit::status_line(
                        "settings-word-model",
                        StatusKind::Attention,
                        note.text(),
                        cx,
                    ))
                },
            )
            .child(
                kit::field(
                    "settings-words-title",
                    "Words to add",
                    Some((
                        "settings-words-hint".into(),
                        "Enter one word or phrase per line.".into(),
                    )),
                    |label| {
                        Textarea::new(&self.words)
                            .h(gpui::rems(7.5))
                            .aria_label(label)
                            .disabled(saving)
                    },
                    cx,
                )
                .w_full(),
            )
            .child(
                Button::new("settings-words-save")
                    .label("Add words")
                    .outline()
                    .self_start()
                    .disabled(saving)
                    .on_click(cx.listener(|this, _, window, cx| this.save_words(window, cx))),
            )
            .children(self.setting_notice("word-list", cx))
            .child(muted(
                "settings-word-count",
                format!(
                    "{count} {} saved",
                    crate::ui::format::plural(count as u64, "word", "words")
                ),
                cx,
            ))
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
                                    .accessibility_label(format!(
                                        "Remove {word} from the word list"
                                    ))
                                    .tooltip("Remove from word list")
                                    .disabled(saving)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let word = remove.clone();
                                        this.apply_setting(
                                            "word-list",
                                            move |config| {
                                                config.remove_hotword(&word);
                                            },
                                            cx,
                                        );
                                    })),
                            )
                    }),
                ))
            })
    }

    fn render_speech_model_status_summary(&self, cx: &mut Context<Self>) -> Div {
        let locale = crate::i18n::locale(cx);
        self.render_speech_model_status(cx).child(
            Button::new("settings-manage-models")
                .label(crate::i18n::t_in(
                    locale,
                    crate::i18n::Key::SettingsSpeechManageModels,
                ))
                .outline()
                .self_start()
                .on_click(cx.listener(|this, _, window, cx| {
                    this.set_page(SettingsPage::SpeechModels, window, cx);
                    this.focus_first_control(window, cx);
                })),
        )
    }

    fn render_speech_model_status(&self, cx: &mut Context<Self>) -> Div {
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
            .map(|(_, kind, text)| (*kind, text.clone()));
        let all_ready = confirmed_ready && shown_batch_status.is_none() && !running;
        let visible_asr_cards = self.visible_speech_card_ids(cx);
        let active_pulls: Vec<(String, String, PullState)> = catalog
            .pulls()
            .iter()
            .filter_map(|(id, pull_state)| {
                if !pull_state.in_progress() {
                    return None;
                }
                if m.batch.is_none() {
                    if let Some((using_role, using_id)) = catalog.using()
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
                    catalog.list().model_name(id),
                    pull_state.clone(),
                ))
            })
            .collect();
        kit::stack()
            .w_full()
            .when_some(
                setup_downloads.percent_for_speech_profile(profile),
                |group, percent| {
                    group.child(kit::status_line(
                        "settings-setup-download",
                        StatusKind::Pending,
                        format!(
                            "Downloading speech models · {}",
                            crate::ui::format::percent(percent)
                        ),
                        cx,
                    ))
                },
            )
            .when_some(transcription_block(&missing), |group, words| {
                group
                    .child(kit::status_line(
                        "transcription-blocked",
                        StatusKind::Attention,
                        words,
                        cx,
                    ))
                    .child(
                        Button::new("transcription-download-all")
                            .label("Download all")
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
                        PullState::Cancelling => None,
                        _ => None,
                    };
                    kit::stack()
                        .child(kit::status_line(
                            "transcription-download-progress",
                            StatusKind::Pending,
                            progress.map_or_else(
                                || format!("Downloading {name}…"),
                                |pct| {
                                    format!(
                                        "Downloading {name}: {}",
                                        crate::ui::format::percent(pct)
                                    )
                                },
                            ),
                            cx,
                        ))
                        .children(progress.map(|pct| {
                            kit::progress(
                                "transcription-progress-bar",
                                format!("Downloading {name}: {}", crate::ui::format::percent(pct)),
                                f32::from(pct) / 100.,
                            )
                        }))
                        .child(
                            Button::new("transcription-download-cancel")
                                .label("Cancel")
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
                    crate::i18n::t(crate::i18n::Key::SpeechReady, cx),
                    cx,
                ))
            })
            .when_some(catalog.error().map(str::to_owned), |group, cause| {
                group.child(kit::retry_line(
                    "speech-model-list-error",
                    failure_text("Couldn’t list the models.", &cause, ""),
                    cx,
                    |this, _, cx| this.load_models(cx),
                ))
            })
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
    ) -> crate::ui::select::OptionItem {
        let mut details = Vec::new();
        if role == "text_embedding" {
            details.push("On this computer".to_owned());
        }
        let languages = &model.languages;
        if languages.iter().any(|language| language == "*") {
            details.push("Multilingual".into());
        } else if let [language] = languages.as_slice() {
            details.push(crate::ui::format::language_name(language).to_owned());
        } else if !languages.is_empty() {
            details.push(format!("{} languages", languages.len()));
        }
        if let Some(language) = language.filter(|_| !languages.is_empty()) {
            let base = language.split('-').next().unwrap_or(language);
            if !languages.iter().any(|listed| {
                listed == "*"
                    || listed.eq_ignore_ascii_case(language)
                    || listed.eq_ignore_ascii_case(base)
            }) {
                details.push(format!(
                    "Doesn’t list {}",
                    crate::ui::format::language_name(language)
                ));
            }
        }
        details.push(bytes(model.bytes));
        details.push(model.state_label().into());
        let mut option = crate::ui::select::OptionItem::new(&model.id, list.model_name(&model.id))
            .detail(Some(details.join(" · ")));
        option.disabled = !model.platform_supported;
        option
    }

    fn model_picker_fallback(
        catalog: &crate::model_catalog::ModelCatalog,
        active: &str,
    ) -> crate::ui::select::OptionItem {
        let label = if catalog.loading() && !catalog.loaded() {
            "Loading…"
        } else if active.is_empty() {
            "No model selected"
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
            .map(|model| Self::local_model_option(catalog.list(), model, role, language))
            .collect();
        if !options.iter().any(|option| option.value == active) {
            options.push(Self::model_picker_fallback(catalog, active));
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
                        "Every speech model runs on this computer.",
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
        let catalog = self.state.read(cx).model_catalog().read(cx);
        let pending = catalog.using().filter(|(target, _)| target == role);
        if pending.is_none() && !catalog.outcomes().keys().any(|(target, _)| target == role) {
            return None;
        }
        let mut group = kit::stack().w_full().gap_1();
        if let Some((_, id)) = pending {
            let name = catalog.list().model_name(id);
            let pull = catalog.pulls().get(id);
            let words = match pull {
                Some(PullState::Running(Some(pct))) => {
                    format!("Downloading {name} · {}", crate::ui::format::percent(*pct))
                }
                Some(PullState::Running(None)) => format!("Downloading {name}…"),
                Some(PullState::Cancelling) => "Cancelling the download…".into(),
                _ => format!("Switching to {name}…"),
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
                        .label("Cancel")
                        .small()
                        .on_click(cx.listener(move |this, _, _, cx| this.cancel_pull(&id, cx))),
                );
            }
        }
        for ((target, id), (kind, words)) in catalog.outcomes() {
            if target != role {
                continue;
            }
            if let Some(PullState::Failed(error)) = catalog.pulls().get(id) {
                group = group.child(kit::status_line(
                    format!("{role}-model-failure-{id}"),
                    StatusKind::Failed,
                    error.clone(),
                    cx,
                ));
            }
            group = group.child(kit::status_line(
                format!("{role}-model-result-{id}"),
                *kind,
                words.clone(),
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
                "All models",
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
        let (error, loading, loaded, doctor_running, doctor, list) = {
            let catalog = self.state.read(cx).model_catalog().read(cx);
            (
                catalog.error().map(str::to_owned),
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
                "Models run locally. Downloads are verified.",
                cx,
            ));
        if let Some(e) = &error {
            el = el.child(kit::retry_line(
                "settings-models-error",
                failure_text("Couldn't list the models.", e, ""),
                cx,
                |this, _, cx| this.load_models(cx),
            ));
        } else if loading || !loaded {
            el = el.child(kit::status_line(
                "settings-models-loading",
                StatusKind::Pending,
                "Checking models…",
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
                        role_label(&role),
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
                Button::new("models-doctor")
                    .label(if doctor_running {
                        "Verifying…"
                    } else {
                        "Check downloaded models"
                    })
                    .map(|button| {
                        crate::ui::kit::disable_with_reason(
                            button,
                            doctor_running || self.model_actions_busy(cx),
                            if doctor_running {
                                "BroScribe is checking the installed models."
                            } else {
                                "Wait for the current model action to finish."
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
                        "All models in use are downloaded and intact.",
                        cx,
                    )
                } else {
                    kit::status_line(
                        "settings-models-verified",
                        StatusKind::Failed,
                        "Some models in use are missing or damaged.",
                        cx,
                    )
                });
                if let Some(rows) = v["models"].as_array() {
                    for (i, r) in rows.iter().enumerate() {
                        el = el.child(muted(
                            ("settings-models-verified-row", i),
                            format!(
                                "{}: {}",
                                list.model_name(r["id"].as_str().unwrap_or_default()),
                                model_state_label(r["state"].as_str().unwrap_or_default())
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
                    verify_failure(e),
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
        let catalog = self.state.read(cx).model_catalog().read(cx);
        let active = r.active_for.iter().any(|a| a == role);
        let name = catalog.list().model_name(&r.id);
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
                let pct_text = crate::ui::format::percent(*pct);
                state = state
                    .child(
                        kit::progress(
                            format!("pull-{role}-{}", r.id),
                            format!("Downloading {name}: {pct_text}"),
                            f32::from(*pct) / 100.,
                        )
                        .max_w(gpui::rems(5.)),
                    )
                    .child(muted(format!("{key}-percent"), pct_text, cx));
            } else {
                state = state.child(kit::status_line(
                    format!("{key}-starting"),
                    StatusKind::Pending,
                    "Starting…",
                    cx,
                ));
            }
            let id = r.id.clone();
            actions = actions.child(
                Button::new(format!("pull-cancel-{role}-{}", r.id))
                    .small()
                    .label("Cancel")
                    .on_click(cx.listener(move |this, _, _, cx| this.cancel_pull(&id, cx))),
            );
        } else if matches!(pull, Some(PullState::Cancelling)) {
            state = state.child(kit::status_line(
                format!("{key}-state"),
                StatusKind::Pending,
                "Cancelling the download…",
                cx,
            ));
        } else if catalog.removing() == Some(r.id.as_str()) {
            state = state.child(kit::status_line(
                format!("{key}-state"),
                StatusKind::Pending,
                "Deleting…",
                cx,
            ));
        } else {
            if active {
                state = state.child(
                    text_line(format!("{key}-active"), Role::Label, "In use")
                        .text_role(TextRole::Caption),
                );
            }
            let label = if !r.platform_supported {
                "Unavailable on this computer"
            } else if r.is_built_in {
                "Built in"
            } else if r.state == "missing" && r.has_model_files {
                "Incomplete download"
            } else {
                r.state_label()
            };
            if !(active && r.installed() && r.platform_supported && !r.is_built_in) {
                state = state.child(muted(format!("{key}-state"), label, cx));
            }
            let needs_download = !r.is_built_in && !r.installed();
            if r.platform_supported && (needs_download || (!active && role_usable(role))) {
                let id = r.id.clone();
                let use_for = (!active && role_usable(role)).then(|| role.to_owned());
                let action = match (
                    r.is_built_in || r.installed(),
                    use_for.is_some(),
                    r.state.starts_with("corrupt:"),
                ) {
                    (true, _, _) => "Use",
                    (false, true, _) => "Download and use",
                    (false, false, true) => "Download again",
                    _ => "Download",
                };
                let opener = self.model_row_focus(format!("{key}-use"), cx);
                actions = actions.child(
                    Button::new(format!("{key}-action"))
                        .small()
                        .label(action)
                        .accessibility_label(format!("{action} {name}"))
                        .track_focus(&opener)
                        .map(|button| {
                            kit::disable_with_reason(
                                button,
                                busy,
                                "Wait for the current model action to finish.",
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
                        .label("Delete")
                        .accessibility_label(format!("Delete {name}"))
                        .track_focus(&opener)
                        .map(|button| {
                            kit::disable_with_reason(
                                button,
                                busy,
                                "Wait for the current model action to finish.",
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
                .tooltip(if details {
                    "Hide model details"
                } else {
                    "Show model details"
                })
                .accessibility_label(format!(
                    "{} details for {name}",
                    if details { "Hide" } else { "Show" }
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
                    "Licence not verified",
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
                    bytes(r.bytes),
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
                        .truncate(),
                );
                if !r.download_hosts.is_empty() {
                    info = info.child(
                        muted(
                            format!("{key}-host"),
                            format!("Source · {}", r.download_hosts.join(", ")),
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
                            format!("Licence · {}", r.license),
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
                        .map(|lang| crate::ui::format::language_name(lang))
                        .collect::<Vec<_>>()
                        .join(", ");
                    info = info.child(muted(format!("{key}-languages"), languages, cx).w_full());
                }
                el.child(info)
            })
            .when_some(
                match pull {
                    Some(PullState::Failed(e)) => Some((StatusKind::Failed, e.clone())),
                    Some(PullState::Cancelled) => {
                        Some((StatusKind::Done, "Download cancelled.".into()))
                    }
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
                        .map(|(kind, words)| {
                            kit::status_line(format!("{key}-use-result"), *kind, words.clone(), cx)
                                .w_full()
                        }),
                )
            })
            .when_some(
                catalog.removal().filter(|(id, _)| id == &r.id),
                |el, (_, (kind, words))| {
                    el.child(
                        kit::status_line(format!("{key}-remove-result"), *kind, words.clone(), cx)
                            .w_full(),
                    )
                },
            )
    }

    fn render_your_voice(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let e = &self.enrollment;
        let bytes: u64 = e.files.iter().map(|(_, b)| b).sum();
        let mut el = kit::stack().w_full()
            .child(self.render_local_model_picker(
                "settings-speaker-model", "Speaker recognition model", "speaker_embedding",
                &self.state.read(cx).config().profile.speaker_embedding.clone(), cx,
            ))
            .child(heading("settings-enrollment-heading", "Your voice reading").mt_2())
            .child(muted(
                "settings-enrollment-note",
                "The text you read aloud in setup is kept with your person, so BroScribe can learn your voice again if you change the speaker recognition model.",
                cx,
            ))
            .child(Button::new("settings-voice-record")
                .label(if e.saved { "Record your voice again" } else { "Record your voice" })
                .self_start()
                .on_click(cx.listener(|this, _, window, cx| this.open_setup_step(Step::Voice, window, cx))))
            .child(kit::disclosure("settings-voice-details", "More about the readings", e.details, cx,
                |this, _, cx| {
                    this.enrollment.details = !this.enrollment.details;
                    cx.notify();
                }))
            .when(e.details, |el| el.child(muted("settings-voice-retention",
                "Recording again, forgetting your voice or choosing Until transcribed removes the saved reading. BroScribe deletes the short confirmation and practice recordings after use.", cx)));
        if let Some(err) = &e.error {
            el = el.child(kit::status_line(
                "settings-enrollment-state",
                StatusKind::Failed,
                err.clone(),
                cx,
            ));
        } else if !e.loaded {
            el = el.child(kit::status_line(
                "settings-enrollment-state",
                StatusKind::Pending,
                "Looking for your voice reading…",
                cx,
            ));
        } else if e.files.is_empty() {
            el = el.child(muted(
                "settings-enrollment-state",
                if e.saved {
                    "Your voice is saved. No voice reading is kept."
                } else {
                    "Not recorded yet"
                },
                cx,
            ));
        } else {
            let count = e.files.len() as u64;
            let reading = if count == 1 {
                "Voice reading kept".to_owned()
            } else {
                format!("{count} voice readings kept")
            };
            el = el.child(text_line(
                "settings-enrollment-state",
                Role::Label,
                format!("{reading} · {}", crate::ui::format::bytes(bytes)),
            ));
            el = el.child(
                Button::new("enrollment-delete")
                    .label(if e.deleting {
                        "Deleting…"
                    } else {
                        "Delete voice reading"
                    })
                    .outline()
                    .self_start()
                    .track_focus(&self.enrollment_delete_focus)
                    .map(|button| {
                        crate::ui::kit::disable_with_reason(
                            button,
                            e.deleting,
                            "BroScribe is deleting the kept reading.",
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

    fn render_privacy(&self, cx: &mut Context<Self>) -> impl IntoElement {
        use broscribe_platform::HostPlatform;
        let calendar = match NativePlatform::host_platform() {
            HostPlatform::MacOs => {
                "BroScribe reads event titles and attendees from the Apple calendars you allow and the Microsoft 365 or Google calendars you connect. Calendar services receive no recordings or transcripts."
            }
            HostPlatform::Windows | HostPlatform::Linux => {
                "BroScribe signs in to read event titles and attendees of the Microsoft 365 and Google calendars you choose. Calendar services receive no recordings or transcripts."
            }
        };
        let channels = [
            (
                "providers",
                "AI providers",
                "When you run a summary or template, BroScribe sends transcript text and related text context to the provider you enabled. Audio and voice data are never sent to AI providers.",
                SettingsPage::SummariesAndAi,
            ),
            (
                "search",
                "Search providers",
                "A search provider receives transcript text to build the search index.",
                SettingsPage::SpeechModels,
            ),
            (
                "tools",
                "AI tools",
                "Tools you connect through MCP or the terminal command can read your meetings. Each tool governs what it sends to its own AI service.",
                SettingsPage::AiTools,
            ),
            ("calendars", "Calendars", calendar, SettingsPage::Calendars),
            (
                "updates",
                "Updates",
                "When automatic checks are on, BroScribe asks its update feed for new versions shortly after it starts if a check is due, then every 6 hours.",
                SettingsPage::Updates,
            ),
            (
                "downloads",
                "Model downloads",
                "Downloading a model contacts the host listed for it.",
                SettingsPage::SpeechModels,
            ),
        ];
        kit::stack()
            .items_stretch()
            .gap(kit::SPACE_6)
            .child(settings_group(cx).child(kit::section("privacy-local", "Stays on this computer", true,
                div().child(muted("settings-privacy-local",
                    "Recordings, transcripts, voice data and the search index stay in your library folder on this computer. Transcription and speaker recognition run on this computer.", cx)
                    .text_role(TextRole::Body)))))
            .child(settings_group(cx).child(kit::section("privacy-optional", "Leaves only when you turn it on", true,
                settings_row_list(cx).children(channels.into_iter().enumerate().map(|(index, (id, label, note, page))|
                    settings_list_row(index != 0, cx).child(kit::field_row(
                        format!("privacy-{id}"), label, Some((format!("privacy-{id}-note").into(), note.into())),
                        self.use_vertical_fields(cx),
                        |_| Button::new(format!("privacy-open-{id}")).label(format!("Open {}", page.title())).ghost()
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.set_page(page, window, cx);
                                this.focus_first_control(window, cx);
                            })),
                        cx,
                    ))
                )))))
            .child(settings_group(cx).child(kit::field_row("privacy-forget", "Forget a person or a voice",
                Some(("privacy-forget-note".into(), "Deletes their voice samples. Meetings keep their transcripts.".into())),
                self.use_vertical_fields(cx), |_| Button::new("privacy-open-people").label("Open People")
                    .on_click(cx.listener(|this, _, _, cx| this.state.update(cx, |state, cx| {
                        state.navigate(crate::state::Route::People { person: None }, cx);
                        cx.emit(crate::state::AppEvent::OpenMainWindow);
                    }))), cx)))
    }

    fn render_summaries(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let config = self.state.read(cx).config();
        let providers = self.providers.read(cx);
        let rows = providers.summary_rows(config);
        let current = rows
            .iter()
            .find(|row| config.profile.llm.is_empty() || config.profile.llm.contains(&row.id));
        let saving = rows.iter().any(|row| providers.is_configuring(&row.id));
        let selected = current.map_or("", |row| row.id.as_str());
        let enabled = config.auto_enrich == AutoEnrich::New;
        let control = Switch::new("settings-auto-enrich")
            .when(self.use_vertical_fields(cx), |switch| switch.large())
            .checked(enabled)
            .disabled(self.saving.contains("summary-mode"))
            .on_change(cx.listener(|this, checked, _, cx| {
                this.set_auto_enrich(
                    if *checked {
                        AutoEnrich::New
                    } else {
                        AutoEnrich::Off
                    },
                    cx,
                );
            }));
        kit::stack().w_full()
            .child(switch_setting(
                "settings-auto-enrich-title",
                "settings-auto-enrich-state",
                "Summarise imported recordings automatically",
                ("settings-auto-enrich-note", "When you import a single recording, your AI provider summarises it. Meetings you record, and folder imports, are summarised when you ask."),
                enabled,
                control,
                cx,
            ))
            .children(self.setting_notice("summary-mode", cx))
            .when(rows.is_empty(), |el| el.child(kit::status_line("summary-no-provider", StatusKind::Attention,
                "No AI provider is turned on, so nothing is summarised automatically.", cx)))
            .child(kit::field_row("summary-provider-label", "Summarise with",
                Some(("summary-provider-note".into(), "Used for automatic summaries and the templates that run after them. In a meeting you can choose another provider for any run.".into())),
                self.use_vertical_fields(cx), |label| crate::ui::select::Picker::new("summary-provider", label,
                    if rows.is_empty() {
                        vec![crate::ui::select::OptionItem::new("", "Turn on an AI provider first.")]
                    } else {
                        rows.iter().map(|row| crate::ui::select::OptionItem::new(&row.id, row.name.clone())).collect()
                    }, selected, cx,
                    |this, id, _, cx| this.providers.update(cx, |view, cx| view.prefer(id.to_owned(), cx)))
                    .disabled(rows.is_empty() || saving), cx))
            .when(current.is_none(), |el| el.child(Button::new("summary-open-providers").label("Open AI providers").ghost()
                .on_click(cx.listener(|this, _, window, cx| {
                    this.focus_summary_section(SummarySettingsSection::Providers, window, cx);
                }))))
            .when(saving, |el| el.child(kit::status_line("summary-provider-pending", StatusKind::Pending, "Saving…", cx)))
            .children(rows.iter().filter_map(|row| providers.result(&row.id, super::providers::ProviderControl::Consent))
                .filter_map(|result| result.as_ref().err())
                .enumerate().map(|(i, cause)| kit::status_line(("summary-provider-error", i), StatusKind::Failed, cause.clone(), cx)))
    }

    fn render_summary_instructions(&self, cx: &Context<Self>) -> impl IntoElement {
        let length = self.summary_instructions.read(cx).value().chars().count();
        let dirty = self.instructions_dirty(cx);
        let invalid = length > broscribe_core::config::INSTRUCTIONS_MAX_CHARS;
        kit::stack().w_full()
            .child(heading("settings-summary-instructions-heading", "Summary instructions"))
            .child(kit::field("settings-summary-instructions-title", "What should summaries focus on?",
                Some(("settings-summary-instructions-note".into(),
                    "Used for every summary unless you change it for one run in the meeting. It can set emphasis, language and length. The summary keeps its sections.".into())),
                |label| Textarea::new(&self.summary_instructions).h(gpui::rems(6.)).aria_label(label)
                    .disabled(self.instructions_saving), cx))
            .child(div().w_full().flex().justify_between().items_center()
                .child(row().child(Button::new("summary-instructions-save").label("Save")
                    .outline()
                    .disabled(self.instructions_saving || !dirty || invalid)
                    .on_click(cx.listener(|this, _, _, cx| this.save_summary_instructions(cx))))
                    .when(dirty, |row| row
                        .child(Button::new("summary-instructions-revert").label("Revert").ghost().disabled(self.instructions_saving)
                            .on_click(cx.listener(|this, _, window, cx| this.revert_instructions(window, cx))))
                        .child(muted("summary-instructions-unsaved", "Unsaved changes", cx))))
                .child(if invalid {
                    kit::status_line("summary-instructions-count", StatusKind::Failed, format!("{length} / 4,000"), cx)
                } else {
                    muted("summary-instructions-count", format!("{length} / 4,000"), cx)
                }))
            .when_some(self.instructions_notice.clone(), |el, (text, error)| el.child(kit::status_line(
                "settings-summary-instructions-notice", if error { StatusKind::Failed } else { StatusKind::Done }, text, cx)))
    }

    fn render_search_model(&self, cx: &mut Context<Self>) -> impl IntoElement {
        use crate::ui::select::{OptionItem, Picker};
        use broscribe_core::config::{TEXT_EMBEDDING_OFF, is_text_embedding_off};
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
            .map(|row| Self::local_model_option(catalog.list(), row, "text_embedding", None))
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
                OptionItem::new(value, label).detail(Some("Server · sends transcript text".into())),
            );
        }
        options.push(
            OptionItem::new(TEXT_EMBEDDING_OFF, "Off").detail(Some("Keyword search only".into())),
        );
        let local_active = local.into_iter().find(|row| row.id == active);
        if !options.iter().any(|option| option.value == active_value) {
            options.push(Self::model_picker_fallback(catalog, active));
        }
        let focus = Rc::new(RefCell::new(None));
        let capture = focus.clone();
        let download_focus = focus.clone();
        kit::stack()
            .w_full()
            .child(heading("settings-search-model", "Search by meaning"))
            .child(kit::field_row(
                "settings-search-by-meaning",
                "Search by meaning",
                Some((
                    "settings-search-description".into(),
                    "Finds meetings by what was meant. Keyword search always works.".into(),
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
                    "Transcript text is sent to that server to build the search index.",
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
                    let name = catalog.list().model_name(&id);
                    let downloading = catalog.pulls().get(&id).is_some_and(PullState::in_progress);
                    let cancel = id.clone();
                    group
                        .child(kit::status_line(
                            "search-model-download-needed",
                            StatusKind::Attention,
                            format!("Search by meaning needs {name} ({}).", bytes(row.bytes)),
                            cx,
                        ))
                        .child(
                            Button::new("search-model-download")
                                .label(if downloading { "Cancel" } else { "Download" })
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
                        "Refreshing search…",
                        cx,
                    ))
                },
            )
            .children(self.render_model_switch("text_embedding", cx))
    }
}

#[test]
fn saved_word_tooltip_width_scales_with_text_size() {
    let mut tooltip = saved_word_tooltip("Acorn Labs".into());
    assert_eq!(
        tooltip.style().max_size.width,
        Some(gpui::rems(22.5).into())
    );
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
    label: &'static str,
    note: (&'static str, &'static str),
    enabled: bool,
    control: Switch,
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
    let help = muted(note.0, note.1, cx);
    #[cfg(test)]
    let help = gpui::base::TestSupportExt::test_support(help);
    kit::stack().items_stretch().w_full().child(
        div()
            .flex()
            .gap(kit::SPACE_2)
            .items_start()
            .child(
                div()
                    .flex_none()
                    .pt(kit::SPACE_HALF)
                    .child(kit::focus_target(control.accessibility_label(label))),
            )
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
                                text_line(label_id, Role::Label, label).text_role(TextRole::Label),
                            )
                            .child(
                                div()
                                    .id(state_id)
                                    .spoken(Role::Label, format!("{label} · {words}"))
                                    .text_role(TextRole::Caption)
                                    .text_color(cx.theme().muted_foreground)
                                    .child(words),
                            ),
                    )
                    .child(help),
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

const PANE_BREAKPOINT: gpui::Rems = gpui::rems(40.);
const SETTINGS_NAV_WIDTH: gpui::Rems = gpui::rems(13.);
const SETTINGS_CONTENT_WIDTH: gpui::Rems = gpui::rems(42.);

fn narrow_settings(window: &Window) -> bool {
    window.viewport_size().width < PANE_BREAKPOINT.to_pixels(window.rem_size())
}

fn page_icon(page: SettingsPage) -> SharedString {
    crate::ui::icons::settings_page_icon(page).path()
}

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

/// The Settings page title, a heading.
#[cfg(test)]
pub(super) fn settings_title() -> Stateful<Div> {
    title("settings-title", "Settings")
}

impl SettingsView {
    pub(super) fn show_narrow_list(&self, window: &Window) -> bool {
        !self.embedded && narrow_settings(window) && self.narrow_page_cursor.is_some()
    }

    fn select_sidebar_page(
        &mut self,
        page: SettingsPage,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if narrow_settings(window) {
            self.set_page(page, window, cx);
            self.focus_first_control(window, cx);
        } else {
            self.page_list_focus.focus(window, cx);
            self.set_page(page, window, cx);
        }
    }

    fn render_sidebar(
        &self,
        page: SettingsPage,
        window: &Window,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let locale = crate::i18n::locale(cx);
        let saving_help = crate::i18n::t_in(locale, crate::i18n::Key::SettingsSavingHelp);
        let narrow = narrow_settings(window);
        let cursor = if narrow {
            self.narrow_page_cursor.unwrap_or(page)
        } else {
            page
        };
        let pane_list_focused = self.page_list_focus.is_focused(window);
        let list = kit::scroll_y("settings-pages")
            .track_scroll(&self.page_list_scroll)
            .debug_selector(|| "settings-pages".into())
            .role(Role::ListBox)
            .aria_label(crate::i18n::t_in(
                locale,
                crate::i18n::Key::SettingsPanesAria,
            ))
            .set_size(SettingsPage::ALL.len())
            .aria_description(saving_help)
            .track_focus(&self.page_list_focus.clone().tab_index(0).tab_stop(true))
            .on_key_down(
                cx.listener(move |this, event: &gpui::KeyDownEvent, window, cx| {
                    if event.keystroke.modifiers.modified() {
                        return;
                    }
                    let pages = &SettingsPage::ALL;
                    let current = pages
                        .iter()
                        .position(|item| *item == cursor)
                        .unwrap_or_default();
                    let next = match event.keystroke.key.as_str() {
                        "up" => (current + pages.len() - 1) % pages.len(),
                        "down" => (current + 1) % pages.len(),
                        "home" => 0,
                        "end" => pages.len() - 1,
                        "enter" | "space" => {
                            this.select_sidebar_page(cursor, window, cx);
                            cx.stop_propagation();
                            return;
                        }
                        _ => return,
                    };
                    if narrow {
                        this.narrow_page_cursor = Some(pages[next]);
                        cx.notify();
                    } else {
                        this.set_page(pages[next], window, cx);
                    }
                    let scroll = this.page_list_scroll.clone();
                    window.on_next_frame(move |_, _| scroll.scroll_to_item(next));
                    cx.stop_propagation();
                }),
            )
            .flex()
            .flex_col()
            .gap(kit::SPACE_HALF)
            .min_h_0()
            .flex_1()
            .when(narrow, |list| {
                list.p(kit::SPACE_1)
                    .rounded(kit::RADIUS_CARD)
                    .border_1()
                    .border_color(cx.theme().border)
            })
            .children(
                SettingsPage::ALL
                    .into_iter()
                    .enumerate()
                    .map(|(index, item)| {
                        let selected = item == page;
                        let item_title = item.title_in(locale);
                        let row = div()
                            .id(("settings-page", index))
                            .debug_selector(move || format!("settings-page-{index}"))
                            .role(Role::ListBoxOption)
                            .aria_label(item_title)
                            .in_set(index, SettingsPage::ALL.len())
                            .flex_none()
                            .min_w_0()
                            .min_h(kit::CONTROL_MD)
                            .px(kit::SPACE_3)
                            .py(kit::SPACE_HALF)
                            .flex()
                            .items_center()
                            .gap(kit::SPACE_2)
                            .text_role(TextRole::Label)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.select_sidebar_page(item, window, cx)
                            }))
                            .child(
                                gpui::svg()
                                    .path(page_icon(item))
                                    .size(kit::SPACE_4)
                                    .flex_none()
                                    .text_color(kit::sidebar_icon_colour(selected, cx)),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .whitespace_normal()
                                    .child(item_title),
                            );
                        kit::sidebar_item(row, selected, pane_list_focused && item == cursor, cx)
                            .when(item == cursor, |row| row.aria_active_descendant())
                    }),
            )
            .child(
                // The listbox description reads this help without adding a non-option child.
                div()
                    .flex_none()
                    .mt_auto()
                    .pt(kit::SPACE_3)
                    .pl(kit::SPACE_2)
                    .pr(kit::SPACE_2)
                    .text_role(TextRole::Caption)
                    .text_color(cx.theme().muted_foreground)
                    .child(saving_help),
            );
        div()
            .id("settings-sidebar")
            .flex_none()
            .h_full()
            .flex()
            .flex_col()
            .gap(kit::SPACE_3)
            .p(kit::SPACE_2)
            .when_else(
                narrow,
                |el| {
                    el.w_full().p(kit::SPACE_4).child(title(
                        "settings-list-title",
                        crate::i18n::t_in(locale, crate::i18n::Key::SettingsTitle),
                    ))
                },
                |el| {
                    el.w(SETTINGS_NAV_WIDTH)
                        .bg(cx.theme().sidebar)
                        .border_r_1()
                        .border_color(cx.theme().sidebar_border)
                },
            )
            .child(list)
    }

    fn render_page_header(&self, page: SettingsPage, cx: &App) -> Div {
        let locale = crate::i18n::locale(cx);
        kit::stack()
            .gap(kit::SPACE_1)
            .flex_none()
            .items_stretch()
            .child(title("settings-page-title", page.title_in(locale)))
            .child(
                muted("settings-page-description", pane_intro_in(locale, page), cx)
                    .text_role(TextRole::Body),
            )
    }

    fn render_narrow_back_button(&self, page: SettingsPage, cx: &Context<Self>) -> Button {
        let locale = crate::i18n::locale(cx);
        kit::design_button(
            "settings-all-panes",
            crate::i18n::t_in(locale, crate::i18n::Key::SettingsAllPanes),
            kit::ActionStyle {
                variant: kit::ActionVariant::Ghost,
                before: Some(gpui::assets::IconName::ArrowLeft),
                ..Default::default()
            },
            cx,
            move |this, window, cx| {
                this.narrow_page_cursor = Some(page);
                let locale = crate::i18n::locale(cx);
                window.set_window_title(&crate::ui::windows::title_in(
                    locale,
                    crate::i18n::t_in(locale, crate::i18n::Key::SettingsTitle),
                ));
                this.page_list_focus.focus(window, cx);
                let scroll = this.page_list_scroll.clone();
                if let Some(index) = SettingsPage::ALL.iter().position(|item| *item == page) {
                    window.on_next_frame(move |_, _| scroll.scroll_to_item(index));
                }
                cx.notify();
            },
        )
    }

    fn settings_frame_title(list_only: bool, page: SettingsPage, cx: &App) -> &'static str {
        let locale = crate::i18n::locale(cx);
        if list_only {
            crate::i18n::t_in(locale, crate::i18n::Key::SettingsTitle)
        } else {
            page.title_in(locale)
        }
    }

    fn render_window_page(
        &self,
        page: SettingsPage,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let locale = crate::i18n::locale(cx);
        let narrow = !self.embedded && narrow_settings(window);
        let list_only = self.show_narrow_list(window);
        let sidebar = (!self.embedded && (!narrow || list_only))
            .then(|| self.render_sidebar(page, window, cx));
        let mut content = kit::scroll_y("settings-page-content")
            .track_scroll(&self.page_scroll)
            .track_focus(&self.pane_focus)
            .flex()
            .flex_col()
            .gap(if narrow { kit::SPACE_4 } else { kit::SPACE_6 })
            .p(if narrow {
                kit::SPACE_4
            } else {
                kit::DESK_PADDING
            })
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
            SettingsPage::General => self.append_general_pane(content, narrow, window, cx),
            SettingsPage::Recording => content
                .child(group(cx).child(self.render_mic(cx)))
                .child(group(cx).child(self.render_meeting_apps(cx)))
                .child(group(cx)
                    .child(heading("settings-while-recording", "While recording"))
                    .child(self.render_consent_reminder(cx))
                    .child(self.render_live_identity(cx))
                    .child(self.render_speaker_activity(cx))
                    .child(self.render_visual_fallback(cx)))
                .child(group(cx).child(self.render_system_checks(cx))),
            SettingsPage::SpeechAndVoices => content
                .children(SpeechAndVoicesCard::ORDER.map(|card| {
                    let card_group = group(cx);
                    match card {
                        SpeechAndVoicesCard::ModelStatus => {
                            self.render_speech_model_status_summary(cx)
                        }
                        SpeechAndVoicesCard::Language => card_group
                            .child(heading("settings-language-group", "Language"))
                            .child(self.render_default_language(cx)),
                        SpeechAndVoicesCard::WordList => {
                            card_group.child(self.render_word_list(cx))
                        }
                        SpeechAndVoicesCard::SpeakerGrouping => {
                            card_group.child(self.render_speaker_grouping(cx))
                        }
                        SpeechAndVoicesCard::YourVoice => card_group
                            .track_focus(&self.your_voice_focus)
                            .child(heading("settings-your-voice", "Your voice"))
                            .child(self.render_your_voice(cx))
                            .child(self.render_uncalibrated_me(cx)),
                    }
                }))
                .child(group(cx).child(self.render_speaker_naming(cx)))
                .child(self.render_recheck(cx)),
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
                .child(group(cx).child(self.search_providers.clone()))
                .child(
                    group(cx)
                        .child(heading("settings-search-index-help", "Search index"))
                        .child(muted(
                            "settings-search-index-description",
                            "If search misses meetings, check the library and rebuild the index in About.",
                            cx,
                        ))
                        .child(
                            kit::text_action(
                                "settings-search-index-open",
                                format!("Open {}", SettingsPage::About.title()),
                                cx,
                                |this, window, cx| {
                                    this.set_page(SettingsPage::About, window, cx);
                                    this.focus_first_control(window, cx);
                                },
                            )
                            .self_start(),
                        ),
                ),
            SettingsPage::Dictation => content.child(group(cx).child(
                muted(
                    "settings-dictation-placeholder",
                    crate::i18n::t_in(locale, crate::i18n::Key::SettingsDictationPlaceholder),
                    cx,
                )
                .text_role(TextRole::Body),
            )),
            SettingsPage::Storage => {
                let config = self.state.read(cx).config().clone();
                let handling_status = self.setting_notice("import-handling", cx);
                content
                    .child(
                        group(cx)
                            .child(heading("settings-library-group", "Library"))
                            .child(self.render_library_setting(cx)),
                    )
                    .child(group(cx).child(self.render_disk_use(cx)))
                    .child(group(cx).child(heading("settings-imports-group", "Imports")).child(storage_imports(
                        config.import_handling, cx,
                        |this: &mut Self, handling, cx| this.set_handling(handling, cx),
                        handling_status,
                    )))
                    .child(group(cx).debug_selector(|| "settings-retention-card".into()).child(storage_retention(
                        config.retention,
                        &self.retention_days,
                        &self.retention,
                        cx,
                        |this: &mut Self, rule, trigger, window, cx| {
                            this.set_retention(rule, trigger, window, cx)
                        },
                    ))
                    .children(self.setting_notice("retention-days", cx))
                    .children(self.setting_notice("retention", cx))
                    .child(self.render_apply_retention(cx)))
            }
            SettingsPage::SummariesAndAi => content
                .child(group(cx).id("summary-settings-providers")
                    .track_focus(&self.summary_section_focus[0])
                    .child(self.providers.clone()))
                .child(group(cx).id("summary-settings-automatic")
                    .track_focus(&self.summary_section_focus[1])
                    .child(heading("settings-automatic-summaries", "Automatic summaries"))
                    .child(self.render_summaries(cx)))
                .child(group(cx).child(self.render_summary_instructions(cx)))
                .child(self.render_bulk_summary(cx)),
            SettingsPage::SummaryTemplates => content.child(
                group(cx)
                    .id("summary-settings-templates")
                    .track_focus(&self.summary_section_focus[2])
                    .child(heading("settings-templates-heading", "Templates"))
                    .child(self.templates.clone()),
            ),
            SettingsPage::Calendars => content.child(self.integrations.clone()),
            SettingsPage::Notifications => content.child(group(cx).child(
                muted(
                    "settings-notifications-placeholder",
                    crate::i18n::t_in(locale, crate::i18n::Key::SettingsNotificationsPlaceholder),
                    cx,
                )
                .text_role(TextRole::Body),
            )),
            SettingsPage::AiTools => content.child(self.agents.clone()),
            SettingsPage::Privacy => content
                .child(self.render_privacy(cx))
                .child(group(cx)
                    .child(heading("settings-removal-heading", "Remove BroScribe"))
                    .child(self.uninstall_button(cx))),
            SettingsPage::Updates => content.children(self.updates.iter().cloned()),
            SettingsPage::About => content.children(self.render_help(cx)),
        };
        if self.embedded {
            return settings_landmark_in(locale)
                .size_full()
                .flex()
                .flex_col()
                .min_h_0()
                .bg(cx.theme().background)
                .children(
                    self.library_switch_status(cx)
                        .map(|status| status.flex_none().p(kit::SPACE_4)),
                )
                .child(content)
                .into_any_element();
        }
        let pane = (!list_only).then(|| {
            div()
                .id("settings-desk")
                .flex()
                .flex_col()
                .h_full()
                .flex_1()
                .min_w_0()
                .bg(cx.theme().background)
                .when(narrow, |el| {
                    el.child(
                        self.render_narrow_back_button(page, cx)
                            .debug_selector(|| "settings-all-panes".into())
                            .self_start()
                            .m(kit::SPACE_2),
                    )
                })
                .child(content)
        });
        crate::ui::chrome::framed(
            Self::settings_frame_title(list_only, page, cx),
            settings_landmark_in(locale)
                .size_full()
                .flex()
                .flex_col()
                .children(
                    self.library_switch_status(cx)
                        .map(|status| status.flex_none().p(kit::SPACE_4)),
                )
                .child(
                    div()
                        .flex()
                        .flex_1()
                        .min_h_0()
                        .children(sidebar)
                        .children(pane),
                ),
            window,
        )
    }
}

impl Render for SettingsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if std::mem::take(&mut self.your_voice_pending) {
            let anchor = self.your_voice_focus.clone();
            let scroll = self.page_scroll.clone();
            window.on_next_frame(move |window, cx| {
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
            if narrow_settings(window) {
                if self.page_list_focus.is_focused(window) && self.narrow_page_cursor.is_none() {
                    self.narrow_page_cursor = Some(page);
                    self.refresh_window_title(window, cx);
                }
            } else if self.narrow_page_cursor.take().is_some() {
                self.refresh_window_title(window, cx);
            }
            if page == SettingsPage::Storage
                && !self.show_narrow_list(window)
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
            .child(row().child(settings_title()).child(
                Button::new("open-setup").label("Setup assistant").on_click(
                    cx.listener(|this, _: &ClickEvent, window, cx| this.open_setup(window, cx)),
                ),
            ))
            .children(self.setting_notice("retention", cx))
            .children(self.library_switch_status(cx))
            .child(self.render_general(cx))
            .child(heading("settings-storage", "Storage & retention").mt_3())
            .child(storage)
            .child(self.render_models(cx))
            .child(heading("settings-privacy", "Privacy"))
            .child(self.render_privacy(cx))
            .child(self.render_your_voice(cx))
            .child(self.providers.clone())
            .child(heading("settings-summaries", "Summaries"))
            .child(self.render_summaries(cx))
            .child(self.render_summary_instructions(cx))
            .child(heading("settings-templates-heading", "Templates").mt_3())
            .child(self.templates.clone())
            .child(muted(
                "settings-integrations-hint",
                crate::views::integrations::calendar_settings_hint(),
                cx,
            ))
            .into_any_element()
    }
}
