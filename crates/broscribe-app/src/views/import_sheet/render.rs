//! Shared import page and drop dialog.

use super::*;
use crate::i18n::{PluralKey, t};
use crate::ui::{Spoken as _, brand::brand, icons};
use broscribe_core::export::ExportFormat;
use gpui::{AnyElement, StyledText, assets::IconName, px, rems};
use kit::{ActionStyle, ActionVariant, StatusKind};

fn row() -> Div {
    div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(kit::SPACE_2)
        .min_w_0()
}

fn column() -> Div {
    div()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(kit::SPACE_4)
        .flex_none()
}

fn card(cx: &App) -> Div {
    column()
        .border_1()
        .border_color(cx.theme().border)
        .rounded(kit::RADIUS_INSET)
        .p(kit::SPACE_4)
}

fn muted(id: &'static str, key: Key, cx: &App) -> Stateful<Div> {
    text_line(id, Role::Label, t(key, cx))
        .text_role(TextRole::Caption)
        .whitespace_normal()
        .text_color(cx.theme().muted_foreground)
}

impl ImportSheet {
    fn field_error(&self, field: Field, cx: &App) -> Option<Stateful<Div>> {
        // The sheet's own check of the field, not an error from a command.
        let problem = self.errors.iter().find(|e| e.field == field)?;
        Some(crate::ui::kit::status_line(
            // raw-text-allowed: an element id, never shown.
            SharedString::from(format!("import-error-{field:?}")),
            crate::ui::kit::StatusKind::Failed,
            problem.message.clone(),
            cx,
        ))
    }

    fn path_row(&self, index: usize, cx: &Context<Self>) -> AnyElement {
        let Some(path) = self.paths.get(index) else {
            return div().into_any_element();
        };
        let info = self.info.as_ref().and_then(|items| items.get(index));
        let name = file_label(path);
        let kind = match info {
            Some(PathInfo::Folder {
                recordings: Some(count),
            }) => i18n::plural(PluralKey::ImportFolderCount, *count as u64, cx),
            Some(PathInfo::Folder { .. }) => t(Key::ImportFolder, cx).into(),
            Some(PathInfo::File { bytes, .. }) => {
                let video = is_video(path);
                i18n::fmt(
                    if video {
                        Key::ImportVideo
                    } else {
                        Key::ImportAudio
                    },
                    &[(
                        "size",
                        &crate::ui::format::bytes_in(i18n::locale(cx), *bytes),
                    )],
                    cx,
                )
            }
            Some(PathInfo::Manifest {
                meetings: Some(count),
            }) => i18n::plural(PluralKey::ImportManifestCount, *count as u64, cx),
            Some(PathInfo::Manifest { .. }) => t(Key::ImportManifest, cx).into(),
            Some(PathInfo::Missing) => t(Key::ImportMissing, cx).into(),
            Some(PathInfo::Unsupported) => t(Key::ImportUnsupported, cx).into(),
            None => t(Key::ImportReading, cx).into(),
        };
        let icon = if matches!(info, Some(PathInfo::Folder { .. })) {
            IconName::FolderOpen
        } else {
            IconName::File
        };
        let target = path.clone();
        div()
            .pb_2()
            .child(
                div()
                    .id(("import-path", index))
                    .flex_none()
                    .px(kit::SPACE_4)
                    .py(kit::SPACE_3)
                    .rounded(kit::RADIUS_INSET)
                    .border_1()
                    .border_color(cx.theme().border)
                    .role(Role::ListItem)
                    .aria_label(format!("{name} · {kind}"))
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        ui::icons::icon(icon)
                            .size(rems(1.25))
                            .text_color(cx.theme().muted_foreground),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .truncate()
                                    .text_role(TextRole::Label)
                                    .child(name.clone()),
                            )
                            .child(
                                div()
                                    .text_role(TextRole::Caption)
                                    .text_color(cx.theme().muted_foreground)
                                    .child(kind),
                            ),
                    )
                    .when(matches!(self.flow, Flow::Draft), |el| {
                        el.child(ui::kit::focus_target(
                            Button::new(("remove-import-path", index))
                                .debug_selector(move || format!("remove-import-path-{index}"))
                                .xsmall()
                                .icon(ui::icons::icon(IconName::Close))
                                .ghost()
                                .accessibility_label(i18n::fmt(
                                    Key::ImportRemove,
                                    &[("name", &name)],
                                    cx,
                                ))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.remove_path(&target, window, cx)
                                })),
                        ))
                    }),
            )
            .into_any_element()
    }

    fn paths_list(&self, cx: &Context<Self>) -> Stateful<Div> {
        let count = self.paths.len();
        let is_draft = matches!(self.flow, Flow::Draft);
        let view = cx.weak_entity();
        let list_height = rems(((count as f32) * 4.75).min(30.));
        div()
            .id("import-paths")
            .role(Role::List)
            .aria_label(t(Key::ImportPaths, cx))
            .flex()
            .flex_col()
            .gap_2()
            .when(count > 0, |el| {
                el.child(
                    div()
                        .relative()
                        .w_full()
                        .h(list_height)
                        .child(
                            kit::virtual_list(
                                "import-paths-list",
                                &self.paths_list_state,
                                move |index, _, cx| {
                                    view.update(cx, |this, cx| this.path_row(index, cx))
                                        .unwrap_or_else(|_| div().into_any_element())
                                },
                            )
                            .tab_items(move |_| is_draft)
                            .size_full()
                            .pr(kit::LIST_SCROLLBAR_GUTTER),
                        )
                        .child(kit::vertical_scrollbar(&self.paths_list_state)),
                )
            })
            .children(self.field_error(Field::Paths, cx))
    }

    fn handling_choice(&self, cx: &Context<Self>) -> Div {
        use crate::views::settings::{recording_file_choices, recording_file_consequence_in};
        let manifest_only = self.manifest_only();
        let handling = if manifest_only && self.handling == Handling::Move {
            Handling::Copy
        } else {
            self.handling
        };
        crate::ui::kit::field(
            "import-storage-label",
            t(Key::ImportStorage, cx),
            Some((
                "import-hint-storage".into(),
                recording_file_consequence_in(i18n::locale(cx), handling).into(),
            )),
            |_| {
                recording_file_choices(
                    "import-handling",
                    t(Key::ImportStorage, cx),
                    handling,
                    !manifest_only,
                    cx,
                    |this, value, cx| this.set_handling(value, cx),
                )
            },
            cx,
        )
    }

    fn participants_section(&self, cx: &Context<Self>) -> Div {
        let errors = self
            .errors
            .iter()
            .filter(|e| matches!(e.field, Field::Participant(_)))
            .filter_map(|e| self.field_error(e.field, cx));
        let selected = self.participants.read(cx).selection();
        let tokens = selected
            .iter()
            .map(|(index, person)| {
                let index = *index;
                let combo = self.participants.clone();
                let mut label = person.token_in(i18n::locale(cx));
                // Only qualify the generated label. A literal name stays as entered.
                if matches!(person.label, ParticipantLabel::UnnamedSelf)
                    && selected
                        .iter()
                        .any(|(i, other)| *i != index && other.value.eq_ignore_ascii_case(&label))
                {
                    label = i18n::fmt(Key::SearchYou, &[("name", &label)], cx);
                }
                Button::new(("import-participant-token", index.row))
                    .xsmall()
                    .outline()
                    .label(label.clone())
                    .icon(ui::icons::icon(gpui::assets::IconName::Close))
                    .accessibility_label(i18n::fmt(Key::ImportRemove, &[("name", &label)], cx))
                    .on_click(move |_, _, cx| {
                        combo.update(cx, |combo, cx| {
                            combo.remove_selected_index(index, cx);
                        });
                    })
            })
            .collect::<Vec<_>>();
        ui::kit::field(
            "import-participants-label",
            t(Key::ImportParticipants, cx),
            Some((
                "import-hint-participants".into(),
                t(Key::ImportParticipantsHint, cx).into(),
            )),
            |_| {
                Combobox::new(&self.participants)
                    .placeholder(t(Key::ImportAddParticipants, cx))
                    .search_placeholder(t(Key::ImportSearchPeople, cx))
                    .empty(|_, cx| {
                        crate::ui::select::empty_list(
                            t(Key::ImportEmptyPeople, cx).into(),
                            t(Key::ImportTypeName, cx),
                            cx,
                        )
                    })
                    .render_trigger(|_, _, cx| {
                        // The toolkit's combo box takes no name: name it from
                        // inside, after its field's label.
                        div()
                            .child(text_line(
                                "import-add-participants",
                                Role::Label,
                                t(Key::ImportAddParticipants, cx),
                            ))
                            .child(ui::kit::name_enclosing(
                                Role::ComboBox,
                                t(Key::ImportParticipants, cx),
                            ))
                    })
            },
            cx,
        )
        .child(
            div()
                .flex()
                .flex_wrap()
                .gap_1()
                .children(tokens.into_iter().map(ui::kit::focus_target)),
        )
        .children(errors)
    }

    fn fields(&self, cx: &Context<Self>) -> Div {
        let single = self.single_file();
        let manifest_only = self.manifest_only();
        let title = ui::kit::field(
            "import-title-label",
            t(Key::ImportTitle, cx),
            None,
            |label| Input::new(&self.title).aria_label(label),
            cx,
        )
        .children(self.field_error(Field::Title, cx));
        let modified = match self.form_items().as_slice() {
            [(_, PathInfo::File { modified, .. })] => *modified,
            _ => None,
        };
        let date_hint = modified.map_or_else(
            || t(Key::ImportDateHint, cx).to_owned(),
            |time| {
                i18n::fmt(
                    Key::ImportDateModified,
                    &[("date", &file_date_in(i18n::locale(cx), time))],
                    cx,
                )
            },
        );
        let date = ui::kit::field(
            "import-date-label",
            t(Key::ImportDate, cx),
            Some(("import-hint-date".into(), date_hint.into())),
            // A named button that opens the calendar and time (the
            // toolkit's picker could not be named).
            |_| self.date.clone(),
            cx,
        )
        .children(self.field_error(Field::Date, cx));
        let language = ui::kit::field(
            "import-language-label",
            t(Key::ImportLanguage, cx),
            None,
            |label| {
                ui::select::Picker::languages(
                    "import-language-picker",
                    label,
                    &self.preferred_languages,
                    &self.language.read(cx).value(),
                    cx,
                    |this, value, window, cx| {
                        this.language.update(cx, |input, cx| {
                            input.set_value(value.to_owned(), window, cx)
                        });
                        this.errors.retain(|error| error.field != Field::Language);
                        cx.notify();
                    },
                )
                .track_control_focus(self.language_focus.clone())
            },
            cx,
        )
        .children(self.field_error(Field::Language, cx));
        let has_manifest = self
            .form_items()
            .iter()
            .any(|(_, kind)| matches!(kind, PathInfo::Manifest { .. }));
        let folder = self
            .form_items()
            .iter()
            .any(|(_, kind)| matches!(kind, PathInfo::Folder { .. }));
        column()
            .when(has_manifest, |el| {
                el.child(muted("import-manifest-help", Key::ImportManifestHelp, cx))
            })
            .when(folder, |el| {
                el.child(muted("import-folder-help", Key::ImportFolderHelp, cx))
            })
            .when(!manifest_only, |el| el.child(self.choice_cards(false, cx)))
            .when(!manifest_only || self.temporary, |el| {
                el.child(self.choice_cards(true, cx))
            })
            .when(!single && (!manifest_only || self.temporary), |el| {
                el.child(kit::status_line(
                    "import-single",
                    if self.temporary {
                        StatusKind::Attention
                    } else {
                        StatusKind::Info
                    },
                    t(Key::ImportSingle, cx),
                    cx,
                ))
            })
            .when(single, |el| {
                el.child(
                    row()
                        .items_start()
                        .child(title.flex_1().min_w(rems(13.75)))
                        .child(date.flex_1().min_w(rems(13.75))),
                )
            })
            .when(!manifest_only && self.kind.is_meeting(), |el| {
                el.child(self.participants_section(cx))
            })
            .when(!self.temporary, |el| el.child(self.handling_choice(cx)))
            .when(!manifest_only, |el| el.child(language))
    }

    fn choice_cards(&self, destination: bool, cx: &Context<Self>) -> Div {
        let (heading, options, selected) = if destination {
            (
                Key::ImportDestination,
                [
                    (Key::ImportLibrary, Key::ImportLibraryHint, icons::MEETINGS),
                    (
                        Key::ImportTemporary,
                        Key::ImportTemporaryHint,
                        IconName::Copy,
                    ),
                ],
                self.temporary,
            )
        } else {
            (
                Key::ImportKind,
                [
                    (Key::ImportMeeting, Key::ImportMeetingHint, icons::PEOPLE),
                    (Key::ImportOther, Key::ImportOtherHint, icons::LIVE),
                ],
                !self.kind.is_meeting(),
            )
        };
        let mut group = kit::ChoiceGroup::new(
            row().items_stretch(),
            if destination {
                "import-destination"
            } else {
                "import-kind"
            },
            t(heading, cx),
        );
        for (index, (label, hint, icon)) in options.into_iter().enumerate() {
            let second = index == 1;
            let enabled = !destination || !second || self.single_file();
            let option = kit::radio_option(
                if destination {
                    if second {
                        "import-temporary"
                    } else {
                        "import-library"
                    }
                } else if second {
                    "import-other"
                } else {
                    "import-meeting"
                },
                t(label, cx),
                selected == second,
                enabled,
                cx,
                move |this, _, cx| {
                    if destination {
                        this.temporary = second;
                    } else {
                        this.kind = if second {
                            ImportKind::OtherAudio
                        } else {
                            ImportKind::Meeting
                        };
                    }
                    this.errors.clear();
                    this.notice = None;
                    cx.notify();
                },
            )
            .accessibility_label(format!("{}. {}", t(label, cx), t(hint, cx)))
            .card_icon(icon)
            .details(
                div()
                    .text_role(TextRole::Caption)
                    .text_color(cx.theme().muted_foreground)
                    .whitespace_normal()
                    .child(t(hint, cx)),
            );
            group = group.option(if destination {
                option
            } else {
                option.track_focus(&self.kind_focus[index])
            });
        }
        column()
            .gap(kit::SPACE_2)
            .child(ui::subheading(
                if destination {
                    "import-after-label"
                } else {
                    "import-kind-label"
                },
                t(heading, cx),
            ))
            .child(group)
    }

    fn empty(&self, cx: &Context<Self>) -> impl IntoElement {
        column()
            .id("import-drop-zone")
            .relative()
            .on_click(cx.listener(|this, _, w, cx| this.pick(false, w, cx)))
            .items_center()
            .text_center()
            .gap(kit::SPACE_2)
            .px(kit::SPACE_6)
            .py(kit::SPACE_6 * 2.)
            .bg(brand(cx).surface_inset)
            .rounded(kit::RADIUS_INSET)
            .child(kit::dashed_border(
                cx.theme().input,
                kit::SPACE_HALF * 0.75,
                Some(kit::RADIUS_INSET),
            ))
            .child(icons::icon(icons::IMPORT).size(rems(1.75)))
            .child(ui::heading("import-drop", t(Key::ImportDrop, cx)))
            .child(muted("import-formats", Key::ImportFormats, cx))
            .child(
                row()
                    .justify_center()
                    .mt(kit::SPACE_2)
                    .child(kit::design_button(
                        "import-choose-files",
                        t(Key::ImportChooseFiles, cx),
                        ActionStyle::default(),
                        cx,
                        |this, window, cx| this.pick(false, window, cx),
                    ))
                    .child(kit::design_button(
                        "import-choose-folder",
                        t(Key::ImportChooseFolder, cx),
                        ActionStyle {
                            variant: ActionVariant::Ghost,
                            ..Default::default()
                        },
                        cx,
                        |this, window, cx| this.pick(true, window, cx),
                    )),
            )
    }

    fn recent(&self, cx: &Context<Self>) -> Div {
        let mut list = column().gap_0().child(
            ui::subheading("import-recent-label", t(Key::ImportRecent, cx))
                .text_role(TextRole::Micro)
                .text_color(cx.theme().muted_foreground)
                .pb(kit::SPACE_2),
        );
        for (i, hit) in self.recent.iter().enumerate() {
            let id = hit.meeting_id.clone();
            let title = hit
                .title
                .as_deref()
                .filter(|t| !t.is_empty())
                .unwrap_or(t(Key::ImportFile, cx))
                .to_owned();
            let time =
                if hit.started_at.with_timezone(&Local).date_naive() == Local::now().date_naive() {
                    ui::format::local_time_in(i18n::locale(cx), &hit.started_at)
                } else {
                    ui::format::local_date_in(i18n::locale(cx), &hit.started_at)
                };
            list = list.child(
                div()
                    .flex()
                    .items_center()
                    .gap(kit::SPACE_3)
                    .py(kit::SPACE_1)
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .child(
                        kit::button(("import-recent", i), title, true, cx, move |this, _, cx| {
                            this.state
                                .update(cx, |state, cx| state.open_meeting(id.clone(), cx));
                        })
                        .ghost()
                        .icon(IconName::FileText)
                        .min_w_0(),
                    )
                    .child(div().flex_1())
                    .child(
                        text_line(("import-time", i), Role::Label, time)
                            .text_role(TextRole::Caption)
                            .text_color(cx.theme().muted_foreground),
                    ),
            );
        }
        list
    }

    fn draft(&self, cx: &Context<Self>) -> Div {
        let mut content = column().child(self.paths_list(cx)).child(
            row()
                .child(kit::design_button(
                    "import-add-files",
                    t(Key::ImportAddFiles, cx),
                    ActionStyle {
                        variant: ActionVariant::Ghost,
                        ..Default::default()
                    },
                    cx,
                    |this, w, cx| this.pick(false, w, cx),
                ))
                .child(kit::design_button(
                    "import-add-folder",
                    t(Key::ImportChooseFolder, cx),
                    ActionStyle {
                        variant: ActionVariant::Ghost,
                        ..Default::default()
                    },
                    cx,
                    |this, w, cx| this.pick(true, w, cx),
                )),
        );
        if self.info.is_none() {
            content = content.child(kit::status_line(
                "import-reading",
                StatusKind::Pending,
                t(Key::ImportReading, cx),
                cx,
            ));
        } else if self.form_items().is_empty() {
            content = content.child(kit::status_line(
                "import-empty",
                StatusKind::Failed,
                t(Key::ImportNoMedia, cx),
                cx,
            ));
        } else {
            content = content.child(self.fields(cx)).child(muted(
                "import-transcription-note",
                if self.temporary {
                    Key::ImportStaysHere
                } else {
                    Key::ImportGoesToLibrary
                },
                cx,
            ));
        }
        content
    }

    fn footer(&self, cx: &Context<Self>) -> Stateful<Div> {
        let disabled = !self.can_start();
        let start = t(
            if self.page || self.temporary {
                Key::ImportTranscribe
            } else {
                Key::ImportStart
            },
            cx,
        );
        let draft = matches!(self.flow, Flow::Draft);
        let cancel = matches!(self.flow, Flow::Transcribing(_) | Flow::Draft);
        row()
            .id("import-footer")
            .debug_selector(|| "import-footer".into())
            .justify_end()
            .pt(kit::SPACE_2)
            .border_t_1()
            .border_color(cx.theme().border)
            .child(
                kit::button(
                    "import-cancel",
                    t(
                        if cancel {
                            Key::CommonCancel
                        } else if self.page {
                            Key::ImportAgain
                        } else {
                            Key::CommonClose
                        },
                        cx,
                    ),
                    true,
                    cx,
                    Self::cancel,
                )
                .when(draft, |b| b.accessibility_label(t(Key::ImportCancel, cx)))
                .outline(),
            )
            .when(draft, |el| {
                el.child(
                    Button::new("import-submit")
                        .label(start)
                        .accessibility_label(start)
                        .map(|button| kit::primary(button, disabled, cx))
                        .tooltip_with_action(start, &SubmitImport, Some("BroScribeImport"))
                        .disabled(disabled)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.submit_and_focus_problem(window, cx)
                        })),
                )
            })
    }

    fn result(
        &self,
        lines: &[transcript::ResultLine],
        first: usize,
        find: &ResultFind,
        action: ResultAction,
        cx: &Context<Self>,
    ) -> Div {
        let locale = i18n::locale(cx);
        let end = (first + RESULT_PAGE).min(lines.len());
        let busy = matches!(
            action,
            ResultAction::Saving(_) | ResultAction::Picking | ResultAction::Exporting
        );
        let mut content = card(cx)
            .child(kit::status_line(
                "import-result-hint",
                StatusKind::Done,
                t(Key::ImportResultHint, cx),
                cx,
            ))
            .child(
                row()
                    .child(
                        kit::button(
                            "import-copy",
                            t(Key::ImportCopy, cx),
                            !lines.is_empty(),
                            cx,
                            |this, _, cx| this.copy_result(cx),
                        )
                        .map(|button| {
                            if matches!(action, ResultAction::Handling | ResultAction::Saving(_)) {
                                button.outline()
                            } else {
                                kit::primary(button, lines.is_empty(), cx)
                            }
                        }),
                    )
                    .child(
                        kit::button(
                            "import-export",
                            t(Key::ImportExport, cx),
                            !busy,
                            cx,
                            |this, _, cx| this.result_options(ResultAction::Formats, cx),
                        )
                        .outline()
                        .icon(icons::DOWNLOAD),
                    )
                    .child(
                        kit::design_button(
                            "import-save",
                            t(Key::ImportSave, cx),
                            ActionStyle {
                                variant: ActionVariant::Ghost,
                                ..Default::default()
                            },
                            cx,
                            |this, _, cx| this.result_options(ResultAction::Handling, cx),
                        )
                        .disabled(busy),
                    ),
            );
        content = match action {
            ResultAction::Formats => content.child(
                row().children(
                    [
                        (Key::ImportText, ExportFormat::Text),
                        (Key::ImportMarkdown, ExportFormat::Markdown),
                        (Key::ImportJson, ExportFormat::Json),
                        (Key::ImportSrt, ExportFormat::Srt),
                    ]
                    .into_iter()
                    .enumerate()
                    .map(|(i, (key, format))| {
                        kit::button(
                            ("import-format", i),
                            t(key, cx),
                            true,
                            cx,
                            move |this, _, cx| this.export_result(format, cx),
                        )
                        .outline()
                    }),
                ),
            ),
            ResultAction::Handling => {
                content
                    .child(self.handling_choice(cx))
                    .child(kit::design_button(
                        "import-save-confirm",
                        t(Key::ImportLibrary, cx),
                        ActionStyle {
                            variant: ActionVariant::Primary,
                            ..Default::default()
                        },
                        cx,
                        |this, _, cx| this.save_result(cx),
                    ))
            }
            ResultAction::Saving(_) | ResultAction::Exporting => content.child(kit::status_line(
                "import-working",
                StatusKind::Pending,
                t(
                    if action == ResultAction::Exporting {
                        Key::ImportExporting
                    } else {
                        Key::ImportSaving
                    },
                    cx,
                ),
                cx,
            )),
            _ => content,
        };
        if lines.is_empty() {
            return content.child(muted("import-no-speech", Key::ImportNoSpeech, cx));
        }
        let find_status = find
            .index
            .map(|ix| {
                i18n::fmt_in(
                    locale,
                    Key::ReviewSampleAt,
                    &[
                        ("i", &ui::format::integer_in(locale, ix + 1)),
                        ("total", &ui::format::integer_in(locale, find.hits.len())),
                    ],
                )
            })
            .or_else(|| {
                (!find.query.is_empty())
                    .then(|| i18n::t_in(locale, Key::SelectNoMatches).to_owned())
            });
        content = content.child(
            row()
                .child(
                    div()
                        .w(rems(15.))
                        .max_w_full()
                        .on_action(cx.listener(|_, _: &gpui::component::input::Enter, _, _| {}))
                        .child(
                            Input::new(&self.result_find)
                                .prefix(icons::icon(icons::SEARCH))
                                .cleanable(true)
                                .aria_label(i18n::t_in(
                                    locale,
                                    Key::MeetingTranscriptFindInTranscript,
                                )),
                        ),
                )
                .children(
                    [
                        (
                            false,
                            i18n::t_in(locale, Key::MeetingTranscriptPrevious),
                            IconName::ChevronUp,
                        ),
                        (
                            true,
                            i18n::t_in(locale, Key::MeetingTranscriptNext),
                            IconName::ChevronDown,
                        ),
                    ]
                    .map(|(next, label, icon)| {
                        Button::new(("import-find-step", usize::from(next)))
                            .label(label)
                            .icon(icon)
                            .ghost()
                            .small()
                            .map(|button| {
                                kit::disable_with_reason(
                                    button,
                                    find.hits.is_empty(),
                                    i18n::t_in(locale, Key::MeetingTranscriptNoMatchesReason),
                                    cx,
                                )
                            })
                            .on_click(
                                cx.listener(move |this, _, _, cx| this.step_result_find(next, cx)),
                            )
                    }),
                )
                .children(find_status.map(|text| {
                    kit::status_line("import-find-status", StatusKind::Info, text, cx)
                })),
        );
        if lines.len() > RESULT_PAGE {
            content = content.child(
                row()
                    .child(
                        kit::button(
                            "import-prev",
                            t(Key::ImportPrevious, cx),
                            first > 0,
                            cx,
                            move |this, _, cx| {
                                this.show_lines(first.saturating_sub(RESULT_PAGE), cx)
                            },
                        )
                        .outline(),
                    )
                    .child(
                        text_line(
                            "import-range",
                            Role::Status,
                            i18n::fmt(
                                Key::ImportLines,
                                &[
                                    ("first", &ui::format::integer_in(locale, first + 1)),
                                    ("last", &ui::format::integer_in(locale, end)),
                                    ("total", &ui::format::integer_in(locale, lines.len())),
                                ],
                                cx,
                            ),
                        )
                        .text_role(TextRole::Caption),
                    )
                    .child(
                        kit::button(
                            "import-next",
                            t(Key::ImportNext, cx),
                            end < lines.len(),
                            cx,
                            move |this, _, cx| this.show_lines(end, cx),
                        )
                        .outline(),
                    ),
            );
        }
        let active_match = find.active_line();
        let mut text = kit::scroll_y("import-text")
            .track_scroll(&self.text_scroll)
            .text_region(t(Key::ShortcutsGroupTranscript, cx))
            .flex_none()
            .max_h(rems(10.))
            .flex()
            .flex_col()
            .gap(kit::SPACE_4);
        for (index, line) in lines[first..end].iter().enumerate() {
            let line_ix = first + index;
            let is_current_match = active_match == Some(line_ix);
            let is_match = !is_current_match && find.hits.binary_search(&line_ix).is_ok();
            let words = line.words_in(locale);
            let spoken = if is_current_match {
                i18n::fmt_in(locale, Key::ImportFindMatchLine, &[("words", &words)])
            } else {
                words.clone()
            };
            let word_element = if !find.query.is_empty() && (is_current_match || is_match) {
                let style = crate::ui::rich_text::find_hit_style(cx);
                let ranges = broscribe_core::names::folded_match_ranges(&words, &find.query);
                StyledText::new(words)
                    .with_highlights(ranges.into_iter().map(|range| (range, style)))
                    .into_any_element()
            } else {
                words.into_any_element()
            };
            text = text.child(
                div()
                    .relative()
                    .flex()
                    .gap(kit::SPACE_2)
                    .px(kit::SPACE_2)
                    .py_0p5()
                    .rounded(kit::RADIUS_SMALL)
                    .when(is_current_match, |row| {
                        row.bg(cx.theme().list_active).child(
                            div()
                                .absolute()
                                .left_0()
                                .top_0p5()
                                .bottom_0p5()
                                .w(px(3.))
                                .rounded_full()
                                .bg(brand(cx).selection_mark),
                        )
                    })
                    .child(
                        text_line(("import-timestamp", index), Role::Label, line.timestamp())
                            .text_role(TextRole::Mono)
                            .text_color(cx.theme().muted_foreground),
                    )
                    .child(
                        div()
                            .id(("import-line", index))
                            .spoken(Role::Label, spoken)
                            .flex_1()
                            .min_w_0()
                            .whitespace_normal()
                            .text_role(TextRole::Body)
                            .child(word_element),
                    ),
            );
        }
        content.child(text)
    }

    fn submitted_row(&self, index: usize, cx: &Context<Self>) -> AnyElement {
        let Some(&run_id) = self.submitted_list_ids.get(index) else {
            return div().into_any_element();
        };
        let runs = self.runs.read(cx);
        let Some(run) = runs.run_by_id(run_id) else {
            return div().into_any_element();
        };
        let (kind, words) = match &run.status {
            ImportRunStatus::Waiting => (StatusKind::Pending, t(Key::ImportQueued, cx)),
            ImportRunStatus::Running => (StatusKind::Pending, t(Key::ImportRunning, cx)),
            ImportRunStatus::Failed(_) => (StatusKind::Failed, t(Key::ImportFailed, cx)),
            ImportRunStatus::Done(_) if run.status_kind() == StatusKind::Failed => {
                (StatusKind::Failed, t(Key::ImportFailed, cx))
            }
            ImportRunStatus::Done(outcome) => {
                if run.status_kind() == StatusKind::Attention {
                    (StatusKind::Attention, t(Key::ImportPartial, cx))
                } else if outcome.0["already_exists"] == true {
                    (StatusKind::Attention, t(Key::ImportAlreadySaved, cx))
                } else if !outcome.has_successes() {
                    (StatusKind::Info, t(Key::ImportNoChanges, cx))
                } else {
                    (StatusKind::Done, t(Key::ImportDone, cx))
                }
            }
        };
        let name = file_label(&run.path);
        div()
            .pb_1()
            .child(kit::status_line(
                ("import-status", index),
                kind,
                format!("{name} · {words}"),
                cx,
            ))
            .into_any_element()
    }

    fn submitted(&self, ids: &std::ops::RangeInclusive<u64>, cx: &Context<Self>) -> Div {
        let runs = self.runs.read(cx);
        let mut block = card(cx);
        let mut finished = 0usize;
        let mut total = 0usize;
        let mut open = None;
        for run in runs.runs.iter().filter(|run| ids.contains(&run.id)) {
            if open.is_none()
                && let ImportRunStatus::Done(outcome) = &run.status
            {
                open = outcome.meeting_rows().next().map(|(id, _)| id);
            }
            total += 1;
            finished += usize::from(run.status.is_finished());
        }
        if total == 0 {
            return block.child(muted("import-dismissed", Key::ImportDismissed, cx));
        }
        let view = cx.weak_entity();
        let list_state = self.submitted_list_state.clone();
        let list_state_for_key = list_state.clone();
        let list_height = rems(((total as f32) * 2.0).min(12.));
        let focus = self.submitted_focus.clone();
        block = block.child(kit::focus_target(
            kit::focus_ring(
                &focus,
                div()
                    .id("import-submitted-owner")
                    .role(Role::List)
                    .aria_label(t(Key::ImportPaths, cx))
                    .aria_keyshortcuts("ArrowUp ArrowDown PageUp PageDown Home End")
                    .track_focus(&focus.clone().tab_stop(true))
                    .on_key_down(move |ev: &KeyDownEvent, window, cx| {
                        if ev.keystroke.modifiers != gpui::Modifiers::default() {
                            return;
                        }
                        let viewport = list_state_for_key.viewport_bounds().size.height;
                        let offset = list_state_for_key.scroll_px_offset_for_scrollbar();
                        let max_y = list_state_for_key.max_offset_for_scrollbar().y;
                        match ev.keystroke.key.as_str() {
                            "up" => list_state_for_key.set_offset_from_scrollbar(gpui::point(
                                offset.x,
                                (offset.y + gpui::px(36.)).min(gpui::Pixels::ZERO),
                            )),
                            "down" => list_state_for_key.set_offset_from_scrollbar(gpui::point(
                                offset.x,
                                (offset.y - gpui::px(36.)).max(-max_y),
                            )),
                            "pageup" => list_state_for_key.set_offset_from_scrollbar(gpui::point(
                                offset.x,
                                (offset.y + viewport).min(gpui::Pixels::ZERO),
                            )),
                            "pagedown" => list_state_for_key.set_offset_from_scrollbar(
                                gpui::point(offset.x, (offset.y - viewport).max(-max_y)),
                            ),
                            "home" => list_state_for_key.scroll_to(gpui::ListOffset {
                                item_ix: 0,
                                offset_in_item: gpui::Pixels::ZERO,
                            }),
                            "end" => list_state_for_key.scroll_to_end(),
                            _ => return,
                        }
                        window.refresh();
                        cx.stop_propagation();
                    })
                    .relative()
                    .w_full()
                    .h(list_height)
                    .child(
                        kit::virtual_list(
                            "import-submitted-list",
                            &list_state,
                            move |index, _, cx| {
                                view.update(cx, |this, cx| this.submitted_row(index, cx))
                                    .unwrap_or_else(|_| div().into_any_element())
                            },
                        )
                        .size_full()
                        .pr(kit::LIST_SCROLLBAR_GUTTER),
                    )
                    .child(kit::vertical_scrollbar(&list_state)),
            )
            .rounded(kit::RADIUS_INSET),
        ));
        if total > 1 {
            block = block.child(
                kit::progress(
                    "import-progress",
                    t(Key::ImportPaths, cx),
                    finished as f32 / total as f32,
                )
                .max_w_full(),
            );
        }
        if total > finished {
            block = block.child(muted("import-follow", Key::ImportFollow, cx));
        }
        block.child(
            row()
                .when_some(open, |el, id| {
                    el.child(kit::design_button(
                        "import-open",
                        t(Key::ImportOpen, cx),
                        ActionStyle {
                            variant: ActionVariant::Primary,
                            ..Default::default()
                        },
                        cx,
                        move |this, window, cx| {
                            if !this.page {
                                window.close_dialog(cx);
                            }
                            this.state
                                .update(cx, |state, cx| state.open_meeting(id.clone(), cx));
                        },
                    ))
                })
                .child(
                    kit::button(
                        "import-activity",
                        t(Key::NavActivity, cx),
                        true,
                        cx,
                        |this, window, cx| {
                            if !this.page {
                                window.close_dialog(cx);
                            }
                            this.state.update(cx, |state, cx| {
                                state.navigate(crate::state::Route::Activity, cx)
                            });
                        },
                    )
                    .outline(),
                ),
        )
    }
}

impl Render for ImportSheet {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let locale = i18n::locale(cx);
        let paths_stamp = (
            self.path_revision,
            self.info.is_some(),
            matches!(self.flow, Flow::Draft),
            locale,
        );
        if self.paths_list_keys != self.paths {
            // Structural splice preserves scroll position when removing a path
            // instead of jumping back to the top.
            let new_at: std::collections::HashMap<&PathBuf, usize> =
                self.paths.iter().enumerate().map(|(j, p)| (p, j)).collect();
            let mut kept: Vec<(usize, usize)> = Vec::new();
            for (i, key) in self.paths_list_keys.iter().enumerate() {
                if let Some(&j) = new_at.get(key)
                    && kept.last().is_none_or(|&(_, last)| j > last)
                {
                    kept.push((i, j));
                }
            }
            let mut end = (self.paths_list_keys.len(), self.paths.len());
            for &(i, j) in kept.iter().rev() {
                if (i + 1, j + 1) != end {
                    self.paths_list_state
                        .splice((i + 1)..end.0, end.1 - (j + 1));
                }
                end = (i, j);
            }
            if (0, 0) != end {
                self.paths_list_state.splice(0..end.0, end.1);
            }
            self.paths_list_keys = self.paths.clone();
            if self.paths_list_stamp != Some(paths_stamp) {
                self.paths_list_stamp = Some(paths_stamp);
                self.paths_list_state.remeasure();
            }
        } else if self.paths_list_stamp != Some(paths_stamp) {
            self.paths_list_stamp = Some(paths_stamp);
            self.paths_list_state.remeasure();
        }
        if let Flow::Submitted(ids) = &self.flow {
            let runs = self.runs.read(cx);
            let stamp = (runs.revision(), locale);
            if self.submitted_list_stamp != Some(stamp) {
                let next_ids: Vec<u64> = runs
                    .runs
                    .iter()
                    .filter(|run| ids.contains(&run.id))
                    .map(|run| run.id)
                    .collect();
                if self.submitted_list_ids != next_ids {
                    self.submitted_list_ids = next_ids;
                    self.submitted_list_state
                        .reset(self.submitted_list_ids.len());
                } else {
                    self.submitted_list_state.remeasure();
                }
                self.submitted_list_stamp = Some(stamp);
            }
        } else if !self.submitted_list_ids.is_empty() || self.submitted_list_stamp.is_some() {
            self.submitted_list_ids.clear();
            self.submitted_list_stamp = None;
            self.submitted_list_state.reset(0);
        }
        if !matches!(self.flow, Flow::Result { .. })
            && !self.result_find.read(cx).value().is_empty()
        {
            let input = self.result_find.clone();
            window.defer(cx, move |window, cx| {
                input.update(cx, |input, cx| input.set_value("", window, cx));
            });
        }
        let empty = self.paths.is_empty();
        let body = column()
            .w_full()
            .max_w(rems(37.5))
            .gap(rems(1.25))
            .when_some(self.notice, |el, (kind, key)| {
                el.child(kit::status_line("import-notice", kind, t(key, cx), cx))
            })
            .map(|body| match &self.flow {
                Flow::Draft if empty => body.child(self.empty(cx)),
                Flow::Draft => body.child(self.draft(cx)),
                Flow::Transcribing(_) => body.child(self.paths_list(cx)).child(
                    card(cx)
                        .child(kit::status_line(
                            "import-transcribing",
                            StatusKind::Pending,
                            t(Key::RecordSavingTranscribingEllipsis, cx),
                            cx,
                        ))
                        .child(muted("import-privacy", Key::ImportStaysHere, cx)),
                ),
                Flow::Result {
                    lines,
                    first,
                    find,
                    action,
                    ..
                } => body
                    .child(self.paths_list(cx))
                    .child(self.result(lines, *first, find, *action, cx)),
                Flow::Submitted(ids) => body
                    .child(self.paths_list(cx))
                    .child(self.submitted(ids, cx)),
            })
            .when(self.page && !self.recent.is_empty(), |el| {
                el.child(self.recent(cx))
            });
        div()
            .id("import-sheet")
            .role(Role::Group)
            .aria_label(self.heading(cx))
            .debug_selector(|| "import-sheet".into())
            .key_context("BroScribeImport")
            .track_focus(&self.focus)
            .capture_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                let editing =
                    this.title.focus_handle(cx).is_focused(window) || this.focus.is_focused(window);
                if ev.keystroke.key == "enter" && editing && !ev.keystroke.modifiers.modified() {
                    if this.paths.is_empty() {
                        this.pick(false, window, cx);
                    } else {
                        this.submit_and_focus_problem(window, cx);
                    }
                    cx.stop_propagation();
                }
            }))
            .when((self.page && !empty) || self.has_private_work(), |el| {
                el.on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                    if ev.keystroke.key == "escape" && !ev.keystroke.modifiers.modified() {
                        this.cancel_shortcut(window, cx);
                        cx.stop_propagation();
                    }
                }))
                .on_action(cx.listener(
                    |this, _: &gpui::base::actions::Cancel, window, cx| {
                        this.cancel_shortcut(window, cx);
                        cx.stop_propagation();
                    },
                ))
            })
            .on_action(cx.listener(|this, _: &SubmitImport, window, cx| {
                this.submit_and_focus_problem(window, cx);
                cx.stop_propagation();
            }))
            .on_drop(
                cx.listener(|this, paths: &gpui::ExternalPaths, window, cx| {
                    this.append_paths(dropped_paths(paths), window, cx);
                    cx.stop_propagation();
                }),
            )
            .flex()
            .flex_col()
            .flex_1()
            .size_full()
            .min_h_0()
            .min_w_0()
            .when(!self.page, |el| el.p(kit::SPACE_4))
            .child(
                kit::scroll_y("import-sheet-body")
                    .track_scroll(&self.body_scroll)
                    .debug_selector(|| "import-sheet-body".into())
                    .flex()
                    .flex_col()
                    .items_center()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .when(self.page, |el| el.px(kit::SPACE_6).py(kit::SPACE_8))
                    .child(body),
            )
            .when(!empty || !self.page, |el| {
                el.child(
                    div()
                        .flex()
                        .flex_col()
                        .items_center()
                        .flex_none()
                        .when(self.page, |el| el.px(kit::SPACE_6).pb(kit::SPACE_4))
                        .child(self.footer(cx).w_full().max_w(rems(37.5))),
                )
            })
    }
}
