//! Settings › Recording pane: microphone, in-call recognition, meeting
//! app detection policies, and system checks.

use broscribe_core::config::UiSpeakerNaming;
use broscribe_platform::{HostPlatform, SystemSettingsOpener as _};

use crate::i18n::{self, Key};

use super::render::{settings_card, settings_card_row, settings_section};
use super::*;

const MIC_CHANNEL: &str = "mic-channel";
pub(super) const DICTATION_CHANNEL: &str = "dictation-channel";

impl PermissionStatusBadge {
    pub(super) fn tone_and_key(self) -> (kit::BadgeTone, Key) {
        match self {
            Self::Allowed => (kit::BadgeTone::Strong, Key::SettingsRecordingPermAllowed),
            Self::NotAllowed => (
                kit::BadgeTone::Attention,
                Key::SettingsRecordingPermNotAllowed,
            ),
            Self::NotAsked => (kit::BadgeTone::Quiet, Key::SettingsRecordingPermNotAsked),
            Self::Unknown => (kit::BadgeTone::Quiet, Key::SettingsRecordingPermUnknown),
        }
    }
}

impl SettingsView {
    pub(super) fn append_recording_pane(
        &self,
        content: kit::ScrollArea,
        cx: &mut Context<Self>,
    ) -> kit::ScrollArea {
        let recording_card = settings_card(cx)
            .child(settings_card_row(false, cx).child(self.render_mic(cx)))
            .children(self.channel_row(
                self.state.read(cx).config().audio.pinned_mic.as_deref(),
                self.mics.pinning,
                cx,
            ))
            .children(self.channel_notice(cx))
            .child(settings_card_row(true, cx).child(self.render_live_identity(cx)))
            .child(settings_card_row(true, cx).child(self.render_speaker_activity(cx)))
            .child(settings_card_row(true, cx).child(self.render_visual_fallback(cx)))
            .child(settings_card_row(true, cx).child(self.render_consent_reminder(cx)));
        content
            .child(recording_card)
            .child(self.render_meeting_apps(cx))
            .child(settings_card(cx).child(self.render_browser_calls(cx)))
            .child(self.render_system_checks(cx))
    }

    pub(super) fn render_consent_reminder(&self, cx: &Context<Self>) -> impl IntoElement {
        self.config_switch_row(
            [
                "consent-reminder-label",
                "consent-reminder-state",
                "consent-reminder-help",
                "consent-reminder",
            ],
            "consent-reminder",
            [
                Key::SettingsRecordingConsentTitle,
                Key::SettingsRecordingConsentNote,
            ],
            self.state.read(cx).config().consent_reminder,
            |config, on| config.consent_reminder = on,
            cx,
        )
    }

    /// `[detect] browser_calls`, read by the recording agent.
    fn render_browser_calls(&self, cx: &Context<Self>) -> Div {
        settings_card_row(false, cx).child(self.config_switch_row(
            [
                "browser-calls-label",
                "browser-calls-state",
                "browser-calls-help",
                "browser-calls",
            ],
            "browser-calls",
            [
                Key::SettingsRecordingBrowserCallsTitle,
                Key::SettingsRecordingBrowserCallsNote,
            ],
            self.state.read(cx).config().detect.browser_calls_enabled(),
            |config, on| config.detect.browser_calls = Some(on),
            cx,
        ))
    }

    /// `[live] identity`, read by the recording agent while it records.
    pub(super) fn render_live_identity(&self, cx: &mut Context<Self>) -> impl IntoElement {
        self.config_switch_row(
            [
                "settings-live-identity-title",
                "settings-live-identity-state",
                "settings-live-identity-note",
                "live-identity",
            ],
            "live-identity",
            [
                Key::SettingsRecordingLiveIdentityTitle,
                Key::SettingsRecordingLiveIdentityNote,
            ],
            self.state.read(cx).config().live_identity_enabled(),
            |config, on| config.live.identity = Some(on),
            cx,
        )
    }

    /// `[readers] speaker_activity` (`auto` | `suggest` | `off`).
    pub(super) fn render_speaker_activity(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let locale = i18n::locale(cx);
        let current = self.state.read(cx).config().readers.speaker_activity_mode();
        let saving = self.saving.contains("speaker-activity");
        let title_text = i18n::t_in(locale, Key::SettingsRecordingSpeakerActivityTitle);
        let note_key = match current {
            UiSpeakerNaming::Auto => Key::SettingsRecordingSpeakerActivityNoteAuto,
            UiSpeakerNaming::Suggest => Key::SettingsRecordingSpeakerActivityNoteSuggest,
            UiSpeakerNaming::Off => Key::SettingsRecordingSpeakerActivityNoteOff,
        };
        let mut group =
            ChoiceGroup::new(kit::choice_row(), "settings-speaker-activity", title_text)
                .segmented();
        for (ix, (choice, label_key)) in [
            (
                UiSpeakerNaming::Auto,
                Key::SettingsRecordingSpeakerActivityAuto,
            ),
            (
                UiSpeakerNaming::Suggest,
                Key::SettingsRecordingSpeakerActivitySuggest,
            ),
            (
                UiSpeakerNaming::Off,
                Key::SettingsRecordingSpeakerActivityOff,
            ),
        ]
        .into_iter()
        .enumerate()
        {
            group = group.option(kit::radio_option(
                ("speaker-activity", ix),
                i18n::t_in(locale, label_key),
                choice == current,
                !saving,
                cx,
                move |this, _, cx| this.set_speaker_activity(choice, cx),
            ));
        }
        kit::stack()
            .items_stretch()
            .child(kit::field_row(
                "settings-speaker-activity-title",
                title_text,
                Some((
                    "settings-speaker-activity-note".into(),
                    i18n::t_in(locale, note_key).into(),
                )),
                self.use_vertical_fields(cx),
                |_| group,
                cx,
            ))
            .children(self.setting_notice("speaker-activity", cx))
    }

    /// `[readers] visual_fallback` (`true` | `false`).
    pub(super) fn render_visual_fallback(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let on = self
            .state
            .read(cx)
            .config()
            .readers
            .visual_fallback_enabled();
        let host = NativePlatform::host_platform();
        let note_key = match host {
            HostPlatform::MacOs => Key::SettingsRecordingVisualFallbackNoteMacos,
            HostPlatform::Windows => Key::SettingsRecordingVisualFallbackNoteWindows,
            HostPlatform::Linux => Key::SettingsRecordingVisualFallbackNoteLinux,
        };
        self.config_switch_row(
            [
                "settings-visual-fallback-title",
                "settings-visual-fallback-state",
                "settings-visual-fallback-note",
                "visual-fallback",
            ],
            "visual-fallback",
            [Key::SettingsRecordingVisualFallbackTitle, note_key],
            on,
            |config, on| config.readers.visual_fallback = Some(on),
            cx,
        )
        .when(host == HostPlatform::Linux, |el| {
            el.child(self.render_linux_ocr_install(cx))
        })
    }

    /// Optional local OCR model install status & action on Linux.
    fn render_linux_ocr_install(&self, cx: &mut Context<Self>) -> Div {
        use broscribe_platform::visual::{LINUX_OCR_MODEL_BYTES, LINUX_OCR_MODEL_ID};
        let locale = i18n::locale(cx);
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
                    Some(p) => {
                        let pct = crate::ui::format::percent_in(locale, *p);
                        i18n::fmt_in(
                            locale,
                            Key::SettingsRecordingLinuxOcrDownloadingPct,
                            &[("pct", &pct)],
                        )
                    }
                    None => i18n::t_in(locale, Key::SettingsRecordingLinuxOcrDownloading).into(),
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
                                .label(i18n::t_in(locale, Key::CommonCancel))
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
                    i18n::t_in(locale, Key::SettingsRecordingLinuxOcrCanceling),
                    cx,
                ));
            }
            _ if installed => {
                box_el = box_el.child(kit::status_line(
                    "settings-linux-ocr-status",
                    kit::StatusKind::Done,
                    i18n::t_in(locale, Key::SettingsRecordingLinuxOcrInstalled),
                    cx,
                ));
            }
            _ if !NativePlatform::window_titles_available() => {
                box_el = box_el.child(kit::status_line(
                    "settings-linux-ocr-status",
                    kit::StatusKind::Attention,
                    i18n::t_in(locale, Key::SettingsRecordingLinuxOcrUnavailable),
                    cx,
                ));
            }
            _ => {
                let bytes = crate::ui::format::bytes_in(locale, size);
                box_el = box_el.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_2()
                        .child(kit::status_line(
                            "settings-linux-ocr-status",
                            kit::StatusKind::Attention,
                            i18n::fmt_in(
                                locale,
                                Key::SettingsRecordingLinuxOcrNotInstalled,
                                &[("bytes", &bytes)],
                            ),
                            cx,
                        ))
                        .child(
                            Button::new("settings-linux-ocr-download")
                                .label(i18n::t_in(locale, Key::SettingsRecordingLinuxOcrDownload))
                                .outline()
                                .disabled(busy)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.pull_model(LINUX_OCR_MODEL_ID.into(), None, None, cx);
                                })),
                        ),
                );
                if let Some(PullState::Failed(err)) = pull {
                    box_el = box_el.child(kit::status_line(
                        "settings-linux-ocr-error",
                        kit::StatusKind::Failed,
                        err.words_in(i18n::locale(cx)),
                        cx,
                    ));
                }
            }
        }
        box_el
    }

    fn mic_choices(&self, label: SharedString, cx: &Context<Self>) -> crate::ui::select::Picker {
        let locale = i18n::locale(cx);
        let pinned = self.state.read(cx).config().audio.pinned_mic.as_deref();
        let options = mic_options_in(locale, self.mics.devices.as_deref(), pinned)
            .into_iter()
            .map(MicOption::into_item)
            .collect();
        crate::ui::select::Picker::new(
            "settings-mic-options",
            label,
            options,
            pinned.unwrap_or_default(),
            cx,
            |this, id, _, cx| {
                this.setting_notices.remove(MIC_CHANNEL);
                this.pin_mic((!id.is_empty()).then(|| id.to_owned()), cx)
            },
        )
        .disabled(self.mics.pinning || self.saving_channel())
    }

    // Both pages edit the same preference, but each owns its feedback.
    pub(super) fn saving_channel(&self) -> bool {
        self.saving.contains(MIC_CHANNEL) || self.saving.contains(DICTATION_CHANNEL)
    }

    fn channel_control(&self) -> &'static str {
        match self.current_page() {
            SettingsPage::Dictation => DICTATION_CHANNEL,
            _ => MIC_CHANNEL,
        }
    }

    pub(super) fn channel_notice(&self, cx: &App) -> Option<Div> {
        self.setting_notice(self.channel_control(), cx)
            .map(|notice| settings_card_row(false, cx).pt_0().child(notice))
    }

    /// The preference follows the named device, even when it happens to be
    /// today's system default. Never write a preference for a default alias.
    pub(super) fn channel_row(
        &self,
        selected: Option<&str>,
        changing_mic: bool,
        cx: &Context<Self>,
    ) -> Option<Div> {
        use crate::ui::select::{OptionItem, Picker};
        let locale = i18n::locale(cx);
        let devices = self.mics.devices.as_deref()?;
        let device = devices
            .iter()
            .find(|d| selected.map_or(d.is_default, |id| id == d.id));
        let id = selected.or_else(|| device.map(|d| d.id.as_str()))?;
        let count = device.and_then(|d| d.input_channels).map_or(0, |n| n.get());
        let channels = &self.state.read(cx).config().audio.mic_channels;
        let has_picker = |id: &str, count: u16| {
            broscribe_core::audio::supports_input_channel(id)
                && (count >= 2 || channels.contains_key(id))
        };
        // The PipeWire default always opens a mix, even if the device list
        // identifies the physical node it follows.
        if selected.is_none() && id.starts_with("pipewire:") {
            if !devices.iter().any(|d| {
                (d.id == id || broscribe_core::audio::is_device_alias(id))
                    && has_picker(&d.id, d.input_channels.map_or(0, |n| n.get()))
            }) {
                return None;
            }
            return Some(settings_card_row(true, cx).child(muted(
                "settings-channel-default",
                i18n::t_in(locale, Key::SettingsRecordingChannelDefault),
                cx,
            )));
        }
        if !has_picker(id, count) {
            return None;
        }
        let saved = channels.get(id).copied();
        let label = i18n::t_in(locale, Key::SettingsRecordingChannelTitle);
        let mut options = vec![OptionItem::new(
            "average",
            i18n::t_in(locale, Key::SettingsRecordingChannelAverage),
        )];
        for number in 1..=count {
            let n = number.to_string();
            options.push(OptionItem::new(
                n.clone(),
                i18n::fmt_in(
                    locale,
                    Key::SettingsRecordingChannelNumber,
                    &[("number", &n)],
                ),
            ));
        }
        let missing = saved.filter(|n| n.get() > count);
        if let Some(number) = missing {
            let n = number.to_string();
            options.push(
                OptionItem::new(
                    n.clone(),
                    i18n::fmt_in(
                        locale,
                        Key::SettingsRecordingChannelSaved,
                        &[("number", &n)],
                    ),
                )
                .disabled(true),
            );
        }
        let help = i18n::fmt_in(
            locale,
            Key::SettingsRecordingChannelNote,
            &[("name", device.map_or(id, |d| d.name.as_str()))],
        );
        let target = id.to_owned();
        let busy = changing_mic || self.mics.loading || self.saving_channel();
        let picker = Picker::new(
            format!("settings-mic-channel-{id}"),
            label,
            options,
            saved.map_or_else(|| "average".into(), |n| n.to_string()),
            cx,
            move |this, value, _, cx| this.save_channel(&target, value, cx),
        )
        .disabled(busy);
        Some(
            settings_card_row(true, cx)
                .child(kit::field_row(
                    "settings-channel-title",
                    label,
                    Some(("settings-channel-note".into(), help.into())),
                    self.use_vertical_fields(cx),
                    move |_| div().w(gpui::rems(18.)).max_w_full().child(picker),
                    cx,
                ))
                .when(missing.is_some(), |el| {
                    el.child(kit::status_line(
                        "settings-channel-missing",
                        StatusKind::Attention,
                        i18n::t_in(locale, Key::SettingsRecordingChannelMissing),
                        cx,
                    ))
                })
                // Setup tests the recording input. Dictation can use a different one.
                .when(
                    self.current_page() == SettingsPage::Recording && device.is_some(),
                    |el| {
                        el.child(
                            div().child(kit::focus_target(
                                Button::new("settings-channel-test")
                                    .outline()
                                    .label(i18n::t_in(locale, Key::SettingsRecordingChannelTest))
                                    .disabled(busy)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.open_setup_step(Step::Permissions, window, cx);
                                    })),
                            )),
                        )
                        .children(self.setting_notice("mic-test", cx))
                    },
                ),
        )
    }

    fn save_channel(&mut self, device: &str, value: &str, cx: &mut Context<Self>) {
        let control = self.channel_control();
        if self.saving_channel() || !self.begin_save(control, cx) {
            return;
        }
        let command = if value == "average" {
            args(["audio", "channel", "--average", "--", device])
        } else {
            args(["audio", "channel", "--channel", value, "--", device])
        };
        let state = self.state.clone();
        let task = state.read(cx).run_cli(command, ChildKind::Command, cx);
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let reload = state
                .update(cx, |state, cx| state.reload_config_checked(cx))
                .await;
            let _ = this.update(cx, |view, cx| {
                match result {
                    Err(error) => {
                        // The device or its format may have changed since listing.
                        view.load_mics(cx);
                        view.finish_command_save(control, Key::SettingsSaveFailed, Err(error), cx);
                    }
                    Ok(_) => view.finish_command_save(
                        control,
                        Key::SettingsRecordingChannelRefresh,
                        reload.map(|_| ()).map_err(|error| error.into_cli_error()),
                        cx,
                    ),
                }
            });
        })
        .detach();
    }

    pub(super) fn render_mic(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let locale = i18n::locale(cx);
        let m = &self.mics;
        let vertical = self.use_vertical_fields(cx);
        let label = i18n::t_in(locale, Key::SettingsRecordingMicTitle);
        let leading = kit::stack()
            .items_stretch()
            .gap_1()
            .when_else(
                vertical,
                |el| el.w_full().min_w_0().flex_none(),
                |el| el.flex_grow(1.).flex_basis(gpui::rems(15.)).min_w_0(),
            )
            .child(super::search::landing_heading(
                "settings-mic-title",
                crate::ui::subheading("settings-mic-title", label).text_role(TextRole::Label),
                cx,
            ))
            .child(muted(
                "settings-mic-note",
                i18n::t_in(locale, Key::SettingsRecordingMicNote),
                cx,
            ));
        let picker = div()
            .min_w_0()
            .when_else(
                vertical,
                |el| el.w_full().max_w(gpui::rems(26.)),
                |el| el.w(gpui::rems(18.)).max_w_full(),
            )
            .child(kit::focus_target(self.mic_choices(label.into(), cx)));
        kit::stack()
            .id("settings-mic")
            .items_stretch()
            .w_full()
            .child(
                div()
                    .flex()
                    .gap(kit::CONTROL_GAP)
                    .w_full()
                    .when(vertical, |row| row.flex_col().items_start())
                    .when(!vertical, |row| row.flex_wrap().items_center())
                    .child(leading)
                    .child(picker),
            )
            .when(m.pinning, |el| {
                el.child(kit::status_line(
                    "settings-mic-changing",
                    StatusKind::Pending,
                    i18n::t_in(locale, Key::SettingsRecordingMicSwitching),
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
                        i18n::fmt_in(locale, Key::SettingsRecordingMicDisconnected, &[("id", id)]),
                        cx,
                    ))
                },
            )
            .when(m.loading && m.devices.is_none(), |el| {
                el.child(kit::status_line(
                    "settings-mic-loading",
                    StatusKind::Pending,
                    i18n::t_in(locale, Key::SettingsRecordingMicLoading),
                    cx,
                ))
            })
            .when_some(m.error.as_ref(), |el, e| {
                el.child(kit::retry_line(
                    "settings-mic-error",
                    failure_text(
                        i18n::t_in(locale, Key::FeedbackSettingsListMics),
                        &e.user_text_in(locale),
                        "",
                    ),
                    cx,
                    |this, _, cx| this.load_mics(cx),
                ))
            })
            .when_some(m.result.as_ref(), |el, result| {
                let (kind, text) = match result {
                    MicResult::Pinned(name) => (
                        StatusKind::Done,
                        i18n::fmt_in(locale, Key::SettingsRecordingMicPinned, &[("name", name)]),
                    ),
                    MicResult::DefaultSaved => (
                        StatusKind::Done,
                        i18n::t_in(locale, Key::SettingsRecordingMicDefaultSaved).to_owned(),
                    ),
                    MicResult::Failed(e) => (
                        StatusKind::Failed,
                        failure_text(
                            i18n::t_in(locale, Key::SettingsRecordingMicChangeFailed),
                            &e.user_text_in(locale),
                            "",
                        ),
                    ),
                };
                el.child(kit::status_line("settings-mic-result", kind, text, cx))
            })
    }

    pub(super) fn render_meeting_apps(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let locale = i18n::locale(cx);
        let section = |body: Div, cx: &App| {
            settings_section(
                "recording-meeting-apps",
                i18n::t_in(locale, Key::SettingsRecordingMeetingAppsHeading),
                Some((
                    "recording-meeting-apps-help",
                    i18n::t_in(locale, Key::SettingsRecordingMeetingAppsHelp).into(),
                )),
                body,
                cx,
            )
        };
        let failed = |cause: &CliError, cx: &Context<Self>| {
            kit::retry_line(
                "meeting-apps-error",
                failure_text(
                    i18n::t_in(locale, Key::FeedbackSettingsMeetingApps),
                    &cause.user_text_in(locale),
                    "",
                ),
                cx,
                |this, _, cx| this.load_meeting_apps(cx),
            )
        };
        let apps = match &self.meeting_apps {
            None => {
                let card =
                    settings_card(cx).child(settings_card_row(false, cx).child(kit::status_line(
                        "meeting-apps-loading",
                        StatusKind::Pending,
                        i18n::t_in(locale, Key::SettingsRecordingMeetingAppsLoading),
                        cx,
                    )));
                return section(card, cx);
            }
            Some(Err(cause)) => {
                let card =
                    settings_card(cx).child(settings_card_row(false, cx).child(failed(cause, cx)));
                return section(card, cx);
            }
            Some(Ok(apps)) => apps,
        };
        let notice = setup::meeting_apps_notice_in(locale, apps, self.detection_off);
        let mut card = settings_card(cx);
        for (index, app) in apps.iter().enumerate() {
            let id = app.id.clone();
            let status = self.detection_results.get(&id);
            let picker = crate::ui::select::Picker::new(
                format!("meeting-policy-{id}"),
                i18n::fmt_in(
                    locale,
                    Key::SettingsRecordingMeetingAppsPickerAria,
                    &[("name", &app.name)],
                ),
                vec![
                    crate::ui::select::OptionItem::new(
                        "auto",
                        i18n::t_in(locale, Key::SettingsRecordingPolicyAuto),
                    ),
                    crate::ui::select::OptionItem::new(
                        "ask",
                        i18n::t_in(locale, Key::SettingsRecordingPolicyAsk),
                    ),
                    crate::ui::select::OptionItem::new(
                        "off",
                        i18n::t_in(locale, Key::SettingsRecordingPolicyOff),
                    ),
                ],
                app.policy.as_deref().unwrap_or_default(),
                cx,
                move |this, policy, _, cx| {
                    this.change_meeting_policy(id.clone(), policy.to_owned(), cx)
                },
            )
            .searchable(false)
            .disabled(self.policy_saving());
            let installed_key = match app.installed {
                Some(true) => Key::SettingsRecordingAppInstalled,
                Some(false) => Key::SettingsRecordingAppNotInstalled,
                None => Key::SettingsRecordingAppStatusUnknown,
            };
            card = card.child(
                settings_card_row(index != 0, cx)
                    .child(kit::field_row(
                        format!("meeting-app-{}", app.id),
                        app.name.clone(),
                        Some((
                            format!("meeting-app-status-{}", app.id).into(),
                            i18n::t_in(locale, installed_key).into(),
                        )),
                        self.use_vertical_fields(cx),
                        |_| {
                            div()
                                .min_w_0()
                                .w(gpui::rems(13.5))
                                .max_w_full()
                                .child(picker)
                        },
                        cx,
                    ))
                    .children(status.map(|(kind, text)| {
                        kit::status_line(
                            format!("meeting-app-result-{}", app.id),
                            *kind,
                            text.text_in(locale),
                            cx,
                        )
                    })),
            );
        }
        let body = kit::stack()
            .items_stretch()
            .gap(kit::SPACE_2)
            .when_some(notice, |stack, text| {
                stack.child(kit::status_line(
                    "meeting-apps-attention",
                    StatusKind::Attention,
                    text,
                    cx,
                ))
            })
            .children(self.meeting_apps_error.as_ref().map(|e| failed(e, cx)))
            .when(!apps.is_empty(), |stack| stack.child(card));
        section(body, cx)
    }

    pub(super) fn render_system_checks(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let locale = i18n::locale(cx);
        let opener = NativePlatform::system_settings();
        let platform = opener.host_platform();
        let value = self
            .permissions
            .as_ref()
            .and_then(|result| result.as_ref().ok());
        let mut card = settings_card(cx);
        let mut row_count = 0usize;
        for spec in SYSTEM_CHECKS {
            if !opener.supports(spec.pane) {
                continue;
            }
            let divided = row_count > 0;
            row_count += 1;
            let status = permission_status_badge(
                value,
                self.notifications_permission,
                spec.id,
                spec.pane,
                self.accessibility_trusted,
            );
            let (tone, badge_key) = status.tone_and_key();
            let open_key = match platform {
                HostPlatform::MacOs => Key::SettingsRecordingOpenSystemSettings,
                HostPlatform::Windows | HostPlatform::Linux => {
                    Key::SettingsRecordingOpenPrivacySettings
                }
            };
            let check_id = spec.id;
            let label_text = i18n::t_in(locale, spec.label);
            let badge_words = i18n::t_in(locale, badge_key);
            let open_label = i18n::t_in(locale, open_key);
            let tooltip_text = i18n::fmt_in(
                locale,
                Key::SettingsRecordingOpenSystemSettingsTooltip,
                &[("label", label_text)],
            );
            let pane = spec.pane;
            card = card.child(settings_card_row(divided, cx).child(kit::field_row(
                format!("system-check-{check_id}"),
                label_text,
                Some((
                    format!("system-check-{check_id}-help").into(),
                    i18n::t_in(locale, spec.help).into(),
                )),
                self.use_vertical_fields(cx),
                |_| {
                    row()
                        .child(
                            kit::badge(tone, badge_words, cx)
                                .id(format!("system-check-{check_id}-state"))
                                .spoken(Role::Label, badge_words),
                        )
                        .child(
                            Button::new(format!("system-check-{check_id}-open"))
                                .label(open_label)
                                .small()
                                .outline()
                                .tooltip(tooltip_text)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.open_system_settings_pane(pane, cx);
                                })),
                        )
                },
                cx,
            )));
        }
        let config = self.state.read(cx).config();
        let latest = last_audio_check(config);
        let audio = match &self.audio_check_names {
            Some((mic, output))
                if latest.is_some() && self.requested_audio_check.as_ref() == latest =>
            {
                i18n::fmt_in(
                    locale,
                    Key::SettingsRecordingAudioCheckMeasured,
                    &[("mic", mic), ("output", output)],
                )
            }
            _ if latest.is_some() => {
                i18n::t_in(locale, Key::SettingsRecordingAudioCheckMeasuredUnnamed).to_owned()
            }
            _ if !config.all_audio_checks().is_empty() => {
                i18n::t_in(locale, Key::SettingsRecordingAudioCheckNoMatch).to_owned()
            }
            _ => i18n::t_in(locale, Key::SettingsRecordingAudioCheckNotRun).to_owned(),
        };
        card = card.child(settings_card_row(row_count > 0, cx).child(kit::field_row(
            "recording-audio-check",
            i18n::t_in(locale, Key::SettingsRecordingAudioCheckTitle),
            Some(("recording-audio-check-state".into(), audio.into())),
            self.use_vertical_fields(cx),
            |_| {
                Button::new("recording-run-audio-check")
                    .label(i18n::t_in(locale, Key::SettingsRecordingAudioCheckRun))
                    .outline()
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.open_setup_step(Step::AudioCheck, window, cx)
                    }))
            },
            cx,
        )));
        kit::stack()
            .flex_none()
            .items_stretch()
            .gap(kit::SPACE_2)
            .child(settings_section(
                "recording-system-checks",
                i18n::t_in(locale, Key::SettingsRecordingSystemChecksHeading),
                None,
                card,
                cx,
            ))
            .children(self.setting_notice("system-checks", cx))
            .children(self.setting_notice("setup", cx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::views::settings::tests::{draw_twice, settings_root_window_with};
    use gpui::{Modifiers, Role, TestAppContext};

    #[test]
    fn macos_screen_recording_fallback_copy_preserved() {
        let en = i18n::t_in(Locale::EnUs, Key::SettingsRecordingVisualFallbackNoteMacos);
        assert!(en.contains("Screen Recording"), "{en}");
        assert!(
            !i18n::t_in(Locale::FrFr, Key::SettingsRecordingVisualFallbackNoteMacos).is_empty()
        );
        assert!(
            !i18n::t_in(Locale::PtBr, Key::SettingsRecordingVisualFallbackNoteMacos).is_empty()
        );
    }

    #[gpui::test]
    fn speaker_activity_segmented_control_updates_dynamic_note_and_config(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (state, view, visual) = settings_root_window_with(
            cx,
            dir.path(),
            Config::default(),
            dir.path().join("synthetic-cli"),
        );
        let data_dir = state.read_with(visual, |state, _| state.paths().data_dir.clone());
        visual.update(|window, cx| {
            view.update(cx, |view, cx| {
                view.set_page(SettingsPage::Recording, window, cx);
            });
        });
        visual.run_until_parked();

        let click_choice = |visual: &mut gpui::VisualTestContext, label: &str| {
            draw_twice(visual);
            let center = visual.update(|window, _| {
                gpui::base::test_support::snapshots(window)
                    .into_iter()
                    .find(|node| {
                        node.role() == Some(Role::RadioButton) && node.label() == Some(label)
                    })
                    .unwrap_or_else(|| panic!("missing speaker-activity option {label}"))
                    .bounds()
                    .center()
            });
            visual.simulate_click(center, Modifiers::none());
            visual.run_until_parked();
        };

        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let group = &tree.nodes[tree.find("settings-speaker-activity")];
            assert_eq!(group.role, "RadioGroup");
            assert_eq!(group.children.len(), 3);
            assert_eq!(
                tree.read(tree.find("settings-speaker-activity-note")).1,
                i18n::t_in(Locale::EnUs, Key::SettingsRecordingSpeakerActivityNoteAuto)
            );
        });

        click_choice(visual, "Suggest only");
        assert_eq!(
            Config::load(&data_dir).unwrap().readers.speaker_activity,
            Some(UiSpeakerNaming::Suggest)
        );
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("settings-speaker-activity-note")).1,
                i18n::t_in(
                    Locale::EnUs,
                    Key::SettingsRecordingSpeakerActivityNoteSuggest
                )
            );
        });

        click_choice(visual, "Off");
        assert_eq!(
            Config::load(&data_dir).unwrap().readers.speaker_activity,
            Some(UiSpeakerNaming::Off)
        );
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("settings-speaker-activity-note")).1,
                i18n::t_in(Locale::EnUs, Key::SettingsRecordingSpeakerActivityNoteOff)
            );
        });
    }

    #[gpui::test]
    fn system_checks_render_status_badges_with_open_button(cx: &mut TestAppContext) {
        use broscribe_platform::SettingsPane;

        assert_eq!(
            permission_status_badge(
                Some(&serde_json::json!({
                    "microphone": "granted",
                    "system_audio": "denied",
                })),
                Some("not_determined"),
                "microphone",
                SettingsPane::Microphone,
                None,
            ),
            PermissionStatusBadge::Allowed
        );
        assert_eq!(
            permission_status_badge(
                Some(&serde_json::json!({"system_audio": "denied"})),
                None,
                "system_audio",
                SettingsPane::SystemAudio,
                None,
            ),
            PermissionStatusBadge::NotAllowed
        );
        assert_eq!(
            permission_status_badge(
                None,
                Some("not_determined"),
                "notifications",
                SettingsPane::Notifications,
                None,
            ),
            PermissionStatusBadge::NotAsked
        );
        assert_eq!(
            permission_status_badge(
                None,
                None,
                "accessibility",
                SettingsPane::Accessibility,
                Some(true),
            ),
            PermissionStatusBadge::Allowed
        );
        assert_eq!(
            permission_status_badge(
                None,
                None,
                "accessibility",
                SettingsPane::Accessibility,
                Some(false),
            ),
            PermissionStatusBadge::NotAllowed
        );
        assert_eq!(
            permission_status_badge(
                None,
                None,
                "accessibility",
                SettingsPane::Accessibility,
                None,
            ),
            PermissionStatusBadge::Unknown
        );

        if !NativePlatform::system_settings().supports(SettingsPane::Microphone) {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let (_, view, visual) = settings_root_window_with(
            cx,
            dir.path(),
            Config::default(),
            dir.path().join("synthetic-cli"),
        );
        visual.update(|window, cx| {
            view.update(cx, |view, cx| {
                view.set_page(SettingsPage::Recording, window, cx);
                // Prevent the async `load_permissions` task from overwriting injected test states.
                view.permission_generation += 1;
                view.permissions = Some(Ok(serde_json::json!({
                    "microphone": "granted",
                    "system_audio": "denied",
                })));
                view.notifications_permission = Some("not_determined");
                view.accessibility_trusted = Some(false);
                cx.notify();
            });
        });
        draw_twice(visual);
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("system-check-microphone-state")),
                ("Label", "Allowed")
            );
            assert!(!tree.all("system-check-microphone-open").is_empty());
            if NativePlatform::system_settings().supports(SettingsPane::SystemAudio) {
                assert_eq!(
                    tree.read(tree.find("system-check-system_audio-state")),
                    ("Label", "Not allowed")
                );
            }
            if NativePlatform::system_settings().supports(SettingsPane::Notifications) {
                assert_eq!(
                    tree.read(tree.find("system-check-notifications-state")),
                    ("Label", "Not asked yet")
                );
            }
            if NativePlatform::system_settings().supports(SettingsPane::Accessibility) {
                assert_eq!(
                    tree.read(tree.find("system-check-accessibility-state")),
                    ("Label", "Not allowed")
                );
            }
        });
    }

    #[gpui::test]
    fn retained_mic_error_and_result_follow_language_changes(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let cli = crate::views::settings::tests::TestCli::fake(|req, _| {
            let joined = req.full_joined();
            if joined.contains("audio devices") {
                Err(CliError::answered("io", "Synthetic mic failure."))
            } else if joined.contains("audio pin") {
                Err(CliError::answered("io", "Synthetic pin failure."))
            } else {
                Ok(serde_json::json!({}))
            }
        });
        let (_, view, visual) = settings_root_window_with(cx, dir.path(), Config::default(), cli);
        visual.update(|window, cx| {
            let _ = i18n::apply_locale(Locale::EnUs, cx);
            view.update(cx, |this, cx| {
                this.set_page(SettingsPage::Recording, window, cx);
                this.pin_mic(None, cx);
            });
        });
        visual.run_until_parked();

        for locale in [Locale::EnUs, Locale::PtBr, Locale::FrFr] {
            visual.update(|window, cx| {
                let _ = i18n::apply_locale(locale, cx);
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                let list_err = tree.read(tree.find("settings-mic-error")).1;
                let pin_err = tree.read(tree.find("settings-mic-result")).1;
                assert!(
                    list_err.starts_with(i18n::t_in(locale, Key::FeedbackSettingsListMics)),
                    "{locale:?}: expected localized list error, got {list_err:?}"
                );
                assert!(
                    list_err.ends_with(i18n::t_in(locale, Key::FeedbackCauseFile)),
                    "{locale:?}: expected localized list cause, got {list_err:?}"
                );
                assert!(
                    pin_err.starts_with(i18n::t_in(locale, Key::SettingsRecordingMicChangeFailed)),
                    "{locale:?}: expected localized pin error, got {pin_err:?}"
                );
                assert!(
                    pin_err.ends_with(i18n::t_in(locale, Key::FeedbackCauseFile)),
                    "{locale:?}: expected localized pin cause, got {pin_err:?}"
                );
            });
        }
        visual.update(|window, cx| {
            view.update(cx, |this, cx| {
                this.mics.result = Some(MicResult::Pinned("Synthetic USB Mic".into()));
                cx.notify();
            });
            for locale in [Locale::PtBr, Locale::FrFr] {
                let _ = i18n::apply_locale(locale, cx);
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                assert_eq!(
                    tree.read(tree.find("settings-mic-result")).1,
                    i18n::fmt_in(
                        locale,
                        Key::SettingsRecordingMicPinned,
                        &[("name", "Synthetic USB Mic")]
                    )
                );
            }
            let _ = i18n::apply_locale(Locale::EnUs, cx);
        });
    }
}
