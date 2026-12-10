use super::*;
use crate::ui::kit::{InSet as _, SetSize as _};
use gpui::Div;
use gpui::component::scroll::ScrollableElement as _;

impl PeopleView {
    pub(super) fn contacts_import_control(
        &self,
        empty: bool,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        const NOTE: &str = "Imports names and email addresses from a vCard (.vcf) or CSV file. Nothing else is read.";
        let action = Button::new("people-import-contacts")
            .label("Import contacts…")
            .icon(gpui::assets::IconName::Import)
            .small()
            .outline()
            .tooltip(NOTE)
            .tab_stop(true)
            .disabled(self.importing_contacts)
            .on_click(cx.listener(|this, _, _, cx| this.import_contacts(cx)));
        let actions = || {
            div()
                .flex()
                .flex_wrap()
                .max_w_full()
                .items_center()
                .gap(kit::SPACE_2)
        };
        let controls = if empty && self.contacts_tip == Some(true) {
            kit::banner(
                "people-import-contacts-note",
                kit::StatusKind::Pending,
                Role::Note,
                NOTE,
                cx,
            )
            .child(
                actions().child(action).child(
                    Button::new("people-import-contacts-dismiss")
                        .label("Dismiss")
                        .ghost()
                        .tab_stop(true)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.contacts_tip = Some(false);
                            cx.notify();
                        })),
                ),
            )
        } else {
            kit::stack()
                .items_start()
                .gap_1()
                .child(
                    actions()
                        .when(!empty, |row| row.child(self.add_button(cx)))
                        .child(action),
                )
                .when(empty, |controls| {
                    controls.child(muted("people-import-contacts-note", NOTE, cx))
                })
        };
        controls.when_some(self.import_contacts_result.as_ref(), |el, result| {
            el.child(match result {
                Ok(text) => kit::status_line(
                    "people-import-contacts-result",
                    kit::StatusKind::Done,
                    text.clone(),
                    cx,
                ),
                Err(text) => kit::status_line(
                    "people-import-contacts-result",
                    kit::StatusKind::Failed,
                    text.clone(),
                    cx,
                ),
            })
        })
    }

    pub(super) fn add_button(&self, cx: &Context<Self>) -> Button {
        button(
            "people-add",
            "Add person…",
            self.editor.is_none(),
            cx,
            Self::start_add,
        )
        .small()
        .outline()
        .icon(gpui::assets::IconName::UserPlus)
        .accessibility_label("Add person…")
        .tooltip("Add person…")
        .track_focus(&self.add_focus)
        .debug_selector(|| "people-add".into())
    }

    fn message_status(&self, cx: &Context<Self>) -> Option<impl IntoElement> {
        self.message.as_ref().map(|message| {
            kit::status_line(
                "people-message",
                self.message_kind,
                message.words.clone(),
                cx,
            )
            .when_some(message.copy.clone(), |status, details| {
                status
                    .w_full()
                    .child(crate::views::removal_result::copy_details(
                        "people-forget-copy",
                        details,
                        cx,
                    ))
            })
        })
    }

    pub(super) fn render_list(&self, window: &Window, cx: &Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let single = self.embedded
            && crate::ui::PaneLayout::for_window(window) == crate::ui::PaneLayout::Single;
        let query = self.search.read(cx).value();
        let list = div()
            .id("people-list")
            .debug_selector(|| "people-list-viewport".into())
            .role(Role::ListBox)
            .aria_label("People")
            .set_size(self.visible_rows.len())
            .track_focus(&self.focus_handle.clone().tab_index(0).tab_stop(true))
            .key_context("PeopleList")
            .on_action(cx.listener(|this, _: &kit::OpenRowMenu, window, cx| {
                if let Some(id) = this.selected.clone()
                    && let Some(row) = this
                        .visible_rows
                        .iter()
                        .position(|&i| this.people[i].summary.id == id)
                {
                    let viewport = this.list_scroll.viewport_bounds();
                    let row = this.list_scroll.bounds_for_item(row);
                    let position = gpui::point(
                        viewport.left() + kit::SPACE_3.to_pixels(window.rem_size()),
                        row.map_or(viewport.top(), |row| row.bottom())
                            .clamp(viewport.top(), viewport.bottom()),
                    );
                    this.open_row_menu(id, position, window, cx);
                }
                cx.stop_propagation();
            }))
            .on_action(cx.listener(|this, _: &ForgetSelectedPerson, window, cx| {
                if let Some(id) = this.selected.clone() {
                    this.run_list_action(id, ListAction::Forget(ForgetKind::Person), window, cx);
                }
                cx.stop_propagation();
            }))
            .on_key_down(cx.listener(Self::on_list_key))
            .flex()
            .flex_col()
            .gap_1()
            .flex_1()
            .min_h_0()
            .relative()
            .child(
                kit::virtual_list(
                    "people-rows",
                    &self.list_scroll,
                    cx.processor(move |this, ix, window, cx| {
                        this.person_row(
                            ix,
                            &this.people[this.visible_rows[ix]],
                            this.focus_handle.contains_focused(window, cx),
                            single,
                            cx,
                        )
                        .into_any_element()
                    }),
                )
                .size_full()
                .pr(kit::LIST_SCROLLBAR_GUTTER),
            )
            .vertical_scrollbar(&self.list_scroll);
        kit::stack()
            .id("people-list-pane")
            .debug_selector(|| "people-list-pane".into())
            .items_stretch()
            .gap(kit::SPACE_2)
            .when_else(
                single,
                |list| list.w_full(),
                |list| {
                    kit::as_card(list, cx)
                        .w(gpui::rems(LIST_WIDTH))
                        .flex_none()
                        .p(kit::DESK_PADDING)
                },
            )
            .h_full()
            .overflow_hidden()
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_baseline()
                    .gap(kit::SPACE_2)
                    .when(self.embedded && !single, |line| {
                        line.child(
                            crate::ui::subheading("people-list-heading", "People")
                                .aria_level(2)
                                .text_role(TextRole::Subheading)
                                .debug_selector(|| "people-list-heading".into()),
                        )
                    })
                    .child(
                        text_line(
                            "people-count",
                            Role::Status,
                            count(self.visible_rows.len() as u64, "person", "people"),
                        )
                        .text_role(TextRole::Caption)
                        .text_color(theme.muted_foreground)
                        .debug_selector(|| "people-count".into()),
                    ),
            )
            .child(
                Input::new(&self.search)
                    .prefix(gpui::component::Icon::new(gpui::assets::IconName::Search))
                    .cleanable(true)
                    .aria_label("Search people"),
            )
            .child(self.contacts_import_control(false, cx))
            .when(
                single
                    && self
                        .message
                        .as_ref()
                        .is_some_and(|message| message.copy.is_some()),
                |pane| {
                    pane.children(self.message_status(cx))
                        .when(self.record_after_forget, |pane| {
                            pane.child(self.record_voice_button("person-record-after-forget", cx))
                        })
                },
            )
            .when_some(self.list_error.as_ref(), |pane, error| {
                pane.child(kit::retry_line_with_id(
                    "people-list-error",
                    "people-list-retry",
                    people_load_failure(error),
                    cx,
                    |this, _, cx| this.reload(cx),
                ))
            })
            .when(self.people.is_empty() && self.list_loading, |pane| {
                pane.child(kit::status_line(
                    "people-list-loading",
                    StatusKind::Pending,
                    "Loading people…",
                    cx,
                ))
            })
            .when(
                !query.trim().is_empty() && self.visible_rows.is_empty() && !self.people.is_empty(),
                |pane| {
                    pane.child(text_line(
                        "people-none",
                        Role::Status,
                        format!("Nobody matches “{}”.", query.trim()),
                    ))
                },
            )
            // The list is one Tab stop; arrow keys move its selection.
            .child(kit::focus_target(list))
            .children(self.row_popup.as_ref().map(|popup| popup.render()))
    }

    pub(super) fn person_row(
        &self,
        ix: usize,
        row: &PersonRow,
        focused: bool,
        compact: bool,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let person = &row.summary;
        let selected = self.selected.as_ref() == Some(&person.id);
        let name = person_picker::display_name(&person.name, person.is_self, &person.id);
        let email = person.emails.first().map_or("No email", String::as_str);
        let meetings = speaker_meetings(person.meetings);
        let samples = if row.voice_samples == 0 {
            "No voice yet".into()
        } else {
            count(row.voice_samples as u64, "voice sample", "voice samples")
        };
        let label = format!(
            "{name}{}, {email}, {meetings}, {samples}",
            if person.is_self { ", you" } else { "" }
        );
        let id = person.id.clone();
        let menu_id = id.clone();
        let metadata = kit::row_metadata_colour(selected, cx);
        kit::list_row(("person-row", ix), selected, focused, cx)
            .debug_selector(move || format!("people-row-{ix}"))
            .flex_shrink_0()
            .role(Role::ListBoxOption)
            .aria_label(label)
            .aria_selected(selected)
            .in_set(ix, self.visible_rows.len())
            .when(selected && focused, |row| row.aria_active_descendant())
            .items_start()
            .gap(kit::SPACE_2)
            .py(if compact { kit::SPACE_1 } else { kit::SPACE_2 })
            .tooltip(kit::title_tooltip(name.clone()))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.request_selection(id.clone(), true, window, cx);
                if this.pending_selection.is_none()
                    && (!this.single_detail
                        || crate::ui::PaneLayout::for_window(window)
                            != crate::ui::PaneLayout::Single)
                {
                    this.focus_handle.focus(window, cx);
                }
            }))
            .child(div().pt(kit::SPACE_HALF).child(kit::profile_avatar(
                if person.is_self {
                    kit::AvatarIdentity::Me
                } else {
                    kit::AvatarIdentity::Person {
                        name: &name,
                        hue: person.hue,
                    }
                },
                kit::AvatarSize::Md,
                self.photos.get(&person.id),
                cx,
            )))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .when(!compact, |facts| facts.gap(kit::SPACE_HALF))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_role(TextRole::Label)
                                    .when(selected, |line| {
                                        line.font_weight(gpui::FontWeight::SEMIBOLD)
                                    })
                                    .child(name),
                            )
                            .when(person.is_self, |row| {
                                row.child(kit::badge(kit::BadgeTone::Neutral, "You", cx))
                            }),
                    )
                    .child(
                        div()
                            .whitespace_normal()
                            .text_role(TextRole::Caption)
                            .text_color(metadata)
                            .child(email.to_owned()),
                    )
                    .child(
                        div()
                            .whitespace_normal()
                            .text_role(TextRole::Caption)
                            .text_color(metadata)
                            .child(format!("{meetings} · {samples}")),
                    ),
            )
            .on_mouse_down(
                gpui::MouseButton::Right,
                cx.listener(move |this, event: &gpui::MouseDownEvent, window, cx| {
                    this.open_row_menu(menu_id.clone(), event.position, window, cx);
                    cx.stop_propagation();
                }),
            )
    }

    pub(super) fn person_header(
        &self,
        id: &PersonId,
        window: &Window,
        cx: &Context<Self>,
    ) -> Option<impl IntoElement> {
        let summary = self
            .people_index
            .position(id)
            .and_then(|i| self.people.get(i))
            .map(|row| &row.summary);
        let detail = self.detail.as_ref();
        let (name, is_self, hue, email) = if let Some(detail) = detail {
            let person = &detail.person;
            (
                display_name(person),
                person.is_self,
                person.hue(),
                person.emails.first(),
            )
        } else {
            let person = summary?;
            (
                person_picker::display_name(&person.name, person.is_self, id),
                person.is_self,
                person.hue,
                person.emails.first(),
            )
        };
        let avatar = if is_self {
            kit::AvatarIdentity::Me
        } else {
            kit::AvatarIdentity::Person { name: &name, hue }
        };
        let mut facts = vec![email.cloned().unwrap_or_else(|| "No email".into())];
        if let Some(summary) = summary {
            facts.push(speaker_meetings(summary.meetings));
            facts.push(format!("{} of speech", length(summary.talk_s)));
        }
        let single = self.embedded
            && crate::ui::PaneLayout::for_window(window) == crate::ui::PaneLayout::Single;
        Some(
            div()
                .debug_selector(|| "person-profile-header".into())
                .w_full()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(kit::SPACE_3)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(kit::SPACE_3)
                        .flex_grow(1.)
                        .flex_shrink(1.)
                        .flex_basis(gpui::rems(14.))
                        .min_w_0()
                        .child(kit::profile_avatar(
                            avatar,
                            if single {
                                kit::AvatarSize::Lg
                            } else {
                                kit::AvatarSize::Xl
                            },
                            self.photos.get(id),
                            cx,
                        ))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(
                                    div()
                                        .flex()
                                        .flex_wrap()
                                        .items_center()
                                        .gap(kit::SPACE_2)
                                        .child(
                                            title("person-name", name.clone())
                                                .aria_level(if self.embedded { 2 } else { 1 }),
                                        )
                                        .when(is_self, |row| {
                                            row.child(kit::badge(
                                                kit::BadgeTone::Neutral,
                                                "You",
                                                cx,
                                            ))
                                        }),
                                )
                                .child(
                                    text_line("person-summary", Role::Label, facts.join(" · "))
                                        .text_role(TextRole::Caption)
                                        .text_color(cx.theme().muted_foreground),
                                ),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_none()
                        .flex_wrap()
                        .items_center()
                        .max_w_full()
                        .gap(kit::SPACE_2)
                        .child(
                            button(
                                "person-edit",
                                "Edit",
                                detail.is_some()
                                    && self.editor.is_none()
                                    && !self.forgetting_selected(),
                                cx,
                                |this: &mut Self, window, cx| this.start_edit(window, cx),
                            )
                            .track_focus(&self.edit_focus)
                            .icon(gpui::assets::IconName::Pencil)
                            .outline()
                            .accessibility_label(format!("Edit {name}")),
                        )
                        .when(
                            detail.is_some()
                                && self.editor.is_none()
                                && !self.forgetting_selected(),
                            |row| row.child(self.person_more(window, cx)),
                        ),
                ),
        )
    }

    fn person_more(&self, window: &Window, cx: &Context<Self>) -> impl IntoElement {
        let trigger = kit::design_button(
            "person-more",
            "More",
            kit::ActionStyle {
                after: Some(gpui::assets::IconName::ChevronDown),
                ..Default::default()
            },
            cx,
            Self::toggle_person_more,
        )
        .track_focus(&self.more_focus);
        self.more.render(
            "person-more-popover",
            trigger,
            "Person actions",
            || {
                if let Some((picker, _)) = &self.merge_picker {
                    return picker.clone().into_any_element();
                }
                kit::stack()
                    .w_full()
                    .child(
                        kit::text_action(
                            "person-merge",
                            "Merge with another person…",
                            cx,
                            Self::begin_profile_merge,
                        )
                        .track_focus(&self.more_action_focus),
                    )
                    .child(kit::text_action(
                        "person-more-forget-voice",
                        "Forget voice",
                        cx,
                        |this: &mut Self, window, cx| {
                            this.forget_from_more(ForgetKind::Voice, window, cx)
                        },
                    ))
                    .child(kit::text_action(
                        "person-more-forget-person",
                        "Forget person",
                        cx,
                        |this: &mut Self, window, cx| {
                            this.forget_from_more(ForgetKind::Person, window, cx)
                        },
                    ))
                    .into_any_element()
            },
            window,
            cx,
        )
    }

    pub(super) fn render_detail(&self, window: &Window, cx: &Context<Self>) -> AnyElement {
        if self.adding_person() {
            let pane = kit::as_card(
                kit::ScrollArea::from_div(kit::stack().id("person-detail")),
                cx,
            )
            .track_scroll(&self.detail_scroll)
            .track_focus(&self.detail_focus)
            .flex_1()
            .min_w_0()
            .h_full()
            .p_4()
            .child(heading("add-person-heading", "Add person"))
            .child(kit::focus_target(self.render_editor(cx)));
            return pane.into_any_element();
        }
        let single = self.embedded
            && crate::ui::PaneLayout::for_window(window) == crate::ui::PaneLayout::Single;
        let pane = kit::as_card(
            kit::ScrollArea::from_div(kit::stack().id("person-detail")),
            cx,
        )
        .track_scroll(&self.detail_scroll)
        .debug_selector(|| "person-detail-viewport".into())
        .track_focus(&self.detail_focus)
        .key_context("PeopleDetail")
        .on_action(cx.listener(|this, _: &Undo, _, cx| {
            if this.editor.is_none() && this.undo.is_some() {
                this.undo_edit(cx);
                cx.stop_propagation();
            } else if this.editor.is_none()
                && matches!(
                    &this.identity_undo,
                    Some(IdentityUndo::Ready { person, .. }) if this.selected.as_ref() == Some(person)
                )
            {
                this.undo_identity_action(cx);
                cx.stop_propagation();
            } else {
                cx.propagate();
            }
        }))
        .role(Role::Group)
        .aria_label("Person details")
        .gap(if single { kit::SPACE_2 } else { kit::SPACE_6 })
        .flex_1()
        .min_w_0()
        .h_full()
        .p(kit::DESK_PADDING)
        .when(single, |pane| pane.p(kit::SPACE_4).py(kit::SPACE_3))
        .when(single, |pane| {
            pane.child(kit::design_button(
                "person-back",
                "Back to People",
                kit::ActionStyle {
                    variant: kit::ActionVariant::Ghost,
                    size: kit::ActionSize::Small,
                    before: Some(gpui::assets::IconName::ArrowLeft),
                    ..Default::default()
                },
                cx,
                |this: &mut Self, window, cx| {
                    this.show_single_detail(false, window, cx);
                },
            ))
        })
        .when(!self.embedded && self.selected.is_none(), |pane| {
            pane.child(title("people-title", "People"))
        })
        .children(
            self.selected
                .as_ref()
                .and_then(|id| self.person_header(id, window, cx))
                .map(kit::focus_target),
        )
        .children(self.message.as_ref().map(|message| {
            let undo = self
                .undo
                .as_ref()
                .filter(|undo| self.selected.as_ref() == Some(&undo.person));
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(kit::CONTROL_GAP)
                .when(message.copy.is_some(), |row| row.w_full())
                .children(self.message_status(cx))
                .children(undo.map(|undo| {
                    button(
                        "person-undo-edit",
                        if undo.running { "Undoing…" } else { "Undo" },
                        !undo.running,
                        cx,
                        |this: &mut Self, _, cx| this.undo_edit(cx),
                    )
                    .ghost()
                    .tooltip("Undo the last edit of this person")
                    .children(Kbd::binding_for_action_in(
                        &Undo,
                        &self.detail_focus,
                        window,
                    ))
                }))
                .when(
                    matches!(self.own_voice_undo, Some(own_voice::VoiceUndo::Ready(_))),
                    |line| {
                        line.child(kit::text_action(
                            "person-undo-own-voice",
                            "Undo voice identification",
                            cx,
                            |this: &mut Self, _, cx| this.undo_own_voice(cx),
                        ))
                    },
                )
                .when_some(
                    match &self.identity_undo {
                        Some(IdentityUndo::Ready { person, label, .. })
                            if self.selected.as_ref() == Some(person) =>
                        {
                            Some(*label)
                        }
                        _ => None,
                    },
                    |line, label| {
                        line.child(kit::text_action(
                            "person-undo-identity-action",
                            label,
                            cx,
                            |this: &mut Self, _, cx| this.undo_identity_action(cx),
                        ))
                    },
                )
                .when(self.record_after_forget, |line| {
                    line.child(self.record_voice_button("person-record-after-forget", cx))
                })
        }))
        .children(self.recheck_panel(cx))
        .when(self.merge_blocks_selected(), |pane| {
            pane.child(kit::status_line(
                "person-pending-merge",
                StatusKind::Attention,
                "A profile merge is waiting to finish. Forget is available after it finishes.",
                cx,
            ))
            .child(kit::text_action(
                "person-resume-in-review",
                "Open Review",
                cx,
                |this: &mut Self, _, cx| this.state.update(cx, |state, cx| state.open_review(cx)),
            ))
        });
        let Some(detail) = &self.detail else {
            let pane = if let Some(error) = &self.detail_error {
                pane.child(kit::retry_line(
                    "person-detail-state",
                    failure_text("Couldn't load this person.", error, ""),
                    cx,
                    |this, _, cx| this.load_detail(cx),
                ))
            } else if self.detail_loading {
                pane.child(kit::status_line(
                    "person-detail-loading",
                    StatusKind::Pending,
                    "Loading voice samples and meetings…",
                    cx,
                ))
            } else if self.people.is_empty() && self.list_loading {
                pane
            } else {
                pane.child(kit::empty_state(
                    "person-detail-empty-title",
                    "No person selected",
                    text_line(
                        "person-detail-state",
                        Role::Label,
                        "Select a person to see their voice samples and meetings.",
                    ),
                    false,
                    None,
                    None,
                    cx,
                ))
            };
            return pane.into_any_element();
        };
        let person = &detail.person;
        let name = display_name(person);
        let pane = if self.editor.is_some() {
            pane.child(kit::focus_target(self.render_editor(cx)))
        } else {
            pane.child(
                kit::stack()
                    .w_full()
                    .gap(kit::SPACE_2)
                    .child(fact_row(
                        "person-aliases",
                        "Other names",
                        person.aliases.join(", "),
                        cx,
                    ))
                    .child(fact_row(
                        "person-emails",
                        "Emails",
                        person.emails.join(", "),
                        cx,
                    ))
                    .child(fact_row(
                        "person-notes",
                        "Notes",
                        detail.notes.trim().to_owned(),
                        cx,
                    )),
            )
        };

        let pane = pane
            .child(self.person_voice(detail, &name, cx))
            .child(self.person_meetings(detail, cx))
            .child(kit::focus_target(self.render_identity_checks(detail, cx)))
            .child(
                kit::stack()
                    .gap(kit::SPACE_2)
                    .child(kit::card_header(
                        "person-directory-section",
                        "Work directory",
                        None,
                        [],
                        cx,
                    ))
                    .child(kit::focus_target(self.directory_popover(&name, cx))),
            )
            .when(self.editor.is_none(), |pane| {
                pane.child(kit::focus_target(self.forget_section(&name, cx)))
            });
        pane.into_any_element()
    }

    fn person_voice(&self, detail: &PersonDetail, name: &str, cx: &Context<Self>) -> Div {
        let empty = detail.samples.is_empty();
        let outlier_count = detail
            .samples
            .iter()
            .filter(|sample| sample.outlier.is_some())
            .count();
        let ordered_samples: Vec<&VoiceSample> = detail
            .samples
            .iter()
            .filter(|sample| sample.outlier.is_some())
            .chain(
                detail
                    .samples
                    .iter()
                    .filter(|sample| sample.outlier.is_none()),
            )
            .collect();
        let section = kit::stack()
            .w_full()
            .gap(kit::SPACE_2)
            .child(kit::card_header(
                "person-samples-heading",
                "Voice",
                (!empty).then_some(detail.samples.len()),
                [],
                cx,
            ));
        let section = if empty {
            let words = if detail.person.is_self {
                "No voice samples yet. Record your voice to help BroScribe recognise you.".into()
            } else {
                format!(
                    "No voice samples yet. BroScribe learns {name}’s voice when you name them in a meeting."
                )
            };
            section.child(
                text_line("person-samples-none", Role::Label, words)
                    .debug_selector(|| "person-voice-status".into()),
            )
        } else {
            let confirmed = detail
                .samples
                .iter()
                .any(|sample| sample.strength == Strength::Confirmed);
            section
                .child(
                    text_line(
                        "person-voice-status",
                        Role::Label,
                        if confirmed {
                            "Has confirmed voice samples"
                        } else {
                            "Has unconfirmed voice samples"
                        },
                    )
                    .debug_selector(|| "person-voice-status".into()),
                )
                .when(outlier_count > 0, |section| {
                    section.child(kit::status_line(
                        "person-voice-outliers",
                        StatusKind::Attention,
                        format!(
                            "{} from this person’s other recordings.",
                            count(
                                outlier_count as u64,
                                "voice sample sounds different",
                                "voice samples sound different",
                            )
                        ),
                        cx,
                    ))
                })
        };
        section
            .when(detail.person.is_self, |section| {
                section.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(kit::SPACE_2)
                        .when(!self.record_after_forget, |actions| {
                            actions.child(kit::focus_target(
                                self.record_voice_button("person-record-voice", cx),
                            ))
                        })
                        .child(kit::focus_target(
                            kit::design_button(
                                "person-use-own-voice",
                                "Use my voice from a meeting…",
                                Default::default(),
                                cx,
                                Self::open_own_voice,
                            )
                            .track_focus(&self.own_voice_focus),
                        )),
                )
            })
            .when(!empty, |section| {
                section
                    .child(
                        kit::as_inset(div(), cx)
                            .id("voice-samples")
                            .w_full()
                            .border_1()
                            .border_color(cx.theme().border)
                            .role(Role::List)
                            .aria_label("Voice samples")
                            .flex()
                            .flex_col()
                            .children(
                                ordered_samples
                                    .into_iter()
                                    .take(if self.samples_expanded {
                                        usize::MAX
                                    } else {
                                        PERSON_SAMPLES_SHOWN
                                    })
                                    .enumerate()
                                    .map(|(ix, sample)| {
                                        kit::focus_target(self.sample_row(
                                            ix,
                                            &detail.person.id,
                                            sample,
                                            cx,
                                        ))
                                    }),
                            ),
                    )
                    .when(detail.samples.len() > PERSON_SAMPLES_SHOWN, |pane| {
                        let words = if self.samples_expanded {
                            "Show fewer samples".into()
                        } else {
                            format!("Show all {} samples", detail.samples.len())
                        };
                        pane.child(kit::focus_target(kit::text_action(
                            "person-more-samples",
                            words,
                            cx,
                            |this: &mut Self, _, cx| {
                                if this.samples_expanded {
                                    this.playback.stop(&this.state, cx);
                                }
                                this.samples_expanded = !this.samples_expanded;
                                cx.notify();
                            },
                        )))
                    })
            })
    }

    fn person_meetings(&self, detail: &PersonDetail, cx: &Context<Self>) -> Div {
        let section = kit::stack()
            .w_full()
            .gap(kit::SPACE_2)
            .child(kit::card_header(
                "person-meetings-heading",
                "Meetings",
                (!detail.meetings.is_empty()).then_some(detail.meetings.len()),
                [],
                cx,
            ));
        if detail.meetings.is_empty() {
            section.child(muted(
                "person-meetings-none",
                "No meetings to show yet.",
                cx,
            ))
        } else {
            let id = detail.person.id.clone();
            section
                .child(
                    kit::as_inset(div(), cx)
                        .id("person-meetings")
                        .role(Role::List)
                        .aria_label("Meetings")
                        .w_full()
                        .border_1()
                        .border_color(cx.theme().border)
                        .flex()
                        .flex_col()
                        .children(
                            detail
                                .meetings
                                .iter()
                                .take(PERSON_MEETINGS_SHOWN)
                                .enumerate()
                                .map(|(ix, meeting)| {
                                    kit::focus_target(self.person_meeting_row(ix, meeting, cx))
                                }),
                        ),
                )
                .when(detail.meetings.len() > PERSON_MEETINGS_SHOWN, |pane| {
                    pane.child(kit::focus_target(
                        button(
                            "person-meetings-all",
                            format!("Show all {} meetings", detail.meetings.len()),
                            true,
                            cx,
                            move |this: &mut Self, _, cx| {
                                this.state.update(cx, |state, cx| {
                                    state.navigate(Route::LibraryPerson { person: id.clone() }, cx)
                                });
                            },
                        )
                        .link()
                        .debug_selector(|| "person-meetings-all".into()),
                    ))
                })
        }
    }

    fn person_meeting_row(
        &self,
        ix: usize,
        meeting: &MeetingHit,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let title = meeting.title.as_deref().unwrap_or("Untitled meeting");
        let date = crate::ui::format::local_date_time(&meeting.started_at);
        let duration = length(meeting.duration_s);
        let id = meeting.meeting_id.clone();
        let row = kit::MeetingRow {
            title,
            facts: &[&date, &duration],
            flag: None,
            people: &[],
            selected: false,
            list_focused: false,
        };
        let theme = cx.theme();
        let (hover, active) = (theme.list_hover, theme.list_active);
        div()
            .id(("person-meeting", ix))
            .role(Role::ListItem)
            .when(ix > 0, |row| row.border_t_1().border_color(theme.border))
            .child(kit::focus_target(
                kit::focus_ring(
                    &self.meeting_focus[ix],
                    gpui::base::Button::new(("person-meeting-open", ix))
                        .accessibility_label(format!(
                            "Open {title}, {}, {}",
                            crate::ui::format::spoken_date_time(&meeting.started_at),
                            spoken_length(meeting.duration_s)
                        ))
                        .track_focus(&self.meeting_focus[ix])
                        .w_full()
                        .min_w_0()
                        .rounded(kit::RADIUS_CONTROL)
                        .hover(move |style| style.bg(hover))
                        .active(move |style| style.bg(active))
                        // GPUI translates plain Enter and Space into clicks.
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.state
                                .update(cx, |state, cx| state.open_meeting(id.clone(), cx));
                            cx.stop_propagation();
                        }))
                        .child(kit::meeting_row_content(
                            &row,
                            kit::MeetingRowLayout::Flexible,
                            cx,
                        )),
                )
                .rounded(kit::RADIUS_CONTROL),
            ))
    }

    pub(super) fn render_identity_checks(
        &self,
        detail: &PersonDetail,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let checks = detail.identity_checks.as_ref();
        let ok_checks = checks.and_then(|result| result.as_ref().ok());
        let standalone_outliers: usize = ok_checks
            .map(|checks| {
                checks
                    .groups
                    .iter()
                    .map(|group| group.sample_outlier_indices.len())
                    .sum()
            })
            .unwrap_or(0);
        let has_actionable =
            ok_checks.is_some_and(|checks| !checks.alerts.is_empty() || standalone_outliers > 0);
        let kept_list = ok_checks
            .map(|checks| checks.kept.as_slice())
            .unwrap_or(&[]);
        let kept_samples = ok_checks
            .map(|checks| checks.kept_sample_outliers.as_slice())
            .unwrap_or(&[]);
        let kept_count = kept_list.len() + kept_samples.len();
        let message = match checks {
            _ if self.detail_loading => "Checking confirmed identifications…".into(),
            Some(Ok(checks)) if !checks.alerts.is_empty() && standalone_outliers > 0 => format!(
                "{} and {}",
                count(
                    checks.alerts.len() as u64,
                    "confirmed name",
                    "confirmed names",
                ),
                count(
                    standalone_outliers as u64,
                    "voice sample to check",
                    "voice samples to check",
                )
            ),
            Some(Ok(checks)) if !checks.alerts.is_empty() => count(
                checks.alerts.len() as u64,
                "confirmed name to check",
                "confirmed names to check",
            ),
            Some(Ok(_)) if standalone_outliers > 0 => count(
                standalone_outliers as u64,
                "voice sample to check",
                "voice samples to check",
            ),
            Some(Ok(checks)) if checks.compared > 0 => {
                "No mismatches found in the voices checked.".into()
            }
            Some(Ok(_)) => {
                "No confirmed identifications had enough speech and reference recordings to compare."
                    .into()
            }
            Some(Err(error)) => {
                failure_text("Couldn't check confirmed identifications.", error, "")
            }
            None => String::new(),
        };
        let can_mutate =
            !self.identity_busy() && !self.forgetting_selected() && !self.merge_blocks_selected();
        let person_id = detail.person.id.clone();
        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(heading("person-identification-heading", "Identifications"))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(
                        button(
                            "person-recheck-identifications",
                            "Recheck identifications",
                            !self.detail_loading,
                            cx,
                            |this: &mut Self, _, cx| this.load_detail(cx),
                        )
                        .outline(),
                    )
                    .when(has_actionable, |el| {
                        el.child(
                            button(
                                "person-open-identification-review",
                                "Open Review",
                                true,
                                cx,
                                |this: &mut Self, _, cx| {
                                    this.playback.stop(&this.state, cx);
                                    this.state.update(cx, |state, cx| state.open_review(cx));
                                },
                            )
                            .link(),
                        )
                    }),
            )
            .children((!message.is_empty()).then(|| {
                kit::status_line(
                    "person-identity-checks-status",
                    if self.detail_loading {
                        StatusKind::Pending
                    } else if checks.is_some_and(|checks| checks.is_err()) {
                        StatusKind::Failed
                    } else {
                        StatusKind::Info
                    },
                    message,
                    cx,
                )
            }))
            .children(
                ok_checks
                    .filter(|checks| checks.unreadable_meetings > 0)
                    .map(|checks| {
                        muted(
                            "person-identity-checks-incomplete",
                            count(
                                checks.unreadable_meetings as u64,
                                "meeting could not be checked",
                                "meetings could not be checked",
                            ),
                            cx,
                        )
                    }),
            )
            .when(kept_count > 0, |section| {
                let open = self.show_kept_checks;
                let toggle_label = if open {
                    format!("Hide kept identifications ({kept_count})")
                } else {
                    format!("Show kept identifications ({kept_count})")
                };
                let reopen_all_person = person_id.clone();
                section
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap_2()
                            .child(
                                kit::disclosure(
                                    "person-kept-identifications-toggle",
                                    toggle_label.clone(),
                                    open,
                                    cx,
                                    |this: &mut Self, _, cx| {
                                        this.playback.stop(&this.state, cx);
                                        this.show_kept_checks = !this.show_kept_checks;
                                        cx.notify();
                                    },
                                )
                                .accessibility_label(toggle_label),
                            )
                            .when(kept_count > 1, |row| {
                                row.child(
                                    button(
                                        "person-kept-identifications-reopen-all",
                                        "Reopen all",
                                        can_mutate,
                                        cx,
                                        move |this: &mut Self, _, cx| {
                                            this.reopen_kept_check(
                                                reopen_all_person.clone(),
                                                None,
                                                None,
                                                cx,
                                            );
                                        },
                                    )
                                    .ghost()
                                    .small(),
                                )
                            }),
                    )
                    .when(open, |section| {
                        let base_offset = kept_list.len();
                        section.child(
                            kit::as_inset(div(), cx)
                                .id("person-kept-identifications-list")
                                .w_full()
                                .border_1()
                                .border_color(cx.theme().border)
                                .role(Role::List)
                                .aria_label("Kept identifications")
                                .flex()
                                .flex_col()
                                .children(kept_list.iter().enumerate().map(|(ix, kept)| {
                                    self.kept_identification_row(ix, kept, can_mutate, cx)
                                }))
                                .children(kept_samples.iter().enumerate().map(|(ix, kept)| {
                                    self.kept_sample_row(base_offset + ix, kept, can_mutate, cx)
                                })),
                        )
                    })
            })
    }

    fn kept_identification_row(
        &self,
        ix: usize,
        kept: &ops::IdentityAlert,
        can_mutate: bool,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        use gpui::assets::IconName;
        let decision = &kept.decision;
        let meeting_title = kept.meeting_title.as_deref().unwrap_or("Untitled meeting");
        let speaker_label = crate::ui::format::voice_label(decision.speaker_id);
        let label = format!("{speaker_label} · {meeting_title}");
        let reason = crate::ui::format::identity_similarity_reason(
            kept.recordings_below_floor,
            kept.reference_recordings,
        );
        let closer_line = kept.closer_person.as_ref().map(|closer| {
            crate::ui::format::closer_person_reason(&closer.person_name, closer.score)
        });
        let play_clip = |suffix: &'static str, action_label: &'static str, clip: Clip| {
            let key: SharedString = format!(
                "kept-{}-{}-{}-{}",
                decision.meeting_id, decision.speaker_id, suffix, ix
            )
            .into();
            let status = self.playback.status_of(&key);
            let pending = status.is_some_and(|words| matches!(words, LOADING | PREPARING_CACHE));
            let playing = self.playback.is_playing(&key) || pending;
            let (btn_label, icon) = if playing {
                ("Stop", IconName::Square)
            } else {
                (action_label, IconName::Play)
            };
            let btn_id: SharedString = format!("person-kept-{suffix}-{ix}").into();
            let status_id: SharedString = format!("person-kept-{suffix}-status-{ix}").into();
            let aria = format!("{btn_label}: {label}");
            div()
                .flex()
                .items_center()
                .gap_1()
                .child(
                    button(
                        btn_id,
                        btn_label,
                        true,
                        cx,
                        move |this: &mut Self, _, cx| {
                            let state = this.state.clone();
                            this.playback.toggle(
                                key.clone(),
                                clip.clone(),
                                &state,
                                cx,
                                playback_of,
                            );
                        },
                    )
                    .icon(icon)
                    .ghost()
                    .small()
                    .accessibility_label(aria),
                )
                .children(status.map(|words| {
                    kit::status_line(
                        status_id,
                        if pending {
                            StatusKind::Pending
                        } else {
                            StatusKind::Failed
                        },
                        words.to_owned(),
                        cx,
                    )
                }))
        };
        let person_id = decision.person_id.clone();
        let meeting_id = decision.meeting_id.clone();
        let open_meeting_id = decision.meeting_id.clone();
        let speaker_id = decision.speaker_id;
        div()
            .id(("person-kept-row", ix))
            .role(Role::ListItem)
            .when(ix > 0, |row| {
                row.border_t_1().border_color(cx.theme().border)
            })
            .p(kit::SPACE_2)
            .flex()
            .flex_col()
            .gap_1()
            .child(text_line(
                ("person-kept-label", ix),
                Role::Label,
                label.clone(),
            ))
            .child(muted(("person-kept-reason", ix), reason, cx))
            .children(closer_line.map(|line| muted(("person-kept-closer", ix), line, cx)))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .children(
                        kept.occurrence_sample
                            .as_ref()
                            .and_then(|src| clip_of(&decision.person_id, src))
                            .map(|clip| play_clip("occurrence", "Play meeting voice", clip)),
                    )
                    .children(
                        clip_of(&decision.person_id, &kept.reference_sample)
                            .map(|clip| play_clip("reference", "Play comparison voice", clip)),
                    )
                    .child(
                        button(
                            ("person-kept-reopen", ix),
                            "Reopen check",
                            can_mutate,
                            cx,
                            move |this: &mut Self, _, cx| {
                                this.reopen_kept_check(
                                    person_id.clone(),
                                    Some(meeting_id.clone()),
                                    Some(speaker_id),
                                    cx,
                                );
                            },
                        )
                        .outline()
                        .small()
                        .accessibility_label(format!("Reopen check for {label}")),
                    )
                    .child(
                        button(
                            ("person-kept-meeting", ix),
                            "Open meeting",
                            true,
                            cx,
                            move |this: &mut Self, _, cx| {
                                this.playback.stop(&this.state, cx);
                                this.state.update(cx, |state, cx| {
                                    state.open_meeting(open_meeting_id.clone(), cx)
                                });
                            },
                        )
                        .link()
                        .small()
                        .accessibility_label(format!("Open meeting for {label}")),
                    ),
            )
    }

    fn kept_sample_row(
        &self,
        ix: usize,
        kept: &ops::SampleOutlier,
        can_mutate: bool,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        use gpui::assets::IconName;
        let label = crate::views::review::identity_checks::outlier_sample_label(kept);
        let reason = crate::ui::format::identity_similarity_reason(
            kept.recordings_below_floor,
            kept.reference_recordings,
        );
        let closer_line = kept.closer_person.as_ref().map(|closer| {
            crate::ui::format::closer_person_reason(&closer.person_name, closer.score)
        });
        let play_clip = |suffix: &'static str, action_label: &'static str, clip: Clip| {
            let key: SharedString = format!("kept-sample-{}-{suffix}-{ix}", kept.sample_id).into();
            let status = self.playback.status_of(&key);
            let pending = status.is_some_and(|words| matches!(words, LOADING | PREPARING_CACHE));
            let playing = self.playback.is_playing(&key) || pending;
            let (btn_label, icon) = if playing {
                ("Stop", IconName::Square)
            } else {
                (action_label, IconName::Play)
            };
            let btn_id: SharedString = format!("person-kept-sample-{suffix}-{ix}").into();
            let status_id: SharedString = format!("person-kept-sample-{suffix}-status-{ix}").into();
            let aria = format!("{btn_label}: {label}");
            div()
                .flex()
                .items_center()
                .gap_1()
                .child(
                    button(
                        btn_id,
                        btn_label,
                        true,
                        cx,
                        move |this: &mut Self, _, cx| {
                            let state = this.state.clone();
                            this.playback.toggle(
                                key.clone(),
                                clip.clone(),
                                &state,
                                cx,
                                playback_of,
                            );
                        },
                    )
                    .icon(icon)
                    .ghost()
                    .small()
                    .accessibility_label(aria),
                )
                .children(status.map(|words| {
                    kit::status_line(
                        status_id,
                        if pending {
                            StatusKind::Pending
                        } else {
                            StatusKind::Failed
                        },
                        words.to_owned(),
                        cx,
                    )
                }))
        };
        let person_id = kept.person_id.clone();
        let sample_id = kept.sample_id.clone();
        let open_meeting_id = kept.source.meeting_id.clone();
        div()
            .id(("person-kept-row", ix))
            .role(Role::ListItem)
            .when(ix > 0, |row| {
                row.border_t_1().border_color(cx.theme().border)
            })
            .p(kit::SPACE_2)
            .flex()
            .flex_col()
            .gap_1()
            .child(text_line(
                ("person-kept-label", ix),
                Role::Label,
                label.clone(),
            ))
            .child(muted(("person-kept-reason", ix), reason, cx))
            .children(closer_line.map(|line| muted(("person-kept-closer", ix), line, cx)))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .children(
                        clip_of(&kept.person_id, &kept.source)
                            .map(|clip| play_clip("sample", "Play sample", clip)),
                    )
                    .children(
                        clip_of(&kept.person_id, &kept.reference_sample)
                            .map(|clip| play_clip("reference", "Play comparison voice", clip)),
                    )
                    .child(
                        button(
                            ("person-kept-reopen", ix),
                            "Reopen check",
                            can_mutate,
                            cx,
                            move |this: &mut Self, _, cx| {
                                this.reopen_sample_outlier(
                                    person_id.clone(),
                                    sample_id.clone(),
                                    cx,
                                );
                            },
                        )
                        .outline()
                        .small()
                        .accessibility_label(format!("Reopen check: {label}")),
                    )
                    .children(open_meeting_id.map(|meeting_id| {
                        button(
                            ("person-kept-meeting", ix),
                            "Open meeting",
                            true,
                            cx,
                            move |this: &mut Self, _, cx| {
                                this.playback.stop(&this.state, cx);
                                this.state.update(cx, |state, cx| {
                                    state.open_meeting(meeting_id.clone(), cx)
                                });
                            },
                        )
                        .link()
                        .small()
                        .accessibility_label(format!("Open meeting for {label}"))
                    })),
            )
    }

    pub(super) fn recheck_panel(&self, cx: &Context<Self>) -> Option<impl IntoElement> {
        use crate::learning::{self, RecheckText};
        let request = self.forget_recheck.as_ref()?;
        let state = self.state.read(cx);
        let recheck = state.recheck();
        let current = recheck
            .status
            .as_ref()
            .filter(|status| status.job_id == request.job_id);
        let since = Some(request.generation);
        let failure = state
            .recheck_error()
            .map(|error| learning::recheck_failure(error, current.is_some()));
        let text = if let Some(status) = current {
            RecheckText {
                outcome: learning::recheck_outcome(status, request),
                lines: learning::recheck_lines(
                    status,
                    None,
                    since,
                    state
                        .jobs()
                        .active
                        .iter()
                        .find(|job| job.job_id == request.job_id.as_str())
                        .and_then(|job| job.message.as_deref()),
                ),
                links: learning::affected_links(recheck, since),
            }
        } else {
            RecheckText {
                lines: vec!["Checking other speakers…".into()],
                ..RecheckText::default()
            }
        };
        Some(learning::render_recheck(
            "people-recheck",
            text,
            failure,
            learning::recheck_phase(current, since),
            &self.state,
            |this, _, cx| {
                this.forget_recheck = None;
                cx.notify();
            },
            cx,
        ))
    }

    pub(super) fn record_voice_button(&self, id: &'static str, cx: &Context<Self>) -> Button {
        button(
            id,
            "Record your voice…",
            self.setup_deps.is_some(),
            cx,
            |this: &mut Self, _, cx| {
                if let Some(deps) = &this.setup_deps {
                    match crate::ui::show_setup_window(&this.state, deps, cx) {
                        Ok(()) => crate::ui::setup_window::request_step(
                            crate::views::setup::Step::Voice,
                            cx,
                        ),
                        Err(_) => {
                            this.message = Some("Couldn’t open voice setup. Try again.".into());
                            this.message_kind = StatusKind::Failed;
                            cx.notify();
                        }
                    }
                }
            },
        )
        .icon(gpui::assets::IconName::Mic)
        .outline()
    }

    pub(super) fn forget_section(&self, name: &str, cx: &Context<Self>) -> impl IntoElement {
        let notes = [
            (
                ForgetKind::Voice,
                "person-forget-voice",
                "person-forget-voice-note",
                "Forget voice",
                format!(
                    "Deletes {name}’s voice samples so BroScribe stops recognising them. Names in meetings stay."
                ),
                &self.forget_voice_focus,
            ),
            (
                ForgetKind::Person,
                "person-forget",
                "person-forget-person-note",
                "Forget person",
                format!(
                    "Deletes {name}, their notes and voice samples, and unnames their speakers."
                ),
                &self.forget_person_focus,
            ),
        ];
        kit::stack()
            .id("person-forget-section")
            .role(Role::Group)
            .aria_label("Forget")
            .gap_2()
            .child(heading("person-forget-heading", "Forget"))
            .children(
                notes
                    .into_iter()
                    .map(|(kind, id, note, label, words, focus)| {
                        kit::as_inset(kit::stack(), cx)
                            .w_full()
                            .p(kit::SPACE_3)
                            .gap(kit::SPACE_1)
                            .items_start()
                            .child(
                                button(
                                    id,
                                    label,
                                    !self.forgetting_selected() && !self.merge_blocks_selected(),
                                    cx,
                                    move |this: &mut Self, window, cx| {
                                        this.ask_forget(kind, window, cx);
                                    },
                                )
                                .track_focus(focus)
                                .danger()
                                .outline(),
                            )
                            .child(muted(note, words, cx))
                    }),
            )
    }

    pub(super) fn sample_row(
        &self,
        ix: usize,
        person_id: &PersonId,
        sample: &VoiceSample,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        use gpui::assets::IconName;
        let kind = match sample.kind {
            VoiceprintKind::Enrollment => "Your voice reading",
            VoiceprintKind::Confirmation => "Named by you",
            VoiceprintKind::LiveConfirmation => "Named while recording",
            VoiceprintKind::Hint => "From an import",
            VoiceprintKind::Auto => "Named automatically",
            VoiceprintKind::Captions => "Named from captions",
        };
        let title = sample.meeting_title.as_deref().unwrap_or(
            if sample.kind == VoiceprintKind::Enrollment {
                "Your voice reading"
            } else {
                "Untitled meeting"
            },
        );
        let weak = sample.strength == Strength::Weak;
        let mut facts = Vec::new();
        let mut spoken_facts = Vec::new();
        if title != kind {
            facts.push(kind.to_owned());
            spoken_facts.push(kind.to_owned());
        }
        if let Some(date) = &sample.meeting_date {
            facts.push(crate::ui::format::local_date(date));
            spoken_facts.push(crate::ui::format::spoken_local_date(date));
        }
        if let Some(clip) = &sample.clip {
            let duration = clip.end_s - clip.start_s;
            facts.push(length(duration));
            spoken_facts.push(spoken_length(duration));
        } else {
            facts.push("Audio no longer available".into());
            spoken_facts.push("Audio no longer available".into());
        }
        if weak {
            spoken_facts.push("Unconfirmed".into());
        }
        if sample.outlier.is_some() {
            spoken_facts.push("Sounds different".into());
        }
        let spoken = std::iter::once(title.to_owned())
            .chain(spoken_facts)
            .collect::<Vec<_>>()
            .join(", ");
        let outlier_detail = sample.outlier.as_ref().map(|outlier| {
            let mut line = crate::ui::format::identity_similarity_reason(
                outlier.recordings_below_floor,
                outlier.reference_recordings,
            );
            if let Some(closer) = &outlier.closer_person {
                line.push(' ');
                line.push_str(&crate::ui::format::closer_person_reason(
                    &closer.person_name,
                    closer.score,
                ));
            }
            line
        });
        let key: SharedString = format!("sample-{}", sample.id).into();
        let status = self.playback.status_of(&key);
        let pending = status.is_some_and(|words| matches!(words, LOADING | PREPARING_CACHE));
        let playing = self.playback.is_playing(&key) || pending;
        let play = sample.clip.clone().map(|clip| {
            let (label, icon) = if playing {
                ("Stop", IconName::Square)
            } else {
                ("Play", IconName::Play)
            };
            button(
                ("sample-play", ix),
                label,
                true,
                cx,
                move |this: &mut Self, _, cx| {
                    let state = this.state.clone();
                    this.playback
                        .toggle(key.clone(), clip.clone(), &state, cx, playback_of);
                },
            )
            .icon(icon)
            .ghost()
            .small()
            .accessibility_label(format!("{label} sample: {spoken}"))
            .debug_selector(move || format!("person-sample-play-{ix}"))
        });
        let can_mutate =
            !self.identity_busy() && !self.forgetting_selected() && !self.merge_blocks_selected();
        let keep_outlier = sample.outlier.as_ref().map(|outlier| {
            let decision = outlier.decision();
            button(
                ("sample-keep", ix),
                "Keep sample",
                can_mutate,
                cx,
                move |this: &mut Self, _, cx| {
                    this.keep_outlier_sample(decision.clone(), cx);
                },
            )
            .ghost()
            .small()
            .accessibility_label(format!("Keep sample: {spoken}"))
            .debug_selector(move || format!("person-sample-keep-{ix}"))
        });
        let remove = sample.removable.then(|| {
            let remove_person = person_id.clone();
            let remove_sample_id = sample.id.clone();
            button(
                ("sample-remove", ix),
                "Remove sample",
                can_mutate,
                cx,
                move |this: &mut Self, _, cx| {
                    this.remove_sample(remove_person.clone(), remove_sample_id.clone(), cx);
                },
            )
            .ghost()
            .small()
            .accessibility_label(format!("Remove sample: {spoken}"))
            .debug_selector(move || format!("person-sample-remove-{ix}"))
        });
        let title = if let Some(meeting) = &sample.meeting_id {
            let meeting = meeting.clone();
            button(
                ("sample-meeting", ix),
                title.to_owned(),
                true,
                cx,
                move |this: &mut Self, _, cx| {
                    this.state
                        .update(cx, |state, cx| state.open_meeting(meeting.clone(), cx));
                },
            )
            .link()
            .small()
            .into_any_element()
        } else {
            div()
                .truncate()
                .text_role(TextRole::Label)
                .child(title.to_owned())
                .into_any_element()
        };
        kit::list_row(("sample-row", ix), false, false, cx)
            .role(Role::ListItem)
            .aria_label(spoken)
            .items_start()
            .when(ix > 0, |row| {
                row.border_t_1().border_color(cx.theme().border)
            })
            .py_1()
            .when_some(sample.device.clone(), |row, device| {
                row.tooltip(kit::title_tooltip(device))
            })
            .children(play)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap_2()
                            .child(title)
                            .when(weak, |row| {
                                row.child(kit::badge(kit::BadgeTone::Outline, "Unconfirmed", cx))
                            })
                            .when(sample.outlier.is_some(), |row| {
                                row.child(kit::badge(
                                    kit::BadgeTone::Attention,
                                    "Sounds different",
                                    cx,
                                ))
                            }),
                    )
                    .child(muted(("sample-facts", ix), facts.join(" · "), cx))
                    .children(
                        outlier_detail.map(|line| muted(("sample-outlier-detail", ix), line, cx)),
                    )
                    .children(status.map(|words| {
                        if pending {
                            kit::status_line(
                                ("sample-status", ix),
                                StatusKind::Pending,
                                words.to_owned(),
                                cx,
                            )
                            .into_any_element()
                        } else {
                            let clip = sample.clip.clone();
                            let key: SharedString = format!("sample-{}", sample.id).into();
                            kit::retry_line_with_id(
                                ("sample-status", ix),
                                ("sample-retry", ix),
                                words.to_owned(),
                                cx,
                                move |this: &mut Self, _, cx| {
                                    if let Some(clip) = &clip {
                                        this.playback.play(
                                            key.clone(),
                                            clip.clone(),
                                            &this.state,
                                            cx,
                                            playback_of,
                                        );
                                    }
                                },
                            )
                            .into_any_element()
                        }
                    })),
            )
            .children(keep_outlier)
            .children(remove)
    }

    pub(super) fn directory_popover(&self, name: &str, cx: &Context<Self>) -> impl IntoElement {
        let person_name = name.to_owned();
        let name = name.to_owned();
        let view = cx.weak_entity();
        Popover::new("person-directory-popover")
            .anchor(gpui::Anchor::TopLeft)
            .trigger(
                Button::new("person-directory")
                    .label("Find in directory…")
                    .ghost()
                    .small()
                    .track_focus(&self.directory_focus)
                    .debug_selector(|| "person-directory".to_owned()),
            )
            .open(self.directory.open)
            .when(
                !self.directory.searching
                    && !self.directory.busy()
                    && self
                        .photo_accounts
                        .choices
                        .iter()
                        .any(|choice| choice.available),
                |popover| popover.track_focus(&self.directory_input.focus_handle(cx)),
            )
            .on_open_change(cx.listener(move |this, open, window, cx| {
                this.directory.open = *open;
                if *open {
                    this.directory_input.update(cx, |input, cx| {
                        input.set_value(person_name.clone(), window, cx);
                    });
                    this.load_photo_accounts(cx);
                } else {
                    this.directory_focus.focus(window, cx);
                }
                cx.notify();
            }))
            .content(kit::layered(
                "person-directory-layer",
                "Find in directory",
                move |_, _, cx| {
                    view.update(cx, |this, cx| {
                        this.render_directory(&name, cx).into_any_element()
                    })
                    .unwrap_or_else(|_| div().into_any_element())
                },
            ))
    }

    /// Directory calls remain bound to the person and the signed-in account.
    pub(super) fn render_directory(&self, name: &str, cx: &Context<Self>) -> impl IntoElement {
        let dir = &self.directory;
        let accounts = &self.photo_accounts;
        let enabled = !dir.searching && !dir.busy();
        let options = accounts
            .choices
            .iter()
            .map(|choice| {
                let label = if choice.available {
                    choice.label.clone()
                } else {
                    format!("{} (unavailable)", choice.label)
                };
                let mut item =
                    crate::ui::select::OptionItem::new(choice.source.selection_key(), label);
                item.disabled = !choice.available;
                item
            })
            .collect();
        let selected = accounts
            .selected
            .as_ref()
            .map(|choice| choice.source.selection_key())
            .unwrap_or_default();
        let has_choice = !selected.is_empty();
        let picker = crate::ui::select::Picker::new(
            "person-photo-account",
            "Photo from",
            options,
            selected,
            cx,
            |this: &mut Self, value, _, cx| {
                if value.is_empty() {
                    this.photo_accounts.selected = None;
                    cx.notify();
                } else if let Some(index) = this
                    .photo_accounts
                    .choices
                    .iter()
                    .position(|choice| choice.source.selection_key() == value)
                {
                    this.choose_photo_account(index, cx);
                }
            },
        )
        .clearable("Choose an account")
        .disabled(accounts.loading || dir.busy());
        let no_accounts = !accounts.loading
            && accounts.error.is_none()
            && !accounts.choices.iter().any(|choice| choice.available);
        kit::scroll_y("person-directory-content")
            .role(Role::Group)
            .aria_label("Work directory")
            .w(gpui::rems(25.))
            .max_h(gpui::rems(27.5))
            .flex()
            .flex_col()
            .gap_2()
            .p_2()
            .child(heading("person-directory-heading", "Work directory"))
            .when(no_accounts, |section| {
                section
                    .child(text_line(
                        "person-directory-none",
                        Role::Label,
                        "Connect a Microsoft 365 or Google account to search your work directory.",
                    ))
                    .child(
                        button(
                            "person-directory-integrations",
                            "Connect an account…",
                            true,
                            cx,
                            |this: &mut Self, _, cx| {
                                this.state.update(cx, |_, cx| {
                                    cx.emit(crate::state::AppEvent::OpenSettings(Some(
                                        crate::state::SettingsPage::Calendars,
                                    )))
                                });
                            },
                        )
                        .link(),
                    )
            })
            .when(!no_accounts, |section| {
                section.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div().flex_1().min_w_0().child(
                                Input::new(&self.directory_input)
                                    .aria_label("Search the directory")
                                    .disabled(!enabled),
                            ),
                        )
                        .child(
                            button(
                                "person-directory-search",
                                if dir.searching {
                                    "Searching…"
                                } else {
                                    "Search"
                                },
                                enabled,
                                cx,
                                |this: &mut Self, _, cx| this.search_directory(cx),
                            )
                            .small(),
                        ),
                )
            })
            .children(
                dir.search
                    .as_ref()
                    .map(|search| self.directory_results(search, name, cx)),
            )
            .children(dir.message.as_ref().map(|message| {
                kit::status_line(
                    "person-directory-status",
                    StatusKind::Info,
                    message.clone(),
                    cx,
                )
            }))
            .children(accounts.error.as_ref().map(|error| {
                kit::status_line("photo-account-error", StatusKind::Failed, error.clone(), cx)
            }))
            .child(text_line("person-photo-label", Role::Label, "Photo from"))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().min_w_0().flex_1().child(picker))
                    .child(
                        button(
                            "person-photo-accounts",
                            "Refresh",
                            !accounts.loading && !dir.busy(),
                            cx,
                            |this: &mut Self, _, cx| this.load_photo_accounts(cx),
                        )
                        .icon(gpui::assets::IconName::RefreshCw)
                        .ghost()
                        .small(),
                    ),
            )
            .child(
                button(
                    "person-photo",
                    if dir.photo_busy {
                        "Getting photo…"
                    } else {
                        "Get photo"
                    },
                    has_choice && enabled && !accounts.loading,
                    cx,
                    |this: &mut Self, _, cx| this.request_photo(cx),
                )
                .tooltip(format!("Directory photo for {name}"))
                .debug_selector(|| "person-photo".to_owned())
                .outline(),
            )
            .when(!has_choice, |section| {
                section.child(muted("person-photo-reason", "Choose an account first", cx))
            })
    }

    pub(super) fn directory_results(
        &self,
        search: &DirectorySearch,
        name: &str,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        div()
            .id("person-directory-results")
            .role(Role::List)
            .aria_label("Directory results")
            .flex()
            .flex_col()
            .gap_1()
            .children(search.results.iter().enumerate().map(|(ix, found)| {
                let who = found
                    .name
                    .as_deref()
                    .or(found.email.as_deref())
                    .unwrap_or("Unnamed");
                let source = found.source.as_ref().map_or(PhotoSource::Google, |source| {
                    PhotoSource::Microsoft(source.account.clone())
                });
                let origin = self
                    .photo_accounts
                    .choices
                    .iter()
                    .find(|choice| choice.source == source)
                    .map_or_else(
                        || {
                            match found.integration {
                                IntegrationId::MicrosoftGraph => "Microsoft",
                                IntegrationId::Google => "Google",
                                IntegrationId::SystemCalendar => "System Calendar",
                            }
                            .to_owned()
                        },
                        |choice| choice.label.clone(),
                    );
                let text = match &found.email {
                    Some(email) if found.name.is_some() => format!("{who} · {email} · {origin}"),
                    _ => format!("{who} · {origin}"),
                };
                div()
                    .id(("person-directory-result", ix))
                    .role(Role::ListItem)
                    .aria_label(text.clone())
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().flex_1().text_role(TextRole::Body).child(text))
                    .map(|row| match &found.email {
                        Some(email) => row.child(
                            button(
                                ("person-directory-link", ix),
                                if self.directory.linking == Some(ix) {
                                    "Adding…"
                                } else {
                                    "Add email"
                                },
                                !self.directory.busy(),
                                cx,
                                move |this: &mut Self, _, cx| this.link_directory_match(ix, cx),
                            )
                            .outline()
                            .small()
                            .tooltip(format!("Add {email} to {name} and get their photo")),
                        ),
                        None => row.child(muted(("person-directory-no-email", ix), "No email", cx)),
                    })
            }))
            .when(
                search.results.is_empty() && search.errors.is_empty(),
                |rows| {
                    rows.child(text_line(
                        "person-directory-no-results",
                        Role::Label,
                        "No directory matches.",
                    ))
                },
            )
            .children(search.errors.iter().enumerate().map(|(ix, error)| {
                kit::status_line(
                    ("person-directory-error", ix),
                    StatusKind::Failed,
                    error.clone(),
                    cx,
                )
            }))
    }

    pub(super) fn render_editor(&self, cx: &Context<Self>) -> impl IntoElement {
        let Some(editor) = &self.editor else {
            return div().into_any_element();
        };
        let enabled = !editor.saving && self.pending_selection.is_none();
        let actions = kit::confirm_actions(
            button(
                "person-cancel-edit",
                "Cancel",
                enabled,
                cx,
                |this: &mut Self, window, cx| this.cancel_edit(window, cx),
            )
            .outline(),
            button(
                "person-save",
                if editor.saving { "Saving…" } else { "Save" },
                enabled,
                cx,
                |this: &mut Self, _, cx| this.save_edit(cx),
            )
            .map(|button| kit::primary(button, !enabled, cx)),
            cx,
        );
        div()
            .id("person-editor")
            .debug_selector(|| "person-editor".into())
            .role(Role::Form)
            .aria_label(if editor.baseline.is_some() {
                "Edit person"
            } else {
                "Add person"
            })
            .key_context("PersonEditor")
            .w(kit::FORM_WIDTH)
            .max_w_full()
            .flex()
            .flex_col()
            .gap_2()
            .on_action(cx.listener(|this, _: &SavePerson, _, cx| {
                this.save_edit(cx);
                cx.stop_propagation();
            }))
            .on_action(cx.listener(|this, _: &CancelPersonEdit, window, cx| {
                this.dismiss_editor(window, cx);
            }))
            .on_action(
                cx.listener(|this, _: &gpui::base::actions::Cancel, window, cx| {
                    this.dismiss_editor(window, cx);
                }),
            )
            .child(kit::field(
                "person-name-label",
                "Name",
                None,
                |label| {
                    Input::new(&editor.name)
                        .aria_label(label)
                        .disabled(!enabled)
                },
                cx,
            ))
            .children(editor.name_error.as_ref().map(|message| {
                kit::status_line("person-name-error", StatusKind::Failed, message.clone(), cx)
            }))
            .when(editor.baseline.is_some(), |form| {
                form.child(kit::field(
                    "person-aliases-label",
                    "Other names",
                    Some(("person-aliases-help".into(), "Separate with commas".into())),
                    |label| {
                        Input::new(&editor.aliases)
                            .aria_label(label)
                            .disabled(!enabled)
                    },
                    cx,
                ))
            })
            .child(kit::field(
                "person-emails-label",
                "Emails",
                Some(("person-emails-help".into(), "Separate with commas".into())),
                |label| {
                    Input::new(&editor.emails)
                        .aria_label(label)
                        .disabled(!enabled)
                },
                cx,
            ))
            .child(kit::field(
                "person-notes-label",
                "Notes",
                None,
                |label| {
                    Textarea::new(&editor.notes)
                        .h(gpui::rems(7.5))
                        .aria_label(label)
                        .disabled(!enabled)
                },
                cx,
            ))
            .children(external_change_notice(&editor.external).map(|notice| {
                kit::status_line("person-edit-external", StatusKind::Attention, notice, cx)
            }))
            .child(kit::focus_target(actions))
            .when(editor.saving, |form| {
                form.child(kit::status_line(
                    "person-save-status",
                    StatusKind::Pending,
                    format!("Saving {}…", editor.name.read(cx).value().trim()),
                    cx,
                ))
            })
            .children(editor.error.as_ref().map(|message| {
                kit::status_line("person-edit-error", StatusKind::Failed, message.clone(), cx)
            }))
            .when(self.pending_selection.is_some(), |form| {
                let words = editor.baseline.as_ref().map_or_else(
                    || "Discard the new person?".to_owned(),
                    |baseline| {
                        format!(
                            "Discard your changes to {}?",
                            display_name(&baseline.person)
                        )
                    },
                );
                let fields = field_list(&editor.dirty_fields(cx));
                form.child(kit::focus_context(
                    div()
                        .id("person-discard")
                        .debug_selector(|| "person-discard".into())
                        .role(Role::AlertDialog)
                        .aria_label(words.clone())
                        .child(
                            kit::confirm_box(kit::ConfirmTone::Warning, cx)
                                .child(heading("person-discard-heading", words))
                                .child(text_line(
                                    "person-discard-fields",
                                    Role::Label,
                                    format!("Your edits to {fields} aren’t saved."),
                                ))
                                .child(kit::focus_target(kit::confirm_actions(
                                    button(
                                        "person-keep-editing",
                                        "Keep editing",
                                        true,
                                        cx,
                                        |this: &mut Self, window, cx| {
                                            this.resolve_selection(false, window, cx)
                                        },
                                    )
                                    .key_context("PersonDiscard")
                                    .on_action(cx.listener(
                                        |this, _: &KeepEditingPerson, window, cx| {
                                            this.resolve_selection(false, window, cx);
                                            cx.stop_propagation();
                                        },
                                    ))
                                    .track_focus(&self.discard_focus)
                                    .map(|button| kit::primary(button, false, cx)),
                                    button(
                                        "person-discard-changes",
                                        "Discard changes",
                                        true,
                                        cx,
                                        |this: &mut Self, window, cx| {
                                            this.resolve_selection(true, window, cx)
                                        },
                                    )
                                    .outline(),
                                    cx,
                                ))),
                        ),
                ))
            })
            .into_any_element()
    }
}

impl Render for PeopleView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.detail_loading
            && let Some(action) = self.list_action_on_load.take()
            && let Some(id) = self.detail.as_ref().map(|detail| detail.person.id.clone())
        {
            let view = cx.weak_entity();
            window.defer(cx, move |window, cx| {
                let _ = view.update(cx, |view, cx| {
                    if view.selected.as_ref() == Some(&id) {
                        view.apply_list_action(action, window, cx);
                    }
                });
            });
        }
        let theme = cx.theme();
        let page = div()
            .id("people")
            .role(Role::Main)
            .aria_label("People")
            .size_full()
            .flex()
            .text_color(theme.foreground);
        if self.people.is_empty()
            && !self.adding_person()
            && !self.list_loading
            && self.list_error.is_none()
            && self.selected.is_none()
            && self.detail.is_none()
        {
            if self.contacts_tip.is_none() {
                self.contacts_tip = Some(crate::ui::once::claim(
                    &self.state.read(cx).paths().data_dir,
                    "setup-contacts-tip",
                ));
            }
            return page.flex_col().p_4().track_focus(&self.focus_handle.clone().tab_index(0).tab_stop(true))
                .when(!self.embedded, |el| el.child(title("people-title", "People")))
                .child(kit::empty_state(
                    "people-empty-title", "No people yet",
                    crate::ui::text_line("people-list-empty", Role::Label,
                        "People appear when you name a speaker or import a meeting with participants."),
                    true, None, None, cx,
                ))
                .child(self.add_button(cx))
                .child(self.contacts_import_control(true, cx))
                .children(self.message_status(cx))
                .when(self.record_after_forget, |page| page.child(self.record_voice_button("person-record-after-forget", cx)))
                .children(self.recheck_panel(cx));
        }
        let layout = crate::ui::PaneLayout::for_window(window);
        let pane = page
            .gap(kit::SPACE_4)
            .p(if layout == crate::ui::PaneLayout::Single {
                kit::SPACE_4
            } else {
                kit::DESK_PADDING
            });
        if self.embedded && layout == crate::ui::PaneLayout::Single {
            if self.detail_is_visible(layout) {
                pane.child(self.render_detail(window, cx))
            } else {
                pane.child(self.render_list(window, cx))
            }
        } else {
            pane.child(self.render_list(window, cx))
                .child(self.render_detail(window, cx))
        }
    }
}
