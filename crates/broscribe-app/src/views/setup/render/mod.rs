//! Rendering for the setup assistant. Actions and capture state live in the parent module.

use super::*;

mod access;
mod chrome;
mod landing;
mod models;
mod recommended;
mod step;
mod voice;

fn channel_line(channel: InputChannel, cx: &App) -> Option<AnyElement> {
    use kit::StatusKind;
    let (kind, text) = match channel {
        InputChannel::Average => return None,
        InputChannel::Selected(n) => (
            StatusKind::Info,
            i18n::fmt(Key::SetupMicChannelUsed, &[("number", &n.to_string())], cx),
        ),
        InputChannel::Unavailable {
            requested,
            available,
        } => (
            StatusKind::Attention,
            i18n::fmt(
                Key::SetupMicChannelUnavailable,
                &[
                    ("number", &requested.to_string()),
                    ("count", &available.to_string()),
                ],
                cx,
            ),
        ),
    };
    Some(kit::status_line("setup-channel-used", kind, text, cx).into_any_element())
}

/// A presentation choice for a step's existing action.
struct StepAction {
    id: &'static str,
    label: &'static str,
    disabled: Option<&'static str>,
    run: fn(&mut SetupAssistant, &mut Context<SetupAssistant>),
}

impl StepAction {
    fn button(&self, primary: bool, cx: &Context<SetupAssistant>) -> Button {
        let run = self.run;
        kit::design_button(
            self.id,
            self.label,
            kit::ActionStyle {
                variant: if primary {
                    kit::ActionVariant::Primary
                } else {
                    kit::ActionVariant::Outline
                },
                size: if primary {
                    kit::ActionSize::Large
                } else {
                    kit::ActionSize::Medium
                },
                disabled_reason: self.disabled.map(Into::into),
                ..Default::default()
            },
            cx,
            move |this, _, cx| run(this, cx),
        )
        .tab_stop(true)
    }
}

fn step_status(done: bool, cx: &App) -> &'static str {
    i18n::t(
        if done {
            Key::SetupFrameDoneSpoken
        } else {
            Key::SetupFrameNotDoneSpoken
        },
        cx,
    )
}

fn clipping_warning(cx: &App) -> Stateful<Div> {
    kit::status_line(
        "setup-too-loud",
        kit::StatusKind::Attention,
        i18n::t(Key::SetupFrameTooLoud, cx),
        cx,
    )
}

/// One outcome as a single line: `ok_role` (a `Label`, or the `Status`
/// of the assistant's own message) on success, an alert on failure.
fn outcome_line(id: impl Into<ElementId>, ok_role: Role, o: &Outcome, cx: &App) -> Stateful<Div> {
    let text = o.text_in(i18n::locale(cx));
    if o.succeeded() {
        kit::status_line_role(id, kit::StatusKind::Done, ok_role, text, cx)
    } else {
        error_line(id, text, cx)
    }
}

/// A transcript in a labelled box; each non-empty line is read as itself.
fn transcript_box(id: &'static str, label: &'static str, text: &str, cx: &App) -> impl IntoElement {
    div()
        .id(id)
        .role(Role::Article)
        .aria_label(label)
        .p_3()
        .rounded(cx.theme().radius)
        .border_1()
        .border_color(cx.theme().border)
        .text_role(TextRole::Reading)
        .children(text.lines().enumerate().map(|(i, l)| {
            if l.trim().is_empty() {
                div().child(l.to_owned()).into_any_element()
            } else {
                text_line(
                    (SharedString::from(format!("{id}-line")), i),
                    Role::Label,
                    l.to_owned(),
                )
                .into_any_element()
            }
        }))
}

impl SetupAssistant {
    fn render_body(&self, content: AnyElement, cx: &Context<Self>) -> impl IntoElement {
        let step = self.step;
        let narrow = self.narrow;
        let locale = i18n::locale(cx);
        let position = match step.position() {
            Some(i) if i < ESSENTIAL_SETUP_COUNT => Some(i18n::fmt(
                Key::SetupFrameStepPosition,
                &[
                    ("position", &crate::ui::format::integer_in(locale, i + 1)),
                    (
                        "total",
                        &crate::ui::format::integer_in(locale, ESSENTIAL_SETUP_COUNT),
                    ),
                    ("step", step.title_in(locale)),
                ],
                cx,
            )),
            Some(_) => Some(i18n::fmt(
                Key::SetupFrameRecommendedStep,
                &[("step", step.title_in(locale))],
                cx,
            )),
            None if narrow && step != Step::Welcome => {
                Some(self.essential_progress(Key::SetupFrameEssentialsDone, cx))
            }
            None => None,
        };
        let progress = |position: String| {
            text_line("setup-step-position", Role::Status, position)
                .text_role(TextRole::Caption)
                .text_color(cx.theme().muted_foreground)
                .min_w_0()
        };
        let heading = crate::ui::title("setup-step-title", self.step_heading(cx))
            .track_focus(&self.heading_focus)
            .when(matches!(step, Step::Welcome | Step::Ready), |heading| {
                heading.text_role(TextRole::Display)
            });
        let mascot = |art: gpui::Div| {
            div()
                .id("setup-mascot")
                .flex_none()
                .debug_selector(|| "setup-mascot".into())
                .child(art)
        };
        let inner = kit::stack()
            .flex_none()
            .w_full()
            .items_stretch()
            .gap(if narrow { kit::SPACE_3 } else { kit::SPACE_4 });
        let inner = if step == Step::Welcome {
            inner.max_w(gpui::rems(42.)).child(
                div()
                    .flex()
                    .items_start()
                    .when(narrow, |landing| landing.flex_col())
                    .gap(if narrow { kit::SPACE_3 } else { kit::SPACE_6 })
                    .child(mascot(kit::bro_logo(
                        gpui::px(if narrow { 96. } else { 160. }),
                        cx,
                    )))
                    .child(
                        kit::stack()
                            .gap(kit::SPACE_3)
                            .min_w_0()
                            .when_else(narrow, |text| text.w_full(), |text| text.flex_1())
                            .items_stretch()
                            .child(heading)
                            .child(content),
                    ),
            )
        } else {
            inner
                .max_w(gpui::rems(38.))
                .child(
                    div()
                        .flex()
                        .gap(kit::SPACE_4)
                        .items_start()
                        .child(
                            kit::stack()
                                .gap(kit::SPACE_1)
                                .flex_1()
                                .min_w_0()
                                .items_stretch()
                                .children(position.clone().filter(|_| !narrow).map(progress))
                                .child(heading),
                        )
                        .when(!narrow, |header| {
                            header.child(mascot(
                                kit::bro_face(kit::Face::Ready, gpui::px(96.), true, cx)
                                    .debug_selector(|| "setup-ready-face".into()),
                            ))
                        }),
                )
                .child(if matches!(step, Step::Models | Step::Storage) {
                    content
                } else {
                    kit::card("setup-card", cx)
                        .min_w_0()
                        .child(content)
                        .into_any_element()
                })
        };
        kit::stack()
            .relative()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .items_stretch()
            .gap_0()
            .when(narrow && step != Step::Welcome, |el| {
                let colour = cx.theme().muted_foreground;
                el.child(
                    div()
                        .id("setup-progress")
                        .flex()
                        .flex_none()
                        .flex_wrap()
                        .items_center()
                        .gap(kit::SPACE_2)
                        .p(kit::SPACE_4)
                        .py(kit::SPACE_2)
                        .border_b_1()
                        .border_color(cx.theme().border)
                        .bg(cx.theme().sidebar)
                        .child(div().flex().items_center().gap(kit::SPACE_1).children(
                            Step::DISPLAYED.into_iter().map(|candidate| {
                                let filled = candidate == step
                                    || candidate.completed(self.state.read(cx).config());
                                div()
                                    .flex_none()
                                    .h(kit::SPACE_2)
                                    .w(if candidate == step {
                                        kit::CONTROL_XS
                                    } else {
                                        kit::SPACE_2
                                    })
                                    .rounded_full()
                                    .border_1()
                                    .border_color(if filled { cx.theme().primary } else { colour })
                                    .when(filled, |dot| dot.bg(cx.theme().primary))
                            }),
                        ))
                        .children(
                            position.map(|text| progress(text).flex_1().min_w(gpui::rems(8.))),
                        )
                        .child(
                            div()
                                .id("setup-narrow-navigation")
                                .role(Role::Navigation)
                                .aria_label(i18n::t(Key::SetupFrameSetupSteps, cx))
                                .child(self.all_steps(cx)),
                        ),
                )
            })
            .child(
                kit::ScrollArea::from_div(kit::stack().id("setup-step-body"))
                    .track_scroll(&self.body_scroll)
                    .items_center()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .debug_selector(|| "setup-step-body".into())
                    .p(if narrow { kit::SPACE_4 } else { kit::SPACE_8 })
                    .py(if narrow { kit::SPACE_4 } else { kit::SPACE_6 })
                    .child(inner),
            )
            .when(self.discard.is_some(), |el| {
                el.child(div().absolute().inset_0().occlude())
            })
    }
}

impl Render for SetupAssistant {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.nav_focus.is_focused(window) || self.all_steps_focus.is_focused(window) {
            self.navigation_focus(window).focus(window, cx);
        } else if self.back_focus.is_focused(window) && self.previous_step(cx).is_none() {
            self.heading_focus.focus(window, cx);
        }
        let narrow = Self::is_narrow(window);
        self.narrow = narrow;
        let step = self.step;
        let step_changed = std::mem::replace(&mut self.rendered_step, step) != step;
        let action = self.step_action(cx);
        // After advancing, Enter should activate the new step's visible primary.
        if step_changed && action.is_some() && self.continue_focus.is_focused(window) {
            self.step_action_focus.focus(window, cx);
        } else if action.is_none() && self.step_action_focus.is_focused(window) {
            self.continue_focus.focus(window, cx);
        }
        let content = self.render_step(cx);
        div()
            .id("setup-assistant")
            .track_focus(&self.assistant_focus)
            .key_context("SetupAssistant")
            .capture_any_mouse_down(cx.listener(|this, _, window, _| {
                if this.discard.is_some() {
                    window.prevent_default();
                }
            }))
            .capture_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                if this.discard.is_some() && event.keystroke.key == "tab" {
                    let next = if this.keep_focus.is_focused(window) {
                        &this.discard_focus
                    } else {
                        &this.keep_focus
                    };
                    next.focus(window, cx);
                    window.prevent_default();
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(
                |this, _: &crate::ui::keymap::CancelTransient, window, cx| {
                    this.cancel_transient(window, cx);
                },
            ))
            .capture_action(
                cx.listener(|this, _: &gpui::component::input::Escape, window, cx| {
                    let owns_focus = [&this.name, &this.emails, &this.retention_days]
                        .into_iter()
                        .any(|input| input.focus_handle(cx).is_focused(window));
                    if owns_focus {
                        this.cancel_transient(window, cx);
                    }
                }),
            )
            .on_action(
                cx.listener(|this, _: &gpui::base::actions::Cancel, window, cx| {
                    this.cancel_transient(window, cx);
                }),
            )
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                match event.keystroke.key.as_str() {
                    "escape" if !event.keystroke.modifiers.modified() => {
                        this.cancel_transient(window, cx);
                        return;
                    }
                    "enter" if this.discard.is_some() && this.keep_focus.is_focused(window) => {
                        this.keep_working(window, cx);
                        window.prevent_default();
                    }
                    "enter" if this.back_focus.is_focused(window) => {
                        this.activate_back(window, cx);
                        window.prevent_default();
                    }
                    "enter" if this.close_focus.is_focused(window) => {
                        this.request_close(window, cx);
                        window.prevent_default();
                    }
                    "enter" if this.continue_focus.is_focused(window) => {
                        this.activate_primary(window, cx);
                        window.prevent_default();
                    }
                    "enter"
                        if this.heading_focus.is_focused(window)
                            || this.step_action_focus.is_focused(window)
                            || this.assistant_focus.is_focused(window)
                            || window.focused(cx).is_none() =>
                    {
                        this.activate_footer_primary(window, cx);
                        window.prevent_default();
                    }
                    _ => return,
                }
                cx.stop_propagation();
            }))
            .on_drop(cx.listener(|this, paths: &gpui::ExternalPaths, _, cx| {
                crate::views::import_sheet::ImportRuns::request_dialog(
                    crate::views::import_sheet::dropped_paths(paths),
                    cx,
                );
                this.state
                    .update(cx, |_, cx| cx.emit(crate::state::AppEvent::OpenMainWindow));
            }))
            .role(Role::Main)
            .aria_label(i18n::t(Key::SettingsGeneralSetupLabel, cx))
            .size_full()
            .flex()
            .when(!narrow && step != Step::Welcome, |el| {
                el.child(self.render_nav(window, cx))
            })
            .child(
                div()
                    .id("setup-step")
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .bg(cx.theme().background)
                    .debug_selector(|| "setup-step".into())
                    .child(self.render_body(content, cx))
                    .child(self.render_footer(action, cx)),
            )
    }
}
