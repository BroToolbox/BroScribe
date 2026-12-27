use super::*;
use crate::i18n::PluralKey;
use crate::ui::Spoken as _;
use crate::ui::format::{due_in, length_in};
use crate::ui::kit::{InSet as _, SetSize as _};
use gpui::Div;

const PERSON_WIDTH: gpui::Rems = gpui::rems(45.);

fn person_card(id: &'static str, cx: &App) -> gpui::Stateful<Div> {
    kit::card(id, cx).w_full().max_w(PERSON_WIDTH).flex_none()
}

fn column(weight: f32) -> Div {
    div().flex_basis(gpui::px(0.)).flex_grow(weight).min_w_0()
}

impl PeopleView {
    pub(super) fn contacts_import_control(
        &self,
        empty: bool,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let note = i18n::t(Key::PeopleListImportHint, cx);
        let action = Button::new("people-import-contacts")
            .label(i18n::t(Key::PeopleListImport, cx))
            .small()
            .ghost()
            .tooltip(note)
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
        if empty && self.contacts_tip == Some(true) {
            kit::banner(
                "people-import-contacts-note",
                kit::StatusKind::Pending,
                Role::Note,
                note,
                cx,
            )
            .child(
                actions().child(action).child(
                    Button::new("people-import-contacts-dismiss")
                        .label(i18n::t(Key::CommonDismiss, cx))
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
                        .child(action)
                        .when(!empty, |row| row.child(self.add_button(cx))),
                )
                .when(empty, |controls| {
                    controls.child(muted("people-import-contacts-note", note, cx))
                })
        }
    }

    fn contacts_result(&self, result: &ContactImport, cx: &Context<Self>) -> impl IntoElement {
        let kind = match result {
            ContactImport::Imported { .. } => StatusKind::Done,
            ContactImport::InvalidName | ContactImport::Failed(_) => StatusKind::Failed,
        };
        kit::status_line("people-import-contacts-result", kind, result.text(cx), cx).w_full()
    }

    pub(super) fn add_button(&self, cx: &Context<Self>) -> Button {
        button(
            "people-add",
            i18n::t(Key::PeopleListTitle, cx),
            self.editor.is_none(),
            cx,
            Self::start_add,
        )
        .small()
        .outline()
        .icon(gpui::assets::IconName::UserPlus)
        .accessibility_label(i18n::t(Key::PeopleListTitle, cx))
        .tooltip(i18n::t(Key::PeopleListTitle, cx))
        .track_focus(&self.add_focus)
        .debug_selector(|| "people-add".into())
    }

    fn message_status(&self, cx: &Context<Self>) -> Option<gpui::Stateful<Div>> {
        self.message.as_ref().map(|message| {
            kit::status_line("people-message", self.message_kind, message.text(cx), cx)
                .debug_selector(|| "people-message".into())
                .when_some(
                    message.copy_details().map(str::to_owned),
                    |status, details| {
                        status
                            .w_full()
                            .child(crate::views::removal_result::copy_details(
                                "people-forget-copy",
                                details,
                                cx,
                            ))
                    },
                )
        })
    }

    fn voices_status(&self, cx: &App) -> Option<(StatusKind, String)> {
        if self.voice_check.is_some() {
            let words = i18n::t(Key::PeopleStateCheckingVoices, cx);
            return Some((StatusKind::Pending, words.into()));
        }
        Some(sections::voices_checked(self.saved_voices.as_ref()?, cx))
    }

    pub(super) fn render_list(&self, window: &Window, cx: &Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        // At Large text sizes and on small windows, let each record use
        // a second line for company and role instead of losing columns.
        let compact = window.viewport_size().width / window.rem_size() < 58.;
        let query = self.search.read(cx).value();
        let list = div()
            .id("people-list")
            .debug_selector(|| "people-list-viewport".into())
            .role(Role::ListBox)
            .aria_label(i18n::t(Key::NavPeople, cx))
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
                    cx.processor(move |this, ix: usize, window, cx| {
                        let id = this.people[this.visible_rows[ix]].summary.id.clone();
                        this.ensure_photo_loaded(&id, cx);
                        this.person_row(
                            ix,
                            &this.people[this.visible_rows[ix]],
                            this.focus_handle.contains_focused(window, cx),
                            compact,
                            cx,
                        )
                        .into_any_element()
                    }),
                )
                .size_full()
                .pr(kit::LIST_SCROLLBAR_GUTTER),
            )
            .child(kit::vertical_scrollbar(&self.list_scroll));
        let columns = div()
            .id("people-columns")
            .flex()
            .flex_none()
            .items_center()
            .bg(theme.muted)
            .border_y_1()
            .border_color(theme.border)
            .px(kit::SPACE_4)
            .pr(kit::SPACE_4.to_pixels(window.rem_size()) + kit::LIST_SCROLLBAR_GUTTER)
            .py(kit::SPACE_2)
            .gap(kit::SPACE_3)
            .text_role(TextRole::Caption)
            .text_color(theme.muted_foreground)
            .child(
                column(1.45).child(
                    div()
                        .pl(gpui::rems(2.5))
                        .child(i18n::t(Key::PeopleEditName, cx)),
                ),
            )
            .child(column(1.).child(i18n::t(Key::PeopleEditCompany, cx)))
            .child(column(1.).child(i18n::t(Key::PeopleEditRole, cx)))
            .child(column(0.9).child(i18n::t(Key::PeopleSectionVoice, cx)))
            .child(
                column(0.65)
                    .text_right()
                    .child(i18n::t(Key::PeopleListAsSpeaker, cx)),
            )
            .child(div().w(kit::SPACE_4).flex_none());

        kit::desk_card("people-list-pane", cx)
            .debug_selector(|| "people-list-pane".into())
            .size_full()
            .overflow_hidden()
            .child(
                div()
                    .flex()
                    .flex_none()
                    .flex_wrap()
                    .items_center()
                    .gap(kit::SPACE_3)
                    .px(kit::SPACE_4)
                    .py(kit::SPACE_3)
                    .child(
                        div()
                            .flex()
                            .flex_none()
                            .items_baseline()
                            .gap(kit::SPACE_2)
                            .child(
                                crate::ui::subheading(
                                    "people-list-heading",
                                    i18n::t(Key::NavPeople, cx),
                                )
                                .aria_level(if self.embedded { 2 } else { 1 })
                                .text_role(TextRole::Subheading)
                                .debug_selector(|| "people-list-heading".into()),
                            )
                            .child(
                                text_line(
                                    "people-count",
                                    Role::Status,
                                    i18n::plural(
                                        PluralKey::PeopleListPeople,
                                        self.visible_rows.len() as u64,
                                        cx,
                                    ),
                                )
                                .text_role(TextRole::Caption)
                                .text_color(theme.muted_foreground)
                                .debug_selector(|| "people-count".into()),
                            ),
                    )
                    .child(div().flex_1().min_w_0())
                    .child(
                        div()
                            .w(gpui::rems(15.))
                            .id("people-query")
                            .tooltip(kit::title_tooltip(i18n::t(Key::PeopleListHint, cx)))
                            .max_w_full()
                            .child(
                                Input::new(&self.search)
                                    .prefix(gpui::component::Icon::new(
                                        gpui::assets::IconName::Search,
                                    ))
                                    .cleanable(true)
                                    .aria_label(i18n::t(Key::PeopleListQuery, cx)),
                            ),
                    )
                    .child({
                        let label = if self.voice_check.is_some() {
                            Key::PeopleListStopCheck
                        } else {
                            Key::PeopleListCheckVoices
                        };
                        Button::new("people-check-voices")
                            .label(i18n::t(label, cx))
                            .small()
                            .ghost()
                            .tooltip(i18n::t(Key::PeopleListCheckVoicesHint, cx))
                            .tab_stop(true)
                            .on_click(cx.listener(|this, _, _, cx| {
                                // Taking a running check stops it.
                                if this.voice_check.take().is_none() {
                                    this.check_saved_voices(None, cx);
                                }
                                cx.notify();
                            }))
                    })
                    .child(self.contacts_import_control(false, cx)),
            )
            .child(
                kit::stack()
                    .px(kit::SPACE_4)
                    .gap(kit::SPACE_2)
                    .when_some(self.import_contacts_result.as_ref(), |pane, result| {
                        pane.child(self.contacts_result(result, cx))
                    })
                    .children(self.message_status(cx).map(|status| status.w_full()))
                    .children(self.voices_status(cx).map(|(kind, words)| {
                        kit::status_line("people-voices-checked", kind, words, cx).w_full()
                    }))
                    .when(self.record_after_forget, |pane| {
                        pane.child(self.record_voice_button("person-record-after-forget", cx))
                    })
                    .children(self.recheck_panel(cx))
                    .when_some(self.list_error.as_ref(), |pane, error| {
                        pane.child(kit::retry_line_with_id(
                            "people-list-error",
                            "people-list-retry",
                            localized_load_failure(error, cx),
                            cx,
                            |this, _, cx| this.reload(cx),
                        ))
                    })
                    .when(self.incomplete, |pane| {
                        pane.child(
                            kit::status_line(
                                "people-incomplete",
                                StatusKind::Attention,
                                i18n::t(Key::PeopleListIncomplete, cx),
                                cx,
                            )
                            .w_full(),
                        )
                    })
                    .when(self.people.is_empty() && self.list_loading, |pane| {
                        pane.child(
                            kit::status_line(
                                "people-list-loading",
                                StatusKind::Pending,
                                i18n::t(Key::PeopleListLoading, cx),
                                cx,
                            )
                            .w_full(),
                        )
                    })
                    // A gap below the last message, and nothing without one.
                    .child(div()),
            )
            .when(!compact, |pane| pane.child(columns))
            .when(
                !query.trim().is_empty() && self.visible_rows.is_empty() && !self.people.is_empty(),
                |pane| {
                    pane.child(
                        text_line(
                            "people-none",
                            Role::Status,
                            i18n::fmt(Key::PeopleListNone, &[("query", query.trim())], cx),
                        )
                        .px(kit::SPACE_4)
                        .py(kit::SPACE_3),
                    )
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
        let name = contact_name(&person.name, person.is_self, &person.id, cx);
        let email = person
            .emails
            .first()
            .map_or_else(|| i18n::t(Key::PeopleSectionNoEmail, cx), String::as_str);
        let meetings = i18n::plural(PluralKey::PeopleListMeetings, person.meetings.into(), cx);
        let found = self.saved_voices.iter().flatten().flat_map(|v| &v.samples);
        let found = found.filter(|s| s.person_id == person.id);
        let count = |of: fn(&ops::SavedVoice) -> bool| found.clone().filter(|s| of(s)).count();
        let checked = [
            (PluralKey::PeopleListVoicesToCheck, count(sections::is_open)),
            (
                PluralKey::PeopleListVoicesUnchecked,
                count(sections::is_unchecked),
            ),
        ];
        let checked = checked.into_iter().filter(|&(_, n)| n > 0);
        let checked: Vec<_> = checked
            .map(|(key, n)| i18n::plural(key, n as u64, cx))
            .collect();
        let samples = if !checked.is_empty() {
            checked.join(", ")
        } else if row.enrolled {
            i18n::t(Key::PeopleSectionEnrollment, cx).to_owned()
        } else if row.voice_samples == 0 {
            i18n::t(Key::PeopleListNoVoice, cx).to_owned()
        } else {
            i18n::plural(PluralKey::ForgetSamples, row.voice_samples as u64, cx)
        };
        let mut facts = vec![name.as_str()];
        if person.is_self {
            facts.push(i18n::t(Key::PeopleListYou, cx));
        }
        facts.push(email);
        let employment: Vec<_> = [person.company.as_deref(), person.role.as_deref()]
            .into_iter()
            .flatten()
            .collect();
        facts.extend_from_slice(&employment);
        let named = if person.meetings == 0 {
            i18n::t(Key::PeopleListNoMeetings, cx).to_owned()
        } else {
            i18n::fmt(Key::PeopleListNamedIn, &[("meetings", &meetings)], cx)
        };
        facts.push(&named);
        facts.push(&samples);
        let label = facts.join(", ");
        let id = person.id.clone();
        let menu_id = id.clone();
        let metadata = kit::row_metadata_colour(selected, cx);
        let voice = div()
            .text_role(TextRole::Caption)
            .text_color(if row.voice_samples == 0 && !selected {
                cx.theme().warning
            } else {
                metadata
            })
            .child(samples);
        let total = div()
            .text_role(TextRole::Caption)
            .text_color(metadata)
            .child(if compact { named } else { meetings });
        let contact = div()
            .flex()
            .items_center()
            .gap(kit::SPACE_3)
            .child(kit::contact_avatar(
                &name,
                person.is_self,
                kit::AvatarSize::Md,
                self.photos.get(&person.id),
                cx,
            ))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(kit::SPACE_2)
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_role(TextRole::Label)
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .child(name),
                            )
                            .when(person.is_self, |row| {
                                row.child(kit::badge(
                                    kit::BadgeTone::Neutral,
                                    i18n::t(Key::PeopleListYou, cx),
                                    cx,
                                ))
                            }),
                    )
                    .child(
                        div()
                            .truncate()
                            .text_role(TextRole::Caption)
                            .text_color(metadata)
                            .child(email.to_owned()),
                    ),
            );
        let cells = if compact {
            div()
                .min_w_0()
                .flex_1()
                .flex()
                .flex_col()
                .gap(kit::SPACE_1)
                .child(contact)
                .when(!employment.is_empty(), |cells| {
                    cells.child(
                        div()
                            .pl(gpui::rems(2.5))
                            .truncate()
                            .text_role(TextRole::Label)
                            .child(employment.join(" · ")),
                    )
                })
                .child(
                    div()
                        .pl(gpui::rems(2.5))
                        .flex()
                        .items_center()
                        .flex_wrap()
                        .gap(kit::SPACE_3)
                        .child(voice)
                        .child(total),
                )
        } else {
            div()
                .min_w_0()
                .flex_1()
                .flex()
                .items_center()
                .gap(kit::SPACE_3)
                .child(column(1.45).child(contact))
                .child(
                    column(1.)
                        .truncate()
                        .text_role(TextRole::Label)
                        .child(person.company.clone().unwrap_or_default()),
                )
                .child(
                    column(1.)
                        .truncate()
                        .text_role(TextRole::Label)
                        .text_color(metadata)
                        .child(person.role.clone().unwrap_or_default()),
                )
                .child(column(0.9).child(voice))
                .child(column(0.65).text_right().child(total))
        };
        kit::selected_row(div().id(("person-row", ix)), selected, focused, cx)
            .debug_selector(move || format!("people-row-{ix}"))
            .w_full()
            .flex()
            .flex_shrink_0()
            .items_center()
            .gap(kit::SPACE_3)
            .min_h(gpui::rems(3.25))
            .px(kit::SPACE_4)
            .py(kit::SPACE_2)
            .border_b_1()
            .border_color(cx.theme().border)
            .role(Role::ListBoxOption)
            .aria_label(label.clone())
            .in_set(ix, self.visible_rows.len())
            .when(selected && focused, |row| row.aria_active_descendant())
            .tooltip(kit::title_tooltip(label))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.request_selection(id.clone(), true, window, cx);
            }))
            .child(cells)
            .child(
                gpui::component::Icon::new(gpui::assets::IconName::ChevronRight)
                    .small()
                    .text_color(metadata),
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
        let (name, is_self, email, company, role) = if let Some(detail) = detail {
            let p = &detail.person;
            (&p.name, p.is_self, p.emails.first(), &p.company, &p.role)
        } else {
            let p = summary?;
            (&p.name, p.is_self, p.emails.first(), &p.company, &p.role)
        };
        let name = contact_name(name, is_self, id, cx);
        let work = [role.as_deref(), company.as_deref()]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" · ");
        let mut facts = vec![
            email
                .cloned()
                .unwrap_or_else(|| i18n::t(Key::PeopleSectionNoEmail, cx).into()),
        ];
        if let Some(detail) = detail {
            facts.push(i18n::plural(
                PluralKey::PeopleListMeetings,
                detail.meetings.len() as u64,
                cx,
            ));
        }
        if let Some(summary) = summary {
            let time = length_in(i18n::locale(cx), summary.talk_s);
            facts.push(i18n::fmt(Key::PeopleListSpeech, &[("time", &time)], cx));
        }
        Some(
            div()
                .debug_selector(|| "person-profile-header".into())
                .max_w(PERSON_WIDTH)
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
                        .child(kit::contact_avatar(
                            &name,
                            is_self,
                            kit::AvatarSize::Lg,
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
                                                i18n::t(Key::PeopleListYou, cx),
                                                cx,
                                            ))
                                        }),
                                )
                                .child(div().when(!work.is_empty(), |el| {
                                    el.text_role(TextRole::Label).child(work)
                                }))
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
                                i18n::t(Key::PeopleListEdit, cx),
                                detail.is_some()
                                    && self.editor.is_none()
                                    && !self.forgetting_selected(),
                                cx,
                                |this: &mut Self, window, cx| this.start_edit(window, cx),
                            )
                            .track_focus(&self.edit_focus)
                            .icon(gpui::assets::IconName::Pencil)
                            .outline()
                            .accessibility_label(i18n::fmt(
                                Key::PeopleListEditName,
                                &[("name", &name)],
                                cx,
                            )),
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
            i18n::t(Key::PeopleListMore, cx),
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
            i18n::t(Key::PeopleListOptions, cx),
            || {
                if let Some((picker, _)) = &self.merge_picker {
                    return picker.clone().into_any_element();
                }
                kit::stack()
                    .w_full()
                    .child(
                        kit::text_action(
                            "person-merge",
                            i18n::t(Key::PeopleListMerge, cx),
                            cx,
                            Self::begin_profile_merge,
                        )
                        .track_focus(&self.more_action_focus),
                    )
                    .child(
                        kit::text_action(
                            "person-more-import",
                            i18n::t(Key::PeopleListImport, cx),
                            cx,
                            |this: &mut Self, window, cx| {
                                this.more.dismiss(window, cx);
                                this.import_contacts(cx);
                            },
                        )
                        .disabled(self.importing_contacts)
                        .tooltip(i18n::t(Key::PeopleListImportHint, cx)),
                    )
                    .child(kit::text_action(
                        "person-more-forget-voice",
                        i18n::t(Key::PeopleSectionForgetVoice, cx),
                        cx,
                        |this: &mut Self, window, cx| {
                            this.forget_from_more(ForgetKind::Voice, window, cx)
                        },
                    ))
                    .child(kit::text_action(
                        "person-more-forget-person",
                        i18n::t(Key::PeopleSectionForgetPerson, cx),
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

    fn person_actions(&self, detail: &PersonDetail, cx: &Context<Self>) -> impl IntoElement {
        const INITIAL: usize = 5;
        let count = detail
            .open_actions
            .as_ref()
            .filter(|items| !items.is_empty())
            .map(Vec::len);
        let shown = if self.actions_expanded {
            count.unwrap_or_default()
        } else {
            INITIAL
        };
        let person = detail.person.id.clone();
        let card = person_card("person-actions", cx).child(kit::card_header(
            "person-actions-heading",
            i18n::t(Key::PeopleListActions, cx),
            count,
            [],
            cx,
        ));
        let card = match &detail.open_actions {
            None => card.child(kit::status_line(
                "person-actions-error",
                StatusKind::Attention,
                i18n::t(Key::PeopleListActionsFailed, cx),
                cx,
            )),
            Some(items) if items.is_empty() => card.child(muted(
                "person-actions-empty",
                i18n::t(Key::PeopleListNoActions, cx),
                cx,
            )),
            Some(items) => card.children(
                items
                    .iter()
                    .take(shown)
                    .enumerate()
                    .map(|(i, item)| self.person_action(i, i + 1 == items.len(), item, cx)),
            ),
        };
        let card = card.children(self.action_outcome.as_ref().map(|(kind, key, undo)| {
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(kit::CONTROL_GAP)
                .child(kit::status_line(
                    "person-action-status",
                    *kind,
                    i18n::t(*key, cx),
                    cx,
                ))
                .children(undo.clone().map(|edit| {
                    let label = i18n::fmt(Key::ActionsUndoNamed, &[("text", &edit.text)], cx);
                    kit::text_action(
                        "person-action-undo",
                        i18n::t(Key::ActionsUndo, cx),
                        cx,
                        move |this: &mut Self, window, cx| {
                            this.save_action(edit.clone(), true, false, window, cx)
                        },
                    )
                    .accessibility_label(label)
                    .disabled(self.identity_busy())
                    .track_focus(&self.action_undo_focus)
                }))
        }));
        card.when(count.is_some_and(|n| n > INITIAL), |card| {
            let key = if self.actions_expanded {
                Key::PeopleListFewerActions
            } else {
                Key::PeopleListMoreActions
            };
            card.child(kit::disclosure(
                "person-more-actions",
                i18n::t(key, cx),
                self.actions_expanded,
                cx,
                |this: &mut Self, _, cx| {
                    this.actions_expanded = !this.actions_expanded;
                    cx.notify();
                },
            ))
        })
        .child(kit::text_action(
            "person-all-actions",
            i18n::t(Key::PeopleListAllActions, cx),
            cx,
            move |this: &mut Self, _, cx| {
                let owner = Some(person.clone());
                this.state.update(cx, |_, cx| {
                    cx.emit(crate::state::AppEvent::OpenLinkedActions {
                        meeting: None,
                        owner,
                    })
                })
            },
        ))
    }

    fn person_action(&self, i: usize, last: bool, item: &ActionItem, cx: &Context<Self>) -> Div {
        let locale = i18n::locale(cx);
        let today = chrono::Local::now().date_naive();
        let mut edit = ActionEdit::toggle(item);
        edit.owner = self.selected.clone();
        // Until the list is read again its rows may show the previous status.
        let checkbox = kit::Checkbox::new(("person-action-done", i))
            .checked(false)
            .disabled(self.identity_busy() || self.detail_loading)
            .accessibility_label(i18n::fmt(
                Key::ActionsDoneNamed,
                &[("text", &item.text)],
                cx,
            ))
            .on_change(cx.listener(move |this, _, window, cx| {
                this.save_action(edit.clone(), false, last, window, cx)
            }));
        let due = item.due.map(|day| {
            let overdue = day < today;
            let (mut shown, spoken) = due_in(locale, day, today, overdue);
            if overdue {
                shown = format!("{shown} · {}", i18n::t(Key::ActionsOverdue, cx));
            }
            div()
                .id(("person-action-meta", i))
                .spoken(Role::Label, spoken)
                .text_role(TextRole::Caption)
                .text_color(cx.theme().muted_foreground)
                .child(shown)
        });
        let meeting = actions::Source::action(item).map(|source| {
            let title = actions::meeting_title(item.meeting_title.as_deref(), locale);
            kit::design_button(
                ("person-action-meeting", i),
                title.to_owned(),
                kit::ActionStyle {
                    variant: kit::ActionVariant::Link,
                    size: kit::ActionSize::Small,
                    ..Default::default()
                },
                cx,
                move |this: &mut Self, _, cx| {
                    let source = source.clone();
                    this.state
                        .update(cx, |state, cx| state.open_source(source, cx))
                },
            )
            .text_color(cx.theme().muted_foreground)
            .tooltip(i18n::t(Key::ActionsOpenMeeting, cx))
        });
        div()
            .flex()
            .items_start()
            .gap(kit::SPACE_2)
            .child(checkbox)
            .child(
                kit::stack()
                    .flex_1()
                    .min_w_0()
                    .gap(kit::SPACE_1)
                    .child(text_line(
                        ("person-action", i),
                        Role::Label,
                        item.text.clone(),
                    ))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(kit::SPACE_2)
                            .children(due)
                            .children(meeting),
                    ),
            )
    }

    pub(super) fn render_detail(&self, window: &Window, cx: &Context<Self>) -> AnyElement {
        if self.adding_person() {
            return kit::ScrollArea::from_div(kit::stack().items_center().id("person-detail"))
                .track_scroll(&self.detail_scroll)
                .track_focus(&self.detail_focus)
                .size_full()
                .p(kit::SPACE_4)
                .child(heading(
                    "add-person-heading",
                    i18n::t(Key::PeopleListTitle, cx),
                ))
                .child(
                    person_card("person-contact-card", cx)
                        .child(kit::focus_target(self.render_editor(cx))),
                )
                .into_any_element();
        }
        let pane = kit::ScrollArea::from_div(kit::stack().items_center().id("person-detail"))
            .track_scroll(&self.detail_scroll)
            .debug_selector(|| "person-detail-viewport".into())
            .track_focus(&self.detail_focus)
            .key_context("PeopleDetail")
            .on_action(cx.listener(|this, _: &Undo, window, cx| {
                if this.editor.is_none()
                    && !this.identity_busy()
                    && let Some(edit) = this.action_undo().cloned()
                {
                    this.save_action(edit, true, false, window, cx);
                    cx.stop_propagation();
                } else if this.editor.is_none() && !this.identity_busy() && this.undo.is_some() {
                    this.undo_edit(cx);
                    cx.stop_propagation();
                } else if this.editor.is_none()
                    && !this.identity_busy()
                    && matches!(
                        &this.identity_undo,
                        Some(IdentityUndo::Ready { person, .. })
                            if this.selected.as_ref() == Some(person)
                    )
                {
                    this.undo_identity_action(cx);
                    cx.stop_propagation();
                } else {
                    cx.propagate();
                }
            }));
        let pane = pane
            .role(Role::Group)
            .aria_label(i18n::t(Key::PeopleListDetails, cx))
            .gap(kit::SPACE_3)
            .size_full()
            .p(kit::SPACE_4);
        let pane = pane
            .when(self.editor.is_none(), |pane| {
                pane.child(kit::focus_target(div().w_full().max_w(PERSON_WIDTH).child(
                    kit::design_button(
                        "person-back",
                        i18n::t(Key::PeopleListBack, cx),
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
                    ),
                )))
            })
            .children(
                self.selected
                    .as_ref()
                    .and_then(|id| self.person_header(id, window, cx))
                    .map(kit::focus_target),
            );
        let pane = pane
            .when_some(self.import_contacts_result.as_ref(), |pane, result| {
                pane.child(self.contacts_result(result, cx))
            })
            .children(self.message_status(cx).map(|status| {
                let undo = self
                    .undo
                    .as_ref()
                    .filter(|undo| self.selected.as_ref() == Some(&undo.person));
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(kit::CONTROL_GAP)
                    .w_full()
                    .max_w(PERSON_WIDTH)
                    .child(status.flex_grow(1.))
                    .children(undo.map(|undo| {
                        button(
                            "person-undo-edit",
                            if undo.running {
                                i18n::t(Key::PeopleListUndoing, cx)
                            } else {
                                i18n::t(Key::PeopleListUndo, cx)
                            },
                            !undo.running && !self.identity_busy(),
                            cx,
                            |this: &mut Self, _, cx| this.undo_edit(cx),
                        )
                        .ghost()
                        .tooltip(i18n::t(Key::PeopleListUndoHint, cx))
                        .children(Kbd::binding_for_action_in(
                            &Undo,
                            &self.detail_focus,
                            window,
                        ))
                    }))
                    .when_some(
                        match &self.identity_undo {
                            Some(IdentityUndo::Ready { person, label, .. })
                                if self.selected.as_ref() == Some(person) =>
                            {
                                Some(i18n::t(*label, cx))
                            }
                            _ => None,
                        },
                        |line, label| {
                            line.child(
                                kit::text_action(
                                    "person-undo-identity-action",
                                    label,
                                    cx,
                                    |this: &mut Self, _, cx| this.undo_identity_action(cx),
                                )
                                .disabled(self.identity_busy()),
                            )
                        },
                    )
                    .when(self.record_after_forget, |line| {
                        line.child(self.record_voice_button("person-record-after-forget", cx))
                    })
            }));
        let pane =
            pane.children(self.recheck_panel(cx))
                .when(self.merge_blocks_selected(), |pane| {
                    pane.child(
                        kit::status_line(
                            "person-pending-merge",
                            StatusKind::Attention,
                            i18n::t(Key::PeopleListPendingMerge, cx),
                            cx,
                        )
                        .w_full()
                        .max_w(PERSON_WIDTH),
                    )
                    .child(kit::text_action(
                        "person-resume-in-review",
                        i18n::t(Key::PeopleSectionReview, cx),
                        cx,
                        |this: &mut Self, _, cx| {
                            this.state.update(cx, |state, cx| state.open_review(cx))
                        },
                    ))
                });
        let pane = pane.when_some(self.detail_error.as_ref(), |pane, error| {
            pane.child(kit::retry_line(
                "person-detail-state",
                people_failure(Key::PeopleListPersonFailed, error, cx),
                cx,
                |this, _, cx| this.load_detail(cx),
            ))
        });
        let Some(detail) = &self.detail else {
            let pane = if self.detail_loading {
                pane.child(
                    kit::status_line(
                        "person-detail-loading",
                        StatusKind::Pending,
                        i18n::t(Key::PeopleListPersonLoading, cx),
                        cx,
                    )
                    .w_full()
                    .max_w(PERSON_WIDTH),
                )
            } else {
                pane
            };
            return pane.into_any_element();
        };
        let person = &detail.person;
        let name = contact_name(&person.name, person.is_self, &person.id, cx);
        let contact = person_card("person-contact-card", cx).child(kit::card_header_with_caption(
            "person-contact-heading",
            i18n::t(Key::PeopleListContact, cx),
            Some(i18n::t(Key::PeopleListContactUse, cx).into()),
            [],
            cx,
        ));
        let contact = if self.editor.is_some() {
            contact.child(kit::focus_target(self.render_editor(cx)))
        } else {
            contact
                .child(fact_row(
                    "person-emails",
                    i18n::t(Key::PeopleEditEmails, cx),
                    person.emails.join(", "),
                    cx,
                ))
                .when_some(person.company.as_ref(), |card, value| {
                    card.child(fact_row(
                        "person-company",
                        i18n::t(Key::PeopleEditCompany, cx),
                        value.clone(),
                        cx,
                    ))
                })
                .when_some(person.role.as_ref(), |card, value| {
                    card.child(fact_row(
                        "person-role",
                        i18n::t(Key::PeopleEditRole, cx),
                        value.clone(),
                        cx,
                    ))
                })
                .when(!person.aliases.is_empty(), |card| {
                    card.child(fact_row(
                        "person-aliases",
                        i18n::t(Key::PeopleEditAliases, cx),
                        person.aliases.join(", "),
                        cx,
                    ))
                })
                .child(fact_row(
                    "person-notes",
                    i18n::t(Key::PeopleEditNotes, cx),
                    detail.notes.trim().to_owned(),
                    cx,
                ))
        };
        let pane = pane
            .child(contact)
            .child(person_card("person-voice-card", cx).child(self.person_voice(detail, &name, cx)))
            .child(person_card("person-meetings-card", cx).child(self.person_meetings(detail, cx)))
            .child(self.person_actions(detail, cx))
            .child(
                person_card("person-checks-card", cx)
                    .child(kit::focus_target(self.render_identity_checks(detail, cx))),
            )
            .child(
                person_card("person-directory-card", cx)
                    .child(kit::card_header(
                        "person-directory-section",
                        i18n::t(Key::PeopleSectionWorkDirectory, cx),
                        None,
                        [],
                        cx,
                    ))
                    .child(kit::focus_target(self.directory_popover(&name, cx))),
            )
            .when(self.editor.is_none(), |pane| {
                pane.child(
                    person_card("person-forget-card", cx)
                        .child(kit::focus_target(self.forget_section(&name, cx))),
                )
            });
        pane.into_any_element()
    }
}

impl Render for PeopleView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if std::mem::take(&mut self.restore_list_focus) && !self.detail_is_visible() {
            let focus = self.focus_handle.clone();
            window.on_next_frame(move |window, cx| focus.focus(window, cx));
        }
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
            .aria_label(i18n::t(Key::NavPeople, cx))
            .size_full()
            .flex()
            .text_color(theme.foreground);
        if self.people.is_empty()
            && !self.adding_person()
            && !self.list_loading
            && !self.incomplete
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
            return page
                .track_focus(&self.focus_handle.clone().tab_index(0).tab_stop(true))
                .child(
                    kit::scroll_y("people-empty")
                        .size_full()
                        .flex()
                        .flex_col()
                        .p_4()
                        .when(!self.embedded, |el| {
                            el.child(title("people-title", i18n::t(Key::NavPeople, cx)))
                        })
                        .child(
                            kit::empty_state(
                                "people-empty-title",
                                i18n::t(Key::PeopleListEmpty, cx),
                                crate::ui::text_line(
                                    "people-list-empty",
                                    Role::Label,
                                    i18n::t(Key::PeopleListEmptyBody, cx),
                                ),
                                true,
                                None,
                                None,
                                cx,
                            )
                            .flex_shrink_0(),
                        )
                        .child(
                            div()
                                .flex_none()
                                .flex()
                                .justify_center()
                                .mb(kit::SPACE_3)
                                .child(self.add_button(cx)),
                        )
                        .child(
                            div()
                                .flex_none()
                                .child(kit::focus_target(self.contacts_import_control(true, cx))),
                        )
                        .when_some(self.import_contacts_result.as_ref(), |el, result| {
                            el.child(self.contacts_result(result, cx))
                        })
                        .children(self.message_status(cx))
                        .when(self.record_after_forget, |page| {
                            page.child(self.record_voice_button("person-record-after-forget", cx))
                        })
                        .children(self.recheck_panel(cx)),
                );
        }
        if self.detail_is_visible() {
            if let Some(selected) = self.selected.clone() {
                self.ensure_photo_loaded(&selected, cx);
            }
            page.p(kit::SPACE_2).child(self.render_detail(window, cx))
        } else {
            page.p(kit::SPACE_2).child(self.render_list(window, cx))
        }
    }
}
