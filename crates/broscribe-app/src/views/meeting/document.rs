//! The meeting document and the user's saved, free-form notes.
use super::*;
use crate::ui::kit::Textarea;
use gpui::component::input::TextareaState;

/// In-memory only. Navigation must retain the old write fence along with the text.
#[derive(Clone, PartialEq)]
pub(crate) struct NotesDraft {
    root: PathBuf,
    text: String,
    baseline: String,
    revision: String,
}

// Keep weak handles only. A closed main window leaves its drafts in AppState.
struct OpenNotes {
    token: u64,
    state: gpui::WeakEntity<AppState>,
    editor: gpui::WeakEntity<MeetingView>,
}
impl gpui::Global for OpenNotes {}

pub(super) fn track_notes(state: &Entity<AppState>, token: u64, cx: &mut Context<MeetingView>) {
    let editor = cx.weak_entity();
    cx.set_global(OpenNotes {
        token,
        state: state.downgrade(),
        editor,
    });
}

/// The next meeting with unsaved notes or transcript line text.
pub(crate) fn pending_notes(cx: &App) -> Option<MeetingId> {
    let open = cx.try_global::<OpenNotes>()?;
    let state = open.state.upgrade()?;
    let state = state.read(cx);
    let editor = open.editor.upgrade();
    // A failed reload clears the meeting snapshot, not the live notes.
    // Until the first successful load the draft is still in AppState.
    let loaded = editor
        .as_ref()
        .map(|view| view.read(cx))
        .filter(|view| state.meeting_view_active(open.token) && view.notes.initialized());
    if let Some(view) = loaded
        && (view.notes.dirty(cx) || view.line_text_unsaved(cx))
    {
        return Some(view.meeting_id.clone());
    }
    state.pending_notes(loaded.map(|view| &view.meeting_id))
}

/// Preserve a dialog or handoff already in flight, before navigating and
/// again before presenting the deferred confirmation.
pub(crate) fn notes_exit_blocked(window: &mut Window, cx: &mut App) -> bool {
    if window.has_active_dialog(cx) {
        cx.activate(true);
        window.activate_window();
        struct NotesExitBlocked;
        window.push_notification(
            gpui::component::notification::Notification::new()
                .id::<NotesExitBlocked>()
                .content(|_, _, cx| {
                    kit::status_line_role(
                        "notes-exit-blocked",
                        StatusKind::Attention,
                        gpui::Role::Alert,
                        i18n::t(Key::PeopleStateWaitDialog, cx),
                        cx,
                    )
                    .into_any_element()
                }),
            cx,
        );
        return true;
    }
    false
}

/// Quit resolves one meeting at a time. Cancel leaves it open for review and save.
pub(crate) fn confirm_pending_notes(id: MeetingId, window: &mut Window, cx: &mut App) {
    if pending_notes(cx).as_ref() != Some(&id) || notes_exit_blocked(window, cx) {
        return;
    }
    let Some(open) = cx.try_global::<OpenNotes>() else {
        return;
    };
    let state = open.state.clone();
    let editor = open.editor.clone();
    let _ = editor.update(cx, |view, cx| {
        if view.meeting_id == id {
            view.focus_notes(window, cx);
        }
    });
    let target = editor
        .upgrade()
        .and_then(|view| {
            let view = view.read(cx);
            if view.meeting_id != id {
                return None;
            }
            view.data.as_ref()?.meeting.title.clone()
        })
        .filter(|title| !title.trim().is_empty())
        .map(|title| format!("{} ({})", title.trim(), id.as_str()))
        .unwrap_or_else(|| id.as_str().to_owned());
    kit::confirm_dialog(
        window.focused(cx).unwrap_or_else(|| cx.focus_handle()),
        window,
        cx,
        move |cx| {
            let mut spec = kit::ConfirmSpec::new(
                kit::confirm_line("notes-quit-title", i18n::t(Key::MeetingNotesQuit, cx)),
                "notes-quit",
                "notes-quit-actions",
                "notes-quit-cancel",
                kit::confirm_line("notes-quit-discard", i18n::t(Key::MeetingNotesDiscard, cx)),
            );
            spec.goes.push(kit::confirm_line(
                "notes-quit-detail",
                i18n::fmt(
                    Key::MeetingNotesUnsaved,
                    &[("meeting", target.as_str())],
                    cx,
                ),
            ));
            spec.cancel_key = Key::MeetingNotesReview;
            Some(spec)
        },
        |_, _| true,
        move |window, cx| {
            if pending_notes(cx).as_ref() != Some(&id) {
                return true;
            }
            let _ = editor.update(cx, |view, cx| {
                if view.meeting_id != id {
                    return;
                }
                if let Some(data) = &view.data {
                    view.notes.reset(&data.meeting, window, cx);
                } else {
                    view.notes.revert(window, cx);
                }
                if let Some(place) = &mut view.restore_place {
                    place.notes_draft = None;
                }
                view.finish_line_edit(false, window, cx);
                cx.notify();
            });
            let _ = state.update(cx, |state, _| {
                state.discard_notes_draft(&id);
                state.retain_line_drafts(&id, |_| false);
            });
            cx.defer(|cx| cx.dispatch_action(&crate::menu::QuitApp));
            true
        },
    );
}

pub(super) struct Notes {
    pub(super) input: Entity<TextareaState>,
    _subscription: Subscription,
    baseline: String,
    revision: String,
}

#[cfg(test)]
impl MeetingView {
    pub(crate) fn set_notes_for_test(
        &mut self,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.notes
            .input
            .update(cx, |input, cx| input.set_value(text.to_owned(), window, cx));
        cx.notify();
    }
}

impl Notes {
    pub(super) fn new(window: &mut Window, cx: &mut Context<MeetingView>) -> Self {
        let input = cx.new(|cx| TextareaState::new(window, cx));
        let subscription = cx.subscribe(&input, |view, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                view.edit_status.remove(&EditTarget::Notes);
                cx.notify();
            }
        });
        Self {
            input,
            _subscription: subscription,
            baseline: String::new(),
            revision: String::new(),
        }
    }

    pub(super) fn draft(&self, root: &Path, cx: &App) -> Option<NotesDraft> {
        self.dirty(cx).then(|| NotesDraft {
            root: root.to_owned(),
            text: self.input.read(cx).value().to_string(),
            baseline: self.baseline.clone(),
            revision: self.revision.clone(),
        })
    }

    pub(super) fn restore(
        &mut self,
        draft: NotesDraft,
        root: PathBuf,
        window: &mut Window,
        cx: &mut Context<MeetingView>,
    ) {
        if draft.root == root {
            self.baseline = draft.baseline;
            self.revision = draft.revision;
            self.input
                .update(cx, |input, cx| input.set_value(draft.text, window, cx));
        }
    }

    pub(super) fn initialized(&self) -> bool {
        !self.revision.is_empty()
    }

    pub(super) fn dirty(&self, cx: &App) -> bool {
        self.input.read(cx).value().as_str() != self.baseline
    }

    fn reset(&mut self, meeting: &Meeting, window: &mut Window, cx: &mut Context<MeetingView>) {
        self.revision = ops::notes_body_revision(meeting);
        self.baseline = meeting.notes_body.clone().unwrap_or_default();
        self.revert(window, cx);
    }

    fn revert(&self, window: &mut Window, cx: &mut Context<MeetingView>) {
        if self.dirty(cx) {
            self.input.update(cx, |input, cx| {
                input.set_value(self.baseline.clone(), window, cx)
            });
        }
    }

    // An external reload must never advance the revision underneath a draft.
    pub(super) fn sync(
        &mut self,
        meeting: &Meeting,
        window: &mut Window,
        cx: &mut Context<MeetingView>,
    ) {
        if !self.dirty(cx)
            || self.input.read(cx).value().as_str()
                == meeting.notes_body.as_deref().unwrap_or_default()
        {
            self.reset(meeting, window, cx);
        }
    }
}

impl MeetingView {
    pub(crate) fn focus_notes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let tab = if self.line_text_unsaved(cx) {
            MeetingTab::Transcript
        } else {
            MeetingTab::Notes
        };
        self.set_tab(tab, cx);
        if let Some(place) = self.restore_place.as_mut() {
            place.tab = tab;
        }
        if tab == MeetingTab::Transcript {
            self.detail_focus().clone().focus(window, cx);
        } else {
            self.notes.input.read(cx).focus_handle(cx).focus(window, cx);
        }
    }

    pub(super) fn document_tabs(&self, cx: &Context<Self>) -> Div {
        let options = self.visible_tabs();
        let selected = self.selected_tab();
        let tabs = kit::tabs_with_names(
            "meeting-tabs",
            i18n::t(Key::NavMeeting, cx),
            options.iter().map(|(tab, key)| {
                let name = i18n::t(*key, cx);
                if (*tab == MeetingTab::Notes && self.notes.dirty(cx))
                    || (*tab == MeetingTab::Transcript && self.line_text_unsaved(cx))
                {
                    (
                        format!("{name} •").into(),
                        format!(
                            "{name} · {}",
                            i18n::t(Key::SettingsSummariesInstructionsUnsaved, cx)
                        )
                        .into(),
                    )
                } else {
                    (name.into(), name.into())
                }
            }),
            selected,
            cx.listener(move |this, index: &usize, window, cx| {
                let tab = options[*index].0;
                this.set_tab(tab, cx);
                if tab == MeetingTab::Notes {
                    this.notes.input.read(cx).focus_handle(cx).focus(window, cx);
                }
                if tab == MeetingTab::Transcript && this.stacked {
                    this.place_transcript().scroll_to_reveal_item(0);
                }
            }),
            cx,
        );
        div()
            .flex()
            .flex_wrap()
            .gap(kit::SPACE_2)
            .px(if self.stacked {
                kit::SPACE_4
            } else {
                kit::DESK_PADDING
            })
            .child(kit::focus_target(tabs.min_w_0().max_w_full()))
            .when(
                self.data
                    .as_ref()
                    .is_some_and(|data| data.meeting.import_kind.is_meeting()),
                |row| {
                    row.child(
                        button(
                            "meeting-follow-up",
                            i18n::t(Key::MeetingFollowTitle, cx),
                            true,
                            cx,
                            Self::present_follow_up,
                        )
                        .track_focus(&self.follow_up_focus)
                        .small()
                        .ghost()
                        .ml_auto(),
                    )
                },
            )
    }

    pub(super) fn save_notes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy.is_some() {
            return;
        }
        let Some(saving) = self.notes.draft(self.state.read(cx).library().root(), cx) else {
            return;
        };
        let sent = saving.text.clone();
        // A released editor has already stashed its draft in AppState. Only
        // the exact draft we committed may be cleared by a late completion.
        let (written, saved) = futures::channel::oneshot::channel::<NotesDraft>();
        let state = self.state.downgrade();
        let meeting = self.meeting_id.clone();
        cx.spawn(async move |_, cx| {
            if let Ok(saved) = saved.await {
                let _ = state.update(cx, |state, cx| {
                    if state
                        .meeting_place(&meeting)
                        .and_then(|p| p.notes_draft)
                        .as_ref()
                        == Some(&saved)
                    {
                        state.discard_notes_draft(&meeting);
                        cx.notify();
                    }
                });
            }
        })
        .detach();
        let id = self.meeting_id.clone();
        let model = self.model_and_thresholds(cx).0;
        self.run_write_then(
            EditTarget::Notes,
            Key::MeetingWaitSave,
            window,
            cx,
            move |lib| {
                let result = ops::with_index(lib, |tx, index| {
                    ops::record_review_edit(tx, index, &model, |tx, index| {
                        ops::set_meeting_notes(
                            tx,
                            index,
                            &id,
                            Some(&saving.text),
                            Some(&saving.revision),
                        )
                    })
                })?;
                let _ = written.send(saving);
                Ok(result)
            },
            move |view, result, window, cx| match result {
                Ok((meeting, receipt)) => {
                    if view.notes.input.read(cx).value().as_str() == sent {
                        view.notes.reset(&meeting, window, cx);
                    }
                    view.remember_identity(EditTarget::Notes, MeetingEditKind::Notes, receipt);
                    Notice::Done(Key::MeetingNotesSaved)
                }
                Err(err) => Notice::failed(Key::MeetingNotesFailed, &err),
            },
        );
    }

    pub(super) fn notes_card(&self, cx: &Context<Self>) -> Stateful<Div> {
        let saving = matches!(self.busy, Some((EditTarget::Notes, _)));
        let dirty = self.notes.dirty(cx);
        let conflict = self.data.as_ref().is_some_and(|data| {
            self.notes.baseline != data.meeting.notes_body.as_deref().unwrap_or_default()
        });
        kit::desk_card("meeting-notes-card", cx)
            .debug_selector(|| "meeting-notes-card".into())
            .min_w_0()
            .min_h_0()
            .when(self.stacked, |card| {
                card.flex_none().h(rems(18.)).mx(kit::SPACE_4)
            })
            .when(!self.stacked, |card| card.flex_1())
            .p(kit::SPACE_3)
            .gap(kit::SPACE_2)
            .when(conflict, |card| {
                card.child(kit::status_line(
                    "meeting-notes-conflict",
                    StatusKind::Attention,
                    i18n::t(Key::MeetingNotesConflict, cx),
                    cx,
                ))
            })
            .child(
                Textarea::new(&self.notes.input)
                    .aria_label(i18n::t(Key::MeetingNotesTitle, cx))
                    .h_full()
                    .min_h_0()
                    .flex_1()
                    .disabled(saving),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap(kit::SPACE_2)
                    .when(self.data.is_none(), |row| {
                        row.child(
                            button(
                                "meeting-notes-copy",
                                i18n::t(Key::MenuEditCopy, cx),
                                true,
                                cx,
                                |this, _, cx| {
                                    let draft = this.notes.input.read(cx).value().to_string();
                                    cx.write_to_clipboard(ClipboardItem::new_string(draft));
                                    this.edit_status.insert(
                                        EditTarget::Notes,
                                        Notice::Done(Key::ActivityCopied),
                                    );
                                    cx.notify();
                                },
                            )
                            .small(),
                        )
                    })
                    .when(self.data.is_some(), |row| {
                        row.child(
                            button(
                                "meeting-notes-save",
                                i18n::t(Key::MeetingNotesSave, cx),
                                dirty && !conflict && self.busy.is_none(),
                                cx,
                                Self::save_notes,
                            )
                            .small(),
                        )
                    })
                    .child(
                        button(
                            "meeting-notes-discard",
                            i18n::t(
                                if conflict {
                                    Key::MeetingNotesReload
                                } else {
                                    Key::MeetingNotesDiscard
                                },
                                cx,
                            ),
                            (dirty || conflict) && !saving,
                            cx,
                            |this, window, cx| {
                                if let Some(data) = &this.data {
                                    this.notes.reset(&data.meeting, window, cx);
                                } else {
                                    this.notes.revert(window, cx);
                                    this.state.update(cx, |state, _| {
                                        state.discard_notes_draft(&this.meeting_id)
                                    });
                                }
                                this.edit_status.remove(&EditTarget::Notes);
                                cx.notify();
                            },
                        )
                        .small()
                        .ghost(),
                    ),
            )
            .children(self.edit_line(&EditTarget::Notes, "meeting-notes-status", cx))
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::type_in_line;
    use super::*;
    use broscribe_core::config::{ReadingSize, ThemeChoice};

    #[gpui::test]
    fn unsaved_notes_block_exit_and_outlive_recent_positions(cx: &mut gpui::TestAppContext) {
        let (meeting, visual, app, _dir) =
            super::super::tests::open_edited_in_shell(cx, |m, _| m.notes_body = None);
        let id = meeting.update_in(visual, |v, w, cx| {
            v.set_tab(MeetingTab::Notes, cx);
            v.notes
                .input
                .update(cx, |i, cx| i.set_value("Synthetic private changes", w, cx));
            v.meeting_id.clone()
        });
        visual.update(|window, cx| {
            assert_eq!(pending_notes(cx), Some(id.clone()));
            confirm_pending_notes(id.clone(), window, cx);
        });
        visual.run_until_parked();
        kit::dialog_gate::click(visual, "notes-quit-cancel", gpui::Role::Button);
        visual.run_until_parked();
        assert_eq!(visual.update(|_, cx| pending_notes(cx)), Some(id.clone()));
        // A failed refresh must not hide a draft from Quit or discard it
        // when the user leaves this meeting to check another one.
        meeting.update_in(visual, |v, w, cx| {
            v.apply_load(
                v.load_generation,
                Err(Error::Internal("synthetic read failure".into())),
                w,
                cx,
            );
            assert!(v.data.is_none());
        });
        kit::dialog_gate::draw(visual);
        assert!(visual.debug_bounds("meeting-notes-card").is_some());
        assert_eq!(visual.update(|_, cx| pending_notes(cx)), Some(id.clone()));
        drop(meeting);
        app.update(visual, |state, cx| state.navigate(Route::Today, cx));
        visual.run_until_parked();
        app.update(visual, |state, _| {
            let mut place = state.meeting_place(&id).unwrap();
            assert!(place.notes_draft.take().is_some());
            for n in 100..125 {
                state.remember_meeting_place(
                    MeetingId::parse(&format!("m-{n:06}")).unwrap(),
                    place.clone(),
                );
            }
            assert_eq!(state.pending_notes(None), Some(id.clone()));
        });
        assert_eq!(visual.update(|_, cx| pending_notes(cx)), Some(id));
    }

    #[gpui::test]
    fn document_matrix_keeps_each_pane_reachable(cx: &mut gpui::TestAppContext) {
        let (meeting, visual, app, _dir) = super::super::tests::open_edited_in_shell(cx, |_, _| {});
        for width in [880., 1280.] {
            for size in [ReadingSize::Standard, ReadingSize::Largest] {
                super::super::tests::shell_text_size(&app, visual, size);
                for (height, mode) in [(420., ThemeChoice::Light), (800., ThemeChoice::Dark)] {
                    kit::resize(visual, width, height);
                    for locale in Locale::ALL {
                        // Exercise all translations where wrapping is most constrained.
                        if locale != Locale::EnUs
                            && (size != ReadingSize::Largest || height != 420.)
                        {
                            continue;
                        }
                        visual.update(|_, cx| {
                            crate::ui::theme::apply_theme_choice(mode, cx);
                            i18n::apply_locale(locale, cx);
                        });
                        let mut header_position = None;
                        for (tab, id) in [
                            (MeetingTab::Overview, "meeting-about"),
                            (MeetingTab::Transcript, "transcript-rows"),
                            (MeetingTab::Notes, "meeting-notes-card"),
                            (MeetingTab::Speakers, "meeting-rail"),
                        ] {
                            meeting.update(visual, |view, cx| view.set_tab(tab, cx));
                            kit::dialog_gate::draw(visual);
                            let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
                            for control in ["tab-0", "tab-1", "tab-2"] {
                                assert_eq!(tree.read(tree.find(control)).0, "Tab");
                            }
                            if height == 420. {
                                assert!(meeting.read_with(visual, |view, _| view.stacked));
                                assert_eq!(tree.read(tree.find("tab-3")).0, "Tab");
                                let origin = visual.debug_bounds("meeting-header").unwrap().origin;
                                assert_eq!(
                                    origin,
                                    *header_position.get_or_insert(origin),
                                    "{width} {size:?} {locale:?} {tab:?}"
                                );
                            }
                            if tab == MeetingTab::Transcript {
                                assert!(!tree.all("transcript").is_empty());
                                if height == 420. {
                                    assert!(
                                        visual.debug_bounds("transcript-list").unwrap().size.height
                                            > gpui::px(80.)
                                    );
                                }
                                continue;
                            }
                            let bounds = visual.debug_bounds(id).unwrap();
                            assert!(
                                bounds.left() >= gpui::px(0.)
                                    && bounds.right() <= gpui::px(width + 1.)
                                    && bounds.size.height > gpui::px(80.),
                                "{width} {size:?} {mode:?} {locale:?} {tab:?} {bounds:?}"
                            );
                        }
                    }
                }
            }
        }
        kit::resize(visual, 880., 720.);
        visual.update(|_, cx| i18n::apply_locale(Locale::EnUs, cx));
        meeting.update_in(visual, |view, w, cx| {
            view.set_tab(MeetingTab::Notes, cx);
            view.notes
                .input
                .update(cx, |input, cx| input.set_value("Synthetic edit", w, cx));
        });
        kit::assert_tab_region(
            visual,
            "Notes at Largest",
            "notes-scroll",
            &["Save notes", "Discard edits"],
        );
    }

    #[gpui::test]
    fn reopening_keeps_the_main_tab_shown_beside_the_rail(cx: &mut gpui::TestAppContext) {
        let (meeting, visual, app, _dir) = super::super::tests::open_edited_in_shell(cx, |_, _| {});
        let id = meeting.update(visual, |view, cx| {
            view.set_tab(MeetingTab::Overview, cx);
            view.meeting_id.clone()
        });
        kit::dialog_gate::click(visual, "speaker-details-1", gpui::Role::Button);
        drop(meeting);
        app.update(visual, |state, cx| state.navigate(Route::Today, cx));
        visual.run_until_parked();
        app.update(visual, |state, cx| state.navigate(Route::meeting(id), cx));
        visual.run_until_parked();
        kit::dialog_gate::draw(visual);
        assert!(visual.debug_bounds("meeting-about").is_some());
    }

    #[gpui::test]
    fn a_narrow_meeting_left_on_speakers_reopens_there(cx: &mut gpui::TestAppContext) {
        let (meeting, visual, app, _dir) = super::super::tests::open_edited_in_shell(cx, |_, _| {});
        kit::resize(visual, 900., 900.);
        kit::dialog_gate::draw(visual);
        let id = meeting.update(visual, |view, cx| {
            assert!(view.stacked);
            view.set_tab(MeetingTab::Speakers, cx);
            view.meeting_id.clone()
        });
        drop(meeting);
        app.update(visual, |state, cx| state.navigate(Route::Today, cx));
        visual.run_until_parked();
        // A meeting can load before its page is first measured. Until then
        // the window alone looks wide enough for both panes.
        let reopened =
            visual.update(|window, cx| cx.new(|cx| MeetingView::new(app, id, window, cx)));
        visual.run_until_parked();
        reopened.update_in(visual, |view, window, cx| {
            assert!(view.data.is_some());
            view.prepare_render(window, cx);
            assert!(!view.stacked);
            view.content_size = Some(gpui::size(gpui::px(700.), gpui::px(900.)));
            view.prepare_render(window, cx);
            assert!(view.stacked);
            assert_eq!(view.tab, MeetingTab::Speakers);
        });
    }

    #[gpui::test]
    fn typed_line_text_outlives_the_meeting_view_and_holds_quit(cx: &mut gpui::TestAppContext) {
        let (meeting, visual, app, _dir) = super::super::tests::open_edited_in_shell(cx, |_, _| {});
        type_in_line(&meeting, visual, 0, "Synthetic correction");
        let id = meeting.read_with(visual, |view, _| view.meeting_id.clone());
        drop(meeting);
        app.update(visual, |state, cx| state.navigate(Route::Today, cx));
        visual.run_until_parked();
        assert_eq!(visual.update(|_, cx| pending_notes(cx)), Some(id.clone()));

        app.update(visual, |state, cx| {
            state.navigate(Route::meeting(id.clone()), cx)
        });
        visual.run_until_parked();
        let meeting = visual.update(|_, cx| cx.global::<OpenNotes>().editor.upgrade().unwrap());
        kit::dialog_gate::click(visual, "line-draft-edit-0", gpui::Role::Button);
        meeting.read_with(visual, |view, cx| {
            let edit = view.line_edit.as_ref().unwrap().text().unwrap();
            assert_eq!(
                edit.textarea.read(cx).value().as_str(),
                "Synthetic correction"
            );
        });

        // The words changed elsewhere: the text can be copied, not saved over them.
        let lib = app.read_with(visual, |state, _| state.library().clone());
        let mut changed = lib.load_meeting(&id).unwrap();
        changed.segments[0].text = "Changed elsewhere".into();
        lib.write(|tx| tx.save_meeting(&changed)).unwrap();
        meeting.update_in(visual, |view, window, cx| view.reload(window, cx));
        visual.run_until_parked();
        kit::dialog_gate::click(visual, "line-draft-copy-0", gpui::Role::Button);
        let copied = visual.read_from_clipboard().and_then(|item| item.text());
        assert_eq!(copied.as_deref(), Some("Synthetic correction"));
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert!(tree.all("line-draft-edit-0").is_empty());

        // Text typed over the new words is kept beside it.
        type_in_line(&meeting, visual, 0, "Newer text");
        meeting.update(visual, |view, cx| {
            view.set_tab(MeetingTab::Overview, cx);
            view.set_tab(MeetingTab::Transcript, cx);
        });
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert_eq!(tree.all("line-draft-edit-1").len(), 1);
        assert_eq!(tree.all("line-draft-copy-0").len(), 1);

        visual.update(|window, cx| confirm_pending_notes(id.clone(), window, cx));
        visual.run_until_parked();
        kit::dialog_gate::click(visual, "notes-quit-discard", gpui::Role::Button);
        assert_eq!(visual.update(|_, cx| pending_notes(cx)), None);
    }

    #[gpui::test]
    fn line_text_discarded_on_a_failed_load_stays_discarded(cx: &mut gpui::TestAppContext) {
        let (meeting, visual, app, _dir) = super::super::tests::open_edited_in_shell(cx, |_, _| {});
        type_in_line(&meeting, visual, 0, "Synthetic correction");
        let id = meeting.read_with(visual, |view, _| view.meeting_id.clone());
        drop(meeting);
        let lib = app.read_with(visual, |state, _| state.library().clone());
        let path = lib.meeting_dir(&id).unwrap().join("meeting.json");
        let go = |visual: &mut gpui::VisualTestContext, route: Route| {
            app.update(visual, |state, cx| state.navigate(route, cx));
            visual.run_until_parked();
        };
        go(visual, Route::Today);
        let saved = std::fs::read(&path).unwrap();
        std::fs::write(&path, "{").unwrap();
        go(visual, Route::meeting(id.clone()));
        kit::dialog_gate::click(visual, "line-draft-discard-0", gpui::Role::Button);
        assert_eq!(visual.update(|_, cx| pending_notes(cx)), None);
        go(visual, Route::Today);
        assert_eq!(visual.update(|_, cx| pending_notes(cx)), None);

        std::fs::write(&path, saved).unwrap();
        go(visual, Route::meeting(id));
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert!(!tree.all("transcript").is_empty());
        assert!(tree.all("line-draft-row-0").is_empty());
    }

    #[gpui::test]
    fn notes_saved_after_leaving_clear_only_the_submitted_draft(cx: &mut gpui::TestAppContext) {
        for (next, conflict) in [(None, false), (Some("Later edit"), false), (None, true)] {
            let (meeting, visual, app, _dir) =
                super::super::tests::open_edited_in_shell(cx, |_, _| {});
            let id = meeting.read_with(visual, |v, _| v.meeting_id.clone());
            let lib = app.read_with(visual, |state, _| state.library().clone());
            if conflict {
                lib.write(|tx| {
                    let mut m = tx.load_meeting(&id)?;
                    m.notes_body = Some("External edit".into());
                    tx.save_meeting(&m)
                })
                .unwrap();
            }
            meeting.update_in(visual, |view, window, cx| {
                view.set_notes_for_test("Submitted", window, cx);
                view.save_notes(window, cx);
                if let Some(text) = next {
                    view.set_notes_for_test(text, window, cx);
                }
            });
            drop(meeting);
            app.update(visual, |state, cx| state.navigate(Route::Today, cx));
            kit::dialog_gate::draw(visual);
            assert_eq!(visual.update(|_, cx| pending_notes(cx)), Some(id.clone()));
            visual.run_until_parked();
            let draft = app.read_with(visual, |state, _| {
                state.meeting_place(&id).unwrap().notes_draft
            });
            assert_eq!(
                draft.as_ref().map(|d| d.text.as_str()),
                next.or(conflict.then_some("Submitted"))
            );
            assert_eq!(
                lib.load_meeting(&id).unwrap().notes_body.as_deref(),
                Some(if conflict {
                    "External edit"
                } else {
                    "Submitted"
                })
            );
        }
    }

    #[gpui::test]
    fn a_line_saved_after_leaving_the_meeting_is_not_unsaved(cx: &mut gpui::TestAppContext) {
        let (meeting, visual, app, _dir) =
            super::super::tests::open_edited_in_shell(cx, |meeting, _| {
                for segment in &mut meeting.segments[..2] {
                    segment.text = "Yes".into();
                    segment.speaker = Some(crate::views::person_picker::fixtures::sid(1));
                }
            });
        let lib = app.read_with(visual, |state, _| state.library().clone());
        let id = meeting.read_with(visual, |view, _| view.meeting_id.clone());
        let words = || {
            let meeting = lib.load_meeting(&id).unwrap();
            [0, 1].map(|ix| meeting.segments[ix].text.clone())
        };
        let pending =
            |visual: &mut gpui::VisualTestContext| visual.update(|_, cx| pending_notes(cx));
        // Saves the open line and leaves before the write has started.
        let save_and_leave = |meeting: Entity<MeetingView>,
                              visual: &mut gpui::VisualTestContext| {
            let gone = meeting.downgrade();
            meeting.update_in(visual, |view, window, cx| {
                view.submit_transcript_text_edit(window, cx)
            });
            drop(meeting);
            app.update(visual, |state, cx| state.navigate(Route::Today, cx));
            kit::dialog_gate::draw(visual);
            assert!(gone.upgrade().is_none());
            assert_eq!(pending(visual), Some(id.clone()));
        };

        type_in_line(&meeting, visual, 0, "Yes");
        save_and_leave(meeting, visual);
        assert_eq!(words(), ["Yes", "Yes"]);
        visual.run_until_parked();
        assert_eq!(words(), ["Yes", ""]);
        assert_eq!(pending(visual), None);
        app.update(visual, |state, cx| {
            state.navigate(Route::meeting(id.clone()), cx)
        });
        visual.run_until_parked();
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert!(!tree.all("transcript").is_empty());
        assert!(tree.all("line-draft-row-0").is_empty());

        // A refused write saved nothing, so its text stays.
        let meeting = visual.update(|_, cx| cx.global::<OpenNotes>().editor.upgrade().unwrap());
        type_in_line(&meeting, visual, 0, "Refused");
        let mut changed = lib.load_meeting(&id).unwrap();
        changed.segments[0].text = "Changed elsewhere".into();
        lib.write(|tx| tx.save_meeting(&changed)).unwrap();
        save_and_leave(meeting, visual);
        visual.run_until_parked();
        assert_eq!(words()[0], "Changed elsewhere");
        assert_eq!(pending(visual), Some(id.clone()));
    }
}
