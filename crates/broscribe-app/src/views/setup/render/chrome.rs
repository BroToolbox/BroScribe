use super::*;
use crate::ui::kit::{self, InSet as _, OpensMenu as _, SetSize as _};

impl SetupAssistant {
    fn step_name(&self, step: Step, cx: &App) -> String {
        let locale = i18n::locale(cx);
        let done = step.completed(self.state.read(cx).config());
        let mut parts = vec![
            step.title_in(locale).to_owned(),
            step_status(done, cx).to_owned(),
        ];
        if let Some(percent) = self.step_download_percent(step, cx) {
            parts.push(i18n::fmt(
                Key::SetupFrameDownloadingSpoken,
                &[("percent", &crate::ui::format::percent_in(locale, percent))],
                cx,
            ));
        }
        if step == self.step {
            parts.push(i18n::t(Key::SetupFrameCurrent, cx).to_owned());
        }
        parts.join(", ")
    }

    pub(super) fn essential_progress(&self, key: Key, cx: &App) -> String {
        let locale = i18n::locale(cx);
        i18n::fmt(
            key,
            &[
                (
                    "done",
                    &crate::ui::format::integer_in(locale, self.essential_steps_done(cx)),
                ),
                (
                    "total",
                    &crate::ui::format::integer_in(locale, ESSENTIAL_SETUP_COUNT),
                ),
            ],
            cx,
        )
    }

    fn step_download_percent(&self, step: Step, cx: &App) -> Option<u8> {
        let profile = &self.state.read(cx).config().profile;
        (step == Step::Models)
            .then(|| {
                self.download(cx)
                    .read(cx)
                    .percent_for_speech_profile(profile)
            })
            .flatten()
    }

    pub(in crate::views::setup) fn render_nav(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let mut list = kit::ScrollArea::from_div(kit::stack().id("setup-steps-list"))
            .track_scroll(&self.steps_scroll)
            .role(Role::List)
            .aria_label(i18n::t(Key::SetupFrameSteps, cx))
            .set_size(Step::DISPLAYED.len())
            .items_stretch()
            .gap(kit::SPACE_HALF)
            .min_h_0();
        for (i, step) in Step::DISPLAYED.into_iter().enumerate() {
            if i == 0 || i == ESSENTIAL_SETUP_COUNT {
                list = list.child(
                    text_line(
                        ("setup-group", i),
                        Role::Heading,
                        if i == 0 {
                            self.essential_progress(Key::SetupFrameEssentialsProgress, cx)
                        } else {
                            i18n::t(Key::SetupFrameRecommended, cx).into()
                        },
                    )
                    .text_role(TextRole::Caption)
                    .font_weight(FontWeight::SEMIBOLD)
                    .flex_none()
                    .px(kit::SPACE_3)
                    .pt(kit::SPACE_2),
                );
            }
            let done = step.completed(self.state.read(cx).config());
            let focused = self.nav_focus.is_focused(window) && i == self.nav_cursor;
            list = list.child(
                kit::sidebar_item(
                    div()
                        .id(SharedString::from(format!("setup-step-{}", step.id())))
                        .w_full(),
                    step == self.step,
                    focused,
                    cx,
                )
                .role(Role::ListItem)
                .group("setup-step")
                .flex_none()
                .aria_selected(step == self.step)
                .debug_selector(|| format!("setup-step-{}", step.id()))
                .aria_label(self.step_name(step, cx))
                .in_set(i, Step::DISPLAYED.len())
                .min_h(kit::CONTROL_MD)
                .px_3()
                .py_1()
                .flex()
                .items_start()
                .gap_2()
                .child(div().flex_none().pt(kit::SPACE_HALF).child(kit::glyph(
                    if done {
                        assets::STATUS_DONE
                    } else {
                        assets::STATUS_PENDING
                    },
                    if step == self.step {
                        kit::sidebar_icon_colour(true, cx)
                    } else if done {
                        theme.success
                    } else {
                        theme.muted_foreground
                    },
                )))
                .child(
                    kit::stack()
                        .items_stretch()
                        .gap_0()
                        .min_w_0()
                        .flex_1()
                        .child(step.title_in(i18n::locale(cx)))
                        .child(
                            div()
                                .when(step == self.step, |status| {
                                    status.debug_selector(|| "setup-current-step-status".into())
                                })
                                .text_role(TextRole::Caption)
                                .text_color(kit::row_metadata_colour(step == self.step, cx))
                                // Muted ink is under 4.5:1 on the row's hover fill.
                                .group_hover("setup-step", {
                                    let ink = theme.foreground;
                                    move |style| style.text_color(ink)
                                })
                                .child(self.step_download_percent(step, cx).map_or_else(
                                    || {
                                        if done {
                                            i18n::t(Key::SetupFrameDone, cx).into()
                                        } else {
                                            i18n::t(Key::SetupFrameNotDone, cx).into()
                                        }
                                    },
                                    |percent| {
                                        i18n::fmt(
                                            Key::SetupFrameDownloading,
                                            &[(
                                                "percent",
                                                &crate::ui::format::percent_in(
                                                    i18n::locale(cx),
                                                    percent,
                                                ),
                                            )],
                                            cx,
                                        )
                                    },
                                )),
                        ),
                )
                .on_click(cx.listener(move |this, _, window, cx| {
                    if this.discard.is_some() {
                        return;
                    }
                    this.nav_cursor = i;
                    this.nav_focus.focus(window, cx);
                    this.request_departure(Departure::Step(step), window, cx);
                })),
            );
        }
        div()
            .id("setup-steps")
            .role(Role::Navigation)
            .aria_label(i18n::t(Key::SetupFrameSetupSteps, cx))
            .track_focus(&self.nav_focus.clone().tab_stop(true))
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                let last = Step::DISPLAYED.len() - 1;
                match event.keystroke.key.as_str() {
                    "up" => this.nav_cursor = this.nav_cursor.saturating_sub(1),
                    "down" => this.nav_cursor = (this.nav_cursor + 1).min(last),
                    "home" => this.nav_cursor = 0,
                    "end" => this.nav_cursor = last,
                    "enter" | "space" => this.request_departure(
                        Departure::Step(Step::DISPLAYED[this.nav_cursor]),
                        window,
                        cx,
                    ),
                    _ => return,
                }
                // The first step brings its group's heading, the list's top.
                let index = if this.nav_cursor == 0 {
                    0
                } else {
                    this.nav_cursor
                        + if this.nav_cursor < ESSENTIAL_SETUP_COUNT {
                            1
                        } else {
                            2
                        }
                };
                this.steps_scroll.scroll_to_item(index);
                cx.stop_propagation();
                cx.notify();
            }))
            .flex()
            .flex_col()
            .flex_none()
            .w(gpui::rems(12.5))
            .p(kit::SPACE_2)
            .py(kit::SPACE_3)
            .relative()
            .bg(theme.sidebar)
            .border_r_1()
            .border_color(theme.sidebar_border)
            .child(list.flex_1())
            .child(
                div()
                    .flex_none()
                    .flex()
                    .gap(kit::SPACE_1)
                    .pl(kit::SPACE_2)
                    .pr(kit::SPACE_2)
                    .pt(kit::SPACE_3)
                    .child(
                        crate::ui::icons::icon(crate::ui::icons::DONE)
                            .text_color(theme.muted_foreground),
                    )
                    .child(
                        text_line(
                            "setup-steps-save-note",
                            Role::Note,
                            i18n::t(Key::SetupFrameSavedEach, cx),
                        )
                        .text_role(TextRole::Caption)
                        .text_color(theme.muted_foreground)
                        .min_w_0(),
                    ),
            )
    }

    pub(super) fn essential_steps_done(&self, cx: &App) -> usize {
        let config = self.state.read(cx).config();
        Step::DISPLAYED[..ESSENTIAL_SETUP_COUNT]
            .iter()
            .filter(|step| step.completed(config))
            .count()
    }

    pub(in crate::views::setup) fn all_steps(&self, cx: &Context<Self>) -> impl IntoElement {
        let view = cx.weak_entity();
        let current = self.step;
        let rows = Step::DISPLAYED.map(|step| (step, self.step_name(step, cx)));
        let finished = self
            .state
            .read(cx)
            .config()
            .setup
            .completed_steps
            .iter()
            .any(|id| id == ASSISTANT_DONE);
        Button::new("setup-all-steps")
            .label(i18n::t(Key::SetupFrameAllSteps, cx))
            .outline()
            .icon(crate::ui::icons::DISCLOSURE_OPEN)
            .tab_stop(true)
            .opens_menu(
                i18n::t(Key::SetupFrameSetupSteps, cx),
                move |menu, _, cx| {
                    let item = |step, label: gpui::SharedString| {
                        let view = view.clone();
                        kit::MenuItem::new(label).checked(step == current).on_click(
                            move |window, cx| {
                                let _ = view.update(cx, |this, cx| {
                                    this.all_steps_focus.focus(window, cx);
                                    this.request_departure(Departure::Step(step), window, cx);
                                });
                            },
                        )
                    };
                    let menu = menu.width(gpui::rems(19.)).when(finished, |menu| {
                        menu.item(item(
                            Step::Overview,
                            i18n::t(Key::SetupFrameOverview, cx).into(),
                        ))
                        .separator()
                    });
                    rows.iter()
                        .enumerate()
                        .fold(menu, |menu, (ix, (step, label))| {
                            menu.when(ix == ESSENTIAL_SETUP_COUNT, kit::MenuItems::separator)
                                .item(item(*step, label.clone().into()))
                        })
                        .separator()
                        .item(item(Step::Ready, i18n::t(Key::SetupFrameReady, cx).into()))
                },
            )
            .align_end()
            .opener(&self.all_steps_focus)
    }

    pub(in crate::views::setup) fn is_narrow(window: &Window) -> bool {
        window.viewport_size().width < window.rem_size() * 45.
    }

    pub(in crate::views::setup) fn navigation_focus(&self, window: &Window) -> &FocusHandle {
        if self.step == Step::Welcome {
            &self.heading_focus
        } else if Self::is_narrow(window) {
            &self.all_steps_focus
        } else {
            &self.nav_focus
        }
    }

    pub(in crate::views::setup) fn restore_discard_focus(
        &self,
        opener: Option<&FocusHandle>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target = match opener {
            Some(focus) if *focus == self.nav_focus || *focus == self.all_steps_focus => {
                self.navigation_focus(window)
            }
            // These buttons are disabled while the prompt is visible. Resolve
            // them against the footer that will render after dismissal.
            Some(focus) if *focus == self.continue_focus || *focus == self.close_focus => focus,
            Some(focus) if *focus == self.back_focus => {
                if self.previous_step(cx).is_some() {
                    focus
                } else {
                    &self.heading_focus
                }
            }
            Some(focus) if *focus == self.step_action_focus => {
                if self.step_action(cx).is_some() {
                    focus
                } else {
                    &self.continue_focus
                }
            }
            Some(focus) if self.assistant_focus.contains(focus, window) => focus,
            _ => &self.heading_focus,
        };
        target.focus(window, cx);
    }

    fn render_discard(
        &self,
        confirmation: &DiscardConfirmation,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let (title, action, detail) = if confirmation.try_it || self.step == Step::Permissions {
            (
                if confirmation.try_it {
                    Key::SetupFrameLeaveTest
                } else {
                    Key::SetupFrameLeaveMicTest
                },
                Key::SetupFrameKeepTesting,
                i18n::t(Key::SetupFrameTestDeleted, cx).to_owned(),
            )
        } else {
            let duration = confirmation.seconds.map_or_else(String::new, |seconds| {
                let elapsed = crate::ui::format::seconds_in(
                    i18n::locale(cx),
                    seconds.round_ties_even() as u64,
                );
                format!(" ({elapsed})")
            });
            (
                Key::SetupFrameLeaveVoice,
                Key::SetupFrameKeepReading,
                i18n::fmt(
                    Key::SetupFrameReadingDeleted,
                    &[("duration", &duration)],
                    cx,
                ),
            )
        };
        let title = i18n::t(title, cx);
        let action = i18n::t(action, cx);
        kit::confirm_box(kit::ConfirmTone::Warning, cx)
            .id("setup-discard")
            .role(Role::AlertDialog)
            .aria_label(title)
            .aria_description(detail.clone())
            .child(crate::ui::heading("setup-discard-title", title))
            .child(text_line("setup-discard-detail", Role::Label, detail))
            .child(
                kit::confirm_actions(
                    kit::design_button(
                        "setup-keep-working",
                        action,
                        kit::ActionStyle {
                            variant: kit::ActionVariant::Primary,
                            ..Default::default()
                        },
                        cx,
                        Self::keep_working,
                    )
                    .track_focus(&self.keep_focus)
                    .tab_stop(true),
                    kit::design_button(
                        "setup-discard-leave",
                        i18n::t(Key::SetupFrameDiscardLeave, cx),
                        kit::ActionStyle {
                            variant: kit::ActionVariant::Danger,
                            ..Default::default()
                        },
                        cx,
                        |this, window, cx| {
                            if let Some(confirmation) = this.discard.take() {
                                this.restore_discard_focus(
                                    confirmation.opener.as_ref(),
                                    window,
                                    cx,
                                );
                                this.depart(confirmation.destination, cx);
                                cx.notify();
                            }
                        },
                    )
                    .track_focus(&self.discard_focus)
                    .tab_stop(true),
                    cx,
                )
                .flex_wrap(),
            )
    }

    pub(super) fn step_action(&self, cx: &App) -> Option<StepAction> {
        if self.advancing {
            return None;
        }
        match self.step {
            Step::Permissions => self.agent_step_action(cx),
            Step::Voice => self.voice_step_action(cx),
            Step::TryIt => self.try_step_action(cx),
            Step::AudioCheck => self.audio_step_action(cx),
            _ => None,
        }
    }

    pub(in crate::views::setup) fn activate_footer_primary(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(action) = self.step_action(cx) {
            if self.discard.is_none() && action.disabled.is_none() {
                self.step_action_focus.focus(window, cx);
                (action.run)(self, cx);
            }
        } else {
            self.activate_primary(window, cx);
        }
    }

    fn advance_key(&self, skipping: bool, cx: &App) -> Key {
        match self.step {
            _ if self.saving() => Key::CommonSaving,
            Step::Welcome => Key::SetupFrameGetStarted,
            Step::Ready | Step::Overview => Key::SetupFrameFinish,
            Step::Permissions if self.permission_request_pending => Key::SetupFrameWaiting,
            Step::Permissions => match self.next_permission(cx) {
                Some(RecordingPermission::Microphone) => Key::SetupFrameAllowMic,
                Some(RecordingPermission::SystemAudio) => Key::SetupFrameAllowSystem,
                Some(RecordingPermission::Notifications) => Key::SetupFrameAllowNotifications,
                Some(RecordingPermission::MeetingNames) => Key::SetupFrameAllowNames,
                None => Key::SpeechContinue,
            },
            Step::Models if self.wants_download(cx) => Key::SpeechAdvance,
            Step::Models => Key::SpeechContinue,
            _ if skipping => Key::SetupFrameSkip,
            _ => Key::SpeechContinue,
        }
    }

    fn advance_disabled_reason(&self, cx: &App) -> &'static str {
        let key = match self.step {
            _ if self.discard.is_some() => Key::SetupFrameAnswerDiscard,
            _ if self.saving() => Key::SetupFrameSaving,
            Step::Permissions if self.permission_request_pending => Key::SetupFrameAnswerSystem,
            Step::Permissions if self.capture.is_some() => Key::SetupFrameFinishAction,
            Step::Permissions => Key::SetupFrameAccessRequired,
            Step::Models => Key::SetupFrameCheckModel,
            Step::AudioCheck => Key::SetupFrameWaitAudio,
            Step::Storage
                if matches!(
                    self.retention.status(),
                    Some(crate::views::settings::RetentionStatus::Saving)
                ) =>
            {
                Key::SetupFrameSaving
            }
            _ => Key::SetupFrameWaitStep,
        };
        i18n::t(key, cx)
    }

    pub(super) fn render_footer(
        &self,
        context: Option<StepAction>,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        use kit::{ActionSize, ActionStyle, ActionVariant};
        let skipping = self.skip_primary(cx);
        let standalone = context.is_none();
        let disabled = self.discard.is_some() || !self.primary_enabled(cx);
        let advance_key = self.advance_key(skipping, cx);
        let advance = kit::design_button(
            "setup-continue",
            i18n::t(advance_key, cx),
            ActionStyle {
                variant: if standalone && !skipping {
                    ActionVariant::Primary
                } else {
                    ActionVariant::Outline
                },
                size: if standalone {
                    ActionSize::Large
                } else {
                    ActionSize::Medium
                },
                before: (advance_key == Key::SpeechAdvance)
                    .then_some(gpui::assets::IconName::Download),
                disabled_reason: disabled.then(|| self.advance_disabled_reason(cx).into()),
                ..Default::default()
            },
            cx,
            |this, window, cx| this.activate_primary(window, cx),
        )
        .track_focus(&self.continue_focus)
        .tab_stop(true);
        let primary = context.map(|mut action| {
            if self.discard.is_some() {
                action.disabled = Some(i18n::t(Key::SetupFrameAnswerDiscard, cx));
            }
            action.button(true, cx).track_focus(&self.step_action_focus)
        });
        let theme = cx.theme();
        let saving = self.saving();
        kit::ScrollArea::from_div(kit::stack().id("setup-footer"))
            .track_scroll(&self.footer_scroll)
            .role(Role::Group)
            .aria_label(i18n::t(Key::SetupFrameActions, cx))
            .items_stretch()
            .flex_none()
            .max_h(gpui::relative(0.65))
            .gap(kit::SPACE_2)
            .px(if self.narrow {
                kit::SPACE_3
            } else {
                kit::DESK_PADDING
            })
            .py(if self.narrow {
                kit::SPACE_2
            } else {
                kit::SPACE_3
            })
            .debug_selector(|| "setup-footer".into())
            .border_t_1()
            .border_color(theme.border)
            .bg(theme.background)
            .when_some(self.discard.as_ref(), |el, pending| {
                el.child(kit::focus_target(self.render_discard(pending, cx)))
            })
            .children(
                self.progress_error
                    .as_ref()
                    .map(|text| error_line("setup-message", text.text_in(i18n::locale(cx)), cx)),
            )
            .child(
                row()
                    .flex_wrap()
                    .child(kit::focus_target(
                        kit::design_button(
                            "setup-close",
                            i18n::t(Key::SetupFrameLater, cx),
                            ActionStyle {
                                variant: ActionVariant::Link,
                                disabled_reason: (saving || self.discard.is_some())
                                    .then(|| i18n::t(Key::SetupFrameFinishAction, cx).into()),
                                ..Default::default()
                            },
                            cx,
                            |this, window, cx| {
                                this.close_focus.focus(window, cx);
                                this.request_close(window, cx);
                            },
                        )
                        .when(!saving && self.discard.is_none(), |button| {
                            let state = self.state.read(cx);
                            let downloads = state.model_downloads().read(cx);
                            let profile = &state.config().profile;
                            let tip = if downloads.running_for_speech_profile(profile)
                                && !downloads.stopping()
                            {
                                i18n::t(Key::SetupFrameSavedModels, cx)
                            } else if downloads.is_linux_ocr()
                                && downloads.running()
                                && !downloads.stopping()
                            {
                                i18n::t(Key::SetupFrameSavedOcr, cx)
                            } else {
                                i18n::t(Key::SetupFrameSaved, cx)
                            };
                            button.tooltip(tip)
                        })
                        .track_focus(&self.close_focus)
                        .tab_stop(true),
                    ))
                    .child(
                        row()
                            .ml_auto()
                            .max_w_full()
                            .min_w_0()
                            .flex_wrap()
                            .justify_end()
                            .when(self.previous_step(cx).is_some(), |el| {
                                el.child(kit::focus_target(
                                    kit::design_button(
                                        "setup-back",
                                        i18n::t(Key::NavBack, cx),
                                        ActionStyle {
                                            disabled_reason: self.back_disabled().then(|| {
                                                i18n::t(Key::SetupFrameFinishAction, cx).into()
                                            }),
                                            ..Default::default()
                                        },
                                        cx,
                                        Self::activate_back,
                                    )
                                    .track_focus(&self.back_focus)
                                    .tab_stop(true),
                                ))
                            })
                            .child(kit::focus_target(advance))
                            .children(primary.map(kit::focus_target)),
                    ),
            )
    }
}
