use super::*;
use crate::i18n::{self, Key};

impl SetupAssistant {
    pub(super) fn step_heading(&self, cx: &App) -> &'static str {
        if self.step == Step::Ready
            && (self.agent_status(cx).is_some()
                || !self.models_ready(CapturePurpose::TryIt, cx)
                || ["microphone", "system_audio"]
                    .into_iter()
                    .any(|permission| {
                        !matches!(
                            self.permission_state(permission),
                            Some("granted" | "unsupported")
                        )
                    }))
        {
            "Almost ready"
        } else if matches!(self.step, Step::Languages | Step::Models) {
            i18n::t(Key::SpeechTitle, cx)
        } else {
            self.step.title()
        }
    }

    pub(super) fn render_landing(&self, cx: &mut Context<Self>) -> AnyElement {
        match self.step {
            Step::Welcome => self.welcome(cx).into_any_element(),
            Step::Ready => self.ready(cx).into_any_element(),
            _ => self.overview(cx).into_any_element(),
        }
    }

    fn welcome(&self, cx: &App) -> Div {
        use gpui::assets::IconName;

        let plan = [
            "The languages you speak and the model that transcribes them.",
            "The permissions BroScribe needs to record.",
            "Read a short passage so BroScribe knows which voice is you.",
            "A short test recording.",
        ];
        kit::stack()
            .items_stretch()
            .gap(kit::SPACE_3)
            .child(
                kit::stack().items_stretch().children([
                    ("setup-welcome-recording", IconName::AudioLines, "BroScribe records each meeting as two tracks, your microphone (Me) and your computer’s sound (Others), and transcribes them on this computer."),
                    ("setup-welcome-voice", IconName::Users, "It learns your voice so your lines are labelled Me, and recognises people after you name them once."),
                    ("setup-welcome-privacy", IconName::Lock, "Recordings and transcripts stay here. Transcript text goes to an AI provider only if you turn one on. Audio and voice data stay local."),
                    ("setup-welcome-download", IconName::Clock, "Setup takes a few minutes. The speech models download while you continue."),
                ].map(|(id, icon, text)| {
                    div().flex().gap(kit::SPACE_2)
                        .child(crate::ui::icons::icon(icon).text_color(cx.theme().muted_foreground))
                        .child(text_line(id, Role::Label, text).min_w_0().text_role(TextRole::Body))
                })),
            )
            .child(
                kit::stack()
                    .id("setup-welcome-plan")
                    .debug_selector(|| "setup-welcome-plan".into())
                    .items_stretch()
                    .pt(kit::SPACE_3)
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .child(crate::ui::heading("setup-welcome-plan-title", "What you’ll do"))
                    .children(Step::DISPLAYED[..ESSENTIAL_SETUP_COUNT].iter().zip(plan).enumerate().map(
                        |(index, (step, detail))| {
                            let number = index + 1;
                            let title = step.title();
                            let line = format!("{title} · {detail}");
                            let copy = gpui::StyledText::new(line.clone()).with_highlights([(
                                0..title.len(),
                                gpui::HighlightStyle {
                                    color: Some(cx.theme().foreground),
                                    font_weight: Some(FontWeight::MEDIUM),
                                    ..Default::default()
                                },
                            )]);
                            div().flex().gap(kit::SPACE_2)
                                .child(
                                    div().flex().flex_none().items_center().justify_center()
                                        .size(kit::CONTROL_XS).rounded_full().border_1()
                                        .border_color(cx.theme().border)
                                        .text_role(TextRole::Micro)
                                        .child(number.to_string()),
                                )
                                .child(
                                    div().id(("setup-welcome-plan-step", index))
                                        .spoken(Role::Label, format!("{number}. {line}"))
                                        .min_w_0().text_role(TextRole::Body)
                                        .text_color(cx.theme().muted_foreground)
                                        .child(copy),
                                )
                        },
                    ))
                    .child(muted(
                        "setup-welcome-plan-recommended",
                        "Audio check, Summaries, Meeting apps and Storage are optional. Set up later saves your progress.",
                        cx,
                    )),
            )
    }

    fn ready(&self, cx: &Context<Self>) -> Div {
        use kit::StatusKind::{Attention, Done, Pending};
        let config = self.state.read(cx).config().clone();
        let running = self.agent_status(cx).is_none();
        let voice = Step::Voice.completed(&config);
        let download = self.render_download(DownloadTarget::SpeechProfile, cx);
        let catalog = self.state.read(cx).model_catalog().read(cx);
        let fallback_models = if download.is_none() {
            let (text, repair_link) = if catalog.error().is_some() {
                (i18n::t(Key::SpeechUnavailable, cx), false)
            } else if !catalog.list_matches_profile(&config.profile) {
                (i18n::t(Key::SpeechCheckingSpeech, cx), false)
            } else if required_profile_models(catalog.list()).is_err() {
                (i18n::t(Key::SpeechUnavailable, cx), true)
            } else {
                (i18n::t(Key::SpeechMissing, cx), false)
            };
            let mut block = kit::stack().child(kit::status_without_wait_clock(
                "setup-ready-models",
                Pending,
                text,
                cx,
            ));
            if repair_link {
                block = block.child(self.settings_link(
                    crate::state::SettingsPage::SpeechModels,
                    i18n::t(Key::SpeechOpenSettings, cx),
                    cx,
                ));
            }
            Some(block)
        } else {
            None
        };
        let mut status = kit::stack()
                .children(download.or(fallback_models))
                .child(kit::status_line(
                    "setup-ready-agent",
                    if running { Done } else { Attention },
                    if running {
                        "BroScribe Agent · running"
                    } else {
                        "BroScribe Agent · not running"
                    },
                    cx,
                ))
                .child(
                    row()
                        .child(kit::status_line(
                            "setup-ready-voice",
                            if voice { Done } else { Attention },
                            if voice {
                                "Your voice · saved"
                            } else {
                                "Your voice · not set up"
                            },
                            cx,
                        ))
                        .when(!voice, |el| {
                            el.child(kit::focus_target(self.step_link(Step::Voice, "Set up", cx)))
                        }),
                )
                .when(Step::TryIt.completed(&config), |el| {
                    el.child(kit::status_line(
                        "setup-ready-test",
                        Done,
                        if matches!(&self.try_state, TryState::Done(Ok(result)) if result.me == TryMe::Named) {
                            "Test · recognised you as Me"
                        } else {
                            "Test · completed"
                        },
                        cx,
                    ))
                });
        if !running || !self.recording_audio_answered() {
            status = status.child(kit::focus_target(self.step_link(
                Step::Permissions,
                "Set up",
                cx,
            )));
        }
        if !self.models_ready(CapturePurpose::TryIt, cx)
            && !self
                .download(cx)
                .read(cx)
                .running_for_speech_profile(&config.profile)
        {
            status = status.child(kit::focus_target(self.step_link(
                Step::Models,
                "Set up",
                cx,
            )));
        }
        use broscribe_platform::StatusIconPlace::*;
        let place = crate::ui::status_icon_place(cx);
        let start = match place {
            MenuBar => {
                "Start a recording with Start recording in BroScribe's window, or from the BroScribe icon in the menu bar."
            }
            NotificationArea => {
                "Start a recording with Start recording in BroScribe's window, or from the BroScribe icon in the notification area."
            }
            SystemTray => {
                "Start a recording with Start recording in BroScribe's window, or from the BroScribe icon in the system tray."
            }
            NoTrayHost => {
                "Start a recording with Start recording in BroScribe's window. Your desktop doesn't show tray icons."
            }
        };
        let mut how = kit::stack().child(text_line("setup-ready-record", Role::Label, start));
        if self.system_settings.host_platform() == HostPlatform::Windows {
            how = how
                .child(text_line("setup-tray-tip", Role::Note, crate::ui::TRAY_TIP))
                .children(self.system_settings_button(
                    "setup-open-taskbar-settings",
                    SettingsPane::Taskbar,
                    cx,
                ));
        }
        for (key, track) in [
            ("microphone", "Microphone"),
            ("system_audio", "System audio"),
        ] {
            if self.permission_state(key) == Some("denied") {
                status = status.child(kit::status_line(
                    format!("setup-ready-{key}"),
                    Attention,
                    format!("{track} · denied"),
                    cx,
                ));
            }
        }
        if !self.detection_off {
            let policy = self
                .meeting_apps
                .as_ref()
                .and_then(|apps| apps.as_ref().ok())
                .and_then(|apps| {
                    ["auto", "ask"].into_iter().find(|policy| {
                        apps.iter()
                            .any(|app| app.policy.as_deref() == Some(*policy))
                    })
                });
            if let Some(policy) = policy {
                how = how.child(text_line(
                    "setup-ready-detection",
                    Role::Label,
                    if policy == "auto" {
                        "BroScribe also starts recording when a meeting app joins a call."
                    } else {
                        "BroScribe also asks to record when a meeting app joins a call."
                    },
                ));
            }
        }
        kit::stack()
            .gap(kit::SPACE_4)
            .child(
                kit::inset_box("setup-ready-essentials", cx)
                    .child(crate::ui::heading(
                        "setup-ready-essentials-title",
                        "Essentials",
                    ))
                    .child(status),
            )
            .child(self.step_summary("setup-ready-recommended", true, cx))
            .child(
                kit::inset_box("setup-ready-how", cx)
                    .child(crate::ui::heading(
                        "setup-ready-how-title",
                        "How to start recording",
                    ))
                    .child(how),
            )
    }

    fn overview(&self, cx: &Context<Self>) -> Div {
        use crate::state::SettingsPage::*;
        let finished = self.essential_steps_done(cx) == ESSENTIAL_SETUP_COUNT;
        kit::stack()
            .gap(kit::SPACE_4)
            .child(text_line(
                "setup-overview-intro",
                Role::Label,
                if finished {
                    "Redo any step to change your setup."
                } else {
                    "Some essential steps are unfinished. Choose Set up to return to one."
                },
            ))
            .child(self.step_summary("setup-overview-essentials", false, cx))
            .child(self.step_summary("setup-overview-recommended", true, cx))
            .child(
                kit::inset_box("setup-overview-import", cx)
                    .child(crate::ui::heading(
                        "setup-overview-import-title",
                        "Recordings you already have",
                    ))
                    .child(muted(
                        "setup-overview-import-help",
                        "BroScribe transcribes imported recordings on this computer.",
                        cx,
                    ))
                    .child(kit::focus_target(
                        kit::design_button(
                            "setup-import-recordings",
                            "Import recordings…",
                            kit::ActionStyle::default(),
                            cx,
                            |this, _, cx| this.choose_recordings(cx),
                        )
                        .tab_stop(true),
                    )),
            )
            .child(
                kit::inset_box("setup-overview-settings-card", cx)
                    .child(crate::ui::heading(
                        "setup-overview-settings",
                        "Also in Settings",
                    ))
                    .child(
                        row().children(
                            [
                                (SpeechAndVoices, "Add words…"),
                                (Storage, "Open Storage settings"),
                                (Calendars, "Connect an account…"),
                                (AiTools, "Open AI tools settings"),
                            ]
                            .map(|(page, label)| self.settings_link(page, label, cx)),
                        ),
                    ),
            )
    }

    fn step_summary(
        &self,
        id: &'static str,
        recommended: bool,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let (title, steps) = if recommended {
            ("Recommended", &Step::DISPLAYED[ESSENTIAL_SETUP_COUNT..])
        } else {
            ("Essentials", &Step::DISPLAYED[..ESSENTIAL_SETUP_COUNT])
        };
        let config = self.state.read(cx).config();
        kit::inset_box(id, cx)
            .role(Role::Group)
            .aria_label(title)
            .child(crate::ui::heading(format!("{id}-title"), title))
            .children(steps.iter().map(|&step| {
                let completed = step.completed(config);
                row()
                    .justify_between()
                    .child(kit::status_without_wait_clock(
                        format!("setup-overview-{}", step.id()),
                        if completed {
                            kit::StatusKind::Done
                        } else {
                            kit::StatusKind::Pending
                        },
                        format!(
                            "{} · {}",
                            step.title(),
                            if completed { "done" } else { "not done" }
                        ),
                        cx,
                    ))
                    .child(kit::focus_target(self.step_link(
                        step,
                        if completed { "Redo" } else { "Set up" },
                        cx,
                    )))
            }))
    }

    pub(in crate::views::setup) fn step_link(
        &self,
        step: Step,
        label: &'static str,
        cx: &Context<Self>,
    ) -> Button {
        Button::new(format!("setup-open-step-{}", step.id()))
            .label(label)
            .outline()
            .tab_stop(true)
            .when(matches!(label, "Redo" | "Set up"), |button| {
                button.accessibility_label(format!("{label} {}", step.title()))
            })
            .on_click(cx.listener(move |this, _, window, cx| {
                this.request_departure(Departure::Step(step), window, cx);
            }))
    }
}
