//! A temporary dictation belongs to one open Dictation view. Only an explicit
//! copy puts its text on the clipboard, including after interrupted processing.

use super::*;

impl DictationView {
    pub(super) fn forget_temporary(&mut self, owner: gpui::EntityId, cx: &mut App) {
        self.temporary = None;
        if let Some(controller) = self.controller(cx) {
            controller.update(cx, |ctl, cx| {
                if ctl
                    .session()
                    .is_some_and(|s| s.origin == Origin::Temporary(owner))
                {
                    ctl.cancel(cx);
                }
            });
        }
    }

    fn temporary_copy(&self, result: &TemporaryText, original: bool, cx: &Context<Self>) -> Button {
        let id = result.id.clone();
        let label = if self
            .copied
            .as_ref()
            .is_some_and(|(key, source)| key == &id && *source == original)
        {
            Key::DictationCopied
        } else if original {
            Key::DictationCopyOriginal
        } else {
            Key::DictationCopy
        };
        kit::design_button(
            if original {
                "dictation-temporary-copy-original"
            } else {
                "dictation-temporary-copy"
            },
            i18n::t(label, cx),
            ActionStyle::default(),
            cx,
            move |this, _, cx| {
                let Some(result) = this.temporary.as_ref().filter(|r| r.id == id) else {
                    return;
                };
                let value = if original {
                    result.original.as_ref()
                } else {
                    Some(&result.text)
                };
                if let Some(value) = value {
                    this.copy_text(id.clone(), value.clone(), original, cx);
                }
            },
        )
    }

    pub(super) fn temporary_card(&self, cx: &mut Context<Self>) -> gpui::Stateful<gpui::Div> {
        let owner = cx.entity_id();
        let origin = Origin::Temporary(owner);
        let controller = self.controller(cx);
        let active = controller
            .as_ref()
            .and_then(|ctl| ctl.read(cx).session())
            .filter(|s| s.is_active());
        let current = active.filter(|s| s.origin == origin);
        let serial = current.map(|s| s.serial);
        let mut actions = div().flex().flex_wrap().items_center().gap(kit::SPACE_2);
        if let Some(result) = &self.temporary {
            let id = result.id.clone();
            actions = actions
                .child(self.temporary_copy(result, false, cx))
                .when(result.original.is_some(), |row| {
                    row.child(self.temporary_copy(result, true, cx))
                })
                .child(kit::text_action(
                    "dictation-temporary-discard",
                    i18n::t(Key::DictationTemporaryDiscard, cx),
                    cx,
                    move |this, _, cx| {
                        if this.temporary.as_ref().is_some_and(|r| r.id == id) {
                            this.forget_temporary(owner, cx);
                            cx.notify();
                        }
                    },
                ));
        } else {
            let disabled = controller.is_none()
                || active.is_some_and(|s| s.origin != origin || s.phase == Phase::Writing);
            actions = actions.child(kit::design_button(
                "dictation-temporary-start",
                i18n::t(
                    if current.is_some() {
                        Key::DictationStop
                    } else {
                        Key::DictationTemporaryStart
                    },
                    cx,
                ),
                ActionStyle {
                    disabled_reason: disabled.then(|| i18n::t(Key::DictationTryBusy, cx).into()),
                    ..ActionStyle::default()
                },
                cx,
                move |this, window, cx| {
                    if this.temporary.is_some() {
                        return;
                    }
                    if let Some(controller) = this.controller(cx) {
                        this.focus.focus(window, cx);
                        controller.update(cx, |ctl, cx| match serial {
                            Some(id) if ctl.session().is_some_and(|s| s.serial == id) => {
                                ctl.finish(cx)
                            }
                            None => ctl.start(origin, cx),
                            _ => {}
                        });
                    }
                },
            ));
            if let Some(serial) = serial {
                actions = actions.child(kit::text_action(
                    "dictation-temporary-cancel",
                    i18n::t(Key::CommonCancel, cx),
                    cx,
                    move |this, _, cx| {
                        if let Some(controller) = this.controller(cx) {
                            controller.update(cx, |ctl, cx| {
                                if ctl.session().is_some_and(|s| s.serial == serial) {
                                    ctl.cancel(cx);
                                }
                            });
                        }
                    },
                ));
            }
        }
        kit::as_card(div(), cx)
            .id("dictation-temporary")
            .flex()
            .flex_col()
            .gap(kit::SPACE_2)
            .px(kit::SPACE_4)
            .py(kit::SPACE_3)
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(kit::SPACE_2)
                    .flex_wrap()
                    .child(
                        heading(
                            "dictation-temporary-heading",
                            i18n::t(Key::DictationTemporaryHeading, cx),
                        )
                        .text_role(TextRole::Label),
                    )
                    .child(actions),
            )
            .child(
                text_line(
                    "dictation-temporary-hint",
                    Role::Label,
                    i18n::t(Key::DictationTemporaryHint, cx),
                )
                .text_role(TextRole::Caption)
                .whitespace_normal()
                .text_color(kit::row_metadata_colour(false, cx)),
            )
            .when_some(self.temporary.as_ref(), |card, result| {
                card.child(kit::status_line(
                    "dictation-temporary-status",
                    if result.incomplete {
                        StatusKind::Attention
                    } else {
                        StatusKind::Done
                    },
                    i18n::t(
                        if result.target_blocked {
                            Key::DictationNoEditor
                        } else if result.incomplete {
                            Key::DictationTemporaryIncomplete
                        } else {
                            Key::DictationTemporaryReady
                        },
                        cx,
                    ),
                    cx,
                ))
                .child(
                    text_line("dictation-temporary-text", Role::Label, result.text.clone())
                        .whitespace_normal()
                        .text_role(TextRole::Body),
                )
            })
    }
}
