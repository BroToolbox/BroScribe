//! The meeting document and the user's saved, free-form notes.
use super::*;
use crate::dictation::{Origin, Phase, TemporaryText};
use crate::ui::kit::Textarea;
use gpui::component::input::TextareaState;

/// In-memory only. Navigation must retain the old write fence along with the text.
#[derive(Clone, PartialEq)]
pub(crate) struct NotesDraft {
    root: PathBuf,
    text: String,
    baseline: String,
    revision: String,
    /// Byte offset of a pending append, for a single Undo in the reopened editor.
    append_from: Option<usize>,
}

impl NotesDraft {
    /// Keep the original write fence even if another editor has since saved.
    pub(crate) fn append(
        state: &mut AppState,
        meeting: &Meeting,
        words: &str,
        cx: &mut Context<AppState>,
    ) -> std::result::Result<(), Key> {
        let id = &meeting.id;
        if state.has_meeting_editor(id) {
            return Err(Key::DictationDraftEditing);
        }
        let mut place = state
            .meeting_place(id)
            .unwrap_or(crate::state::MeetingPlace {
                tab: MeetingTab::Notes,
                notes_draft: None,
                playback_s: 0.,
                transcript: Default::default(),
                overview: Default::default(),
            });
        let root = state.library().root();
        let draft = place.notes_draft.get_or_insert_with(|| {
            let baseline = meeting.notes_body.clone().unwrap_or_default();
            Self {
                root: root.to_owned(),
                text: baseline.clone(),
                baseline,
                revision: ops::notes_body_revision(meeting),
                append_from: None,
            }
        });
        if draft.root != root {
            return Err(Key::DictationDraftFailed);
        }
        draft.append_from = Some(draft.text.len());
        draft.text = ops::append_note_draft(&draft.text, words);
        ops::normalize_notes_body(&draft.text).map_err(|_| Key::DictationDraftInvalid)?;
        place.tab = MeetingTab::Notes;
        state.remember_meeting_place(id.clone(), place);
        state.open_meeting(id.clone(), cx);
        Ok(())
    }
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
    _subscriptions: Vec<Subscription>,
    /// Keep a finished dictation while the input method commits a word.
    pending: Option<String>,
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

fn recording_busy(daemon: &crate::daemon::DaemonClient) -> bool {
    daemon.record_start_pending() || daemon.panel.recording.is_some()
}

impl Notes {
    pub(super) fn new(
        state: &Entity<AppState>,
        token: u64,
        window: &mut Window,
        cx: &mut Context<MeetingView>,
    ) -> Self {
        let input = cx.new(|cx| TextareaState::new(window, cx));
        let subscription = cx.subscribe(&input, |view, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                view.edit_status.remove(&EditTarget::Notes);
                cx.notify();
            }
        });
        let mut subscriptions = vec![subscription];
        if let Some(controller) = state.read(cx).dictation().cloned() {
            let owner = cx.entity_id();
            subscriptions.push(cx.on_release(move |view, cx| view.cancel_note(owner, cx)));
            // The local capture indicator lives in Notes, with no floating popup.
            subscriptions.push(
                cx.observe_window_activation(window, move |view, window, cx| {
                    if !window.is_window_active()
                        && view
                            .note_session(cx)
                            .is_some_and(|s| matches!(s.phase, Phase::Arming | Phase::Listening))
                    {
                        view.interrupt_note(cx);
                    }
                }),
            );
            if let Some(daemon) = state.read(cx).daemon().cloned() {
                let mut recording = recording_busy(daemon.read(cx));
                subscriptions.push(cx.observe(&daemon, move |view, _, cx| {
                    let current = view.recording(cx);
                    if recording != current {
                        recording = current;
                        if view.notes_visible() {
                            cx.notify();
                        }
                    }
                }));
            }
            let mut last_failure = None;
            subscriptions.push(cx.observe(&controller, move |view, ctl, cx| {
                if view.notes_visible() {
                    if let Some(session) = ctl.read(cx).session()
                        && session.origin == Origin::Temporary(owner)
                        && let Phase::Failed(error) = session.phase
                        && last_failure != Some(session.serial)
                        && error != crate::dictation::Failure::TemporaryIncomplete
                    {
                        last_failure = Some(session.serial);
                        let key = crate::views::dictation::popup::failure_key(error);
                        view.edit_status
                            .insert(EditTarget::Notes, Notice::Failure(key));
                    }
                    cx.notify();
                }
            }));
            subscriptions.push(cx.observe_in(&input, window, move |view, _, window, cx| {
                if view.notes.pending.is_some() && view.state.read(cx).meeting_view_active(token) {
                    view.append_pending_note(window, cx);
                }
            }));
            subscriptions.push(cx.subscribe_in(
                &controller,
                window,
                move |view, _, result: &TemporaryText, window, cx| {
                    if result.owner != owner
                        || !view.notes_visible()
                        || !view.state.read(cx).meeting_view_active(token)
                    {
                        return;
                    }
                    if result.incomplete
                        || result.target_blocked
                        || result.text.trim().is_empty()
                        || view.data.is_none()
                    {
                        view.edit_status.insert(
                            EditTarget::Notes,
                            Notice::Attention(Key::MeetingNotesInterrupted),
                        );
                        cx.notify();
                    } else {
                        view.notes.pending = Some(result.text.clone());
                        view.append_pending_note(window, cx);
                    }
                },
            ));
        }
        Self {
            input,
            _subscriptions: subscriptions,
            pending: None,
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
            append_from: None,
        })
    }

    pub(super) fn restore(
        &mut self,
        mut draft: NotesDraft,
        root: PathBuf,
        window: &mut Window,
        cx: &mut Context<MeetingView>,
    ) -> bool {
        if draft.root == root {
            self.baseline = draft.baseline;
            self.revision = draft.revision;
            self.input.update(cx, |input, cx| {
                let suffix = draft.append_from.map(|end| draft.text.split_off(end));
                input.set_value(draft.text, window, cx);
                if let Some(suffix) = suffix {
                    let end = input.value().len();
                    input.set_selected_range(end..end, cx);
                    input.insert(suffix, window, cx);
                }
            });
            return draft.append_from.is_some();
        }
        false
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

    fn append_pending_note(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.notes.input.read(cx).is_composing() {
            return;
        }
        let Some(words) = self.notes.pending.take() else {
            return;
        };
        let current = self.notes.input.read(cx).value();
        let end = current.len();
        let mut text = ops::append_note_draft(current.as_str(), &words);
        // Unlike a Recent entry, this result has no other copy. Keep even
        // oversized text editable and enforce the limit when saving.
        let notice = if ops::normalize_notes_body(&text).is_ok() {
            Notice::Done(Key::MeetingNotesDictated)
        } else {
            Notice::Attention(Key::MeetingNotesInvalid)
        };
        self.notes.input.update(cx, |input, cx| {
            let previous = input.selections();
            input.set_selected_range(end..end, cx);
            input.insert(text.split_off(end), window, cx);
            if previous.len() > 1
                || previous
                    .first()
                    .is_some_and(|(range, _)| *range != (end..end))
            {
                input.set_selections(previous, cx);
            }
        });
        // The input's Change event clears old notices.
        cx.defer_in(window, move |view, _, cx| {
            view.edit_status.insert(EditTarget::Notes, notice);
            cx.notify();
        });
    }

    fn note_session<'a>(&self, cx: &'a Context<Self>) -> Option<&'a crate::dictation::Session> {
        self.state
            .read(cx)
            .dictation()?
            .read(cx)
            .session()
            .filter(|s| s.is_active() && s.origin == Origin::Temporary(cx.entity_id()))
    }

    pub(super) fn note_serial(&self, cx: &Context<Self>) -> Option<u64> {
        self.note_session(cx).map(|s| s.serial)
    }

    pub(crate) fn interrupt_note(&mut self, cx: &mut Context<Self>) {
        let interrupted = self.note_serial(cx).is_some() || self.notes.pending.is_some();
        self.cancel_note(cx.entity_id(), cx);
        if interrupted {
            self.edit_status.insert(
                EditTarget::Notes,
                Notice::Attention(Key::MeetingNotesInterrupted),
            );
            cx.notify();
        }
    }

    pub(super) fn cancel_note(&mut self, owner: gpui::EntityId, cx: &mut App) {
        self.notes.pending = None;
        if let Some(ctl) = self.state.read(cx).dictation().cloned()
            && ctl
                .read(cx)
                .session()
                .is_some_and(|s| s.origin == Origin::Temporary(owner))
        {
            ctl.update(cx, |ctl, cx| ctl.cancel(cx));
        }
    }

    pub(super) fn recording(&self, cx: &App) -> bool {
        self.state
            .read(cx)
            .daemon()
            .is_some_and(|daemon| recording_busy(daemon.read(cx)))
    }

    fn note_controls(&self, cx: &Context<Self>) -> Option<Div> {
        let controller = self.state.read(cx).dictation()?.read(cx);
        let active = self.note_session(cx);
        let serial = active.map(|s| s.serial);
        let recording = self.recording(cx);
        let enabled = active.map_or(
            !recording
                && !controller.is_active()
                && self.busy.is_none()
                && self.notes.pending.is_none(),
            |s| s.phase != Phase::Writing,
        );
        let label = if active.is_some() {
            Key::DictationStop
        } else {
            Key::MeetingNotesDictate
        };
        let owner = cx.entity_id();
        Some(
            div()
                .flex()
                .flex_wrap()
                .gap(kit::SPACE_2)
                .child(
                    button(
                        "meeting-notes-dictate",
                        i18n::t(label, cx),
                        enabled,
                        cx,
                        move |view, window, cx| {
                            if !view.notes_visible() || view.note_serial(cx) != serial {
                                return;
                            }
                            let Some(ctl) = view.state.read(cx).dictation().cloned() else {
                                return;
                            };
                            if serial.is_some() {
                                ctl.update(cx, |ctl, cx| ctl.finish(cx));
                            } else if view.data.is_some()
                                && view.busy.is_none()
                                && view.notes.pending.is_none()
                                && !view.recording(cx)
                                && !ctl.read(cx).is_active()
                            {
                                view.edit_status.remove(&EditTarget::Notes);
                                view.notes.input.read(cx).focus_handle(cx).focus(window, cx);
                                ctl.update(cx, |ctl, cx| ctl.start_note(owner, cx));
                            }
                        },
                    )
                    .small(),
                )
                .when_some(active, |row, session| {
                    row.child(
                        button(
                            "meeting-notes-cancel",
                            i18n::t(Key::CommonCancel, cx),
                            true,
                            cx,
                            move |view, window, cx| {
                                if view.note_serial(cx) == serial {
                                    view.cancel_note(owner, cx);
                                    view.notes.input.read(cx).focus_handle(cx).focus(window, cx);
                                }
                            },
                        )
                        .small()
                        .ghost(),
                    )
                    .child(crate::views::dictation::live_status(session, cx))
                })
                .when(recording && active.is_none(), |row| {
                    row.child(kit::status_line(
                        "meeting-notes-wait",
                        StatusKind::Info,
                        i18n::t(Key::MeetingNotesWait, cx),
                        cx,
                    ))
                }),
        )
    }

    pub(super) fn save_notes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy.is_some() || self.note_serial(cx).is_some() || self.notes.pending.is_some() {
            return;
        }
        let Some(saving) = self.notes.draft(self.state.read(cx).library().root(), cx) else {
            return;
        };
        if ops::normalize_notes_body(&saving.text).is_err() {
            self.edit_status
                .insert(EditTarget::Notes, Notice::Failure(Key::MeetingNotesInvalid));
            cx.notify();
            return;
        }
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
        let dictating = self.note_serial(cx).is_some() || self.notes.pending.is_some();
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
                        row.children(self.note_controls(cx)).child(
                            button(
                                "meeting-notes-save",
                                i18n::t(Key::MeetingNotesSave, cx),
                                dirty && !conflict && self.busy.is_none() && !dictating,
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
                            (dirty || conflict) && !saving && !dictating,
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
    fn meeting_drafts_keep_typed_notes_and_local_capture_out_of_history(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::dictation::link::{LinkCommand, LinkEvent};
        use crate::test_support::{
            FakeOverlay, attach_dictation, click_id, dictation_state, recent_entry,
        };
        use broscribe_core::dictation::{DictationId, DictationStage, DictationStore};
        use broscribe_ipc::dictation::{DictationEvent, DictationMode, DictationText};
        let dir = tempfile::tempdir().unwrap();
        let app = dictation_state(cx, dir.path(), |c| {
            c.dictation.sound_enabled = false;
            c.dictation.translate =
                broscribe_core::dictation_config::DictationTranslateMode::Language("fr".into());
        });
        let (lib, store) = app.read_with(cx, |s, _| {
            (
                s.library().clone(),
                DictationStore::new(&s.paths().data_dir),
            )
        });
        let id = crate::views::person_picker::fixtures::seed(&lib).meeting;
        let mut entry = recent_entry("Check the draft.", None, None);
        entry.stage = Some(DictationStage::Finished);
        store
            .append(entry, None, broscribe_core::schema::now())
            .unwrap();
        let fakes = attach_dictation(&app, std::rc::Rc::new(FakeOverlay::default()), cx);
        app.update(cx, |s, cx| s.open_meeting(id.clone(), cx));
        let (main, v) = crate::ui::u56_tests::root_shell(&app, cx);
        kit::resize(v, 1440., 1100.);
        main.read_with(v, |m, _| m.meeting_view().unwrap().clone())
            .update_in(v, |view, w, cx| {
                view.set_tab(MeetingTab::Notes, cx);
                view.set_notes_for_test("Typed.", w, cx);
            });
        app.update(v, |s, cx| s.navigate(Route::Dictation, cx));
        v.run_until_parked();
        click_id(v, "dictation-draft-0");
        let trigger = v.update(|window, cx| {
            crate::ui::a11y_tree::draw_and_read(window, cx);
            gpui::base::test_support::snapshots(window)
                .into_iter()
                .find(|node| {
                    node.path()
                        .last()
                        .is_some_and(|id| id.to_string() == "input")
                        && node
                            .path()
                            .iter()
                            .any(|id| id.to_string() == "dictation-meeting-0")
                })
                .expect("meeting picker")
                .bounds()
                .center()
        });
        v.simulate_click(trigger, Default::default());
        v.run_until_parked();
        v.simulate_input("Synthetic sync");
        v.run_until_parked();
        v.simulate_keystrokes("down enter");
        v.run_until_parked();
        click_id(v, "dictation-draft-notes-0");
        let view = main.read_with(v, |m, _| m.meeting_view().unwrap().clone());
        view.update_in(v, |view, window, cx| {
            assert!(
                view.notes
                    .input
                    .read(cx)
                    .focus_handle(cx)
                    .is_focused(window)
            );
            assert_eq!(view.tab(), MeetingTab::Notes);
            assert_eq!(
                view.notes.input.read(cx).value().as_str(),
                "Typed.\nCheck the draft."
            );
        });
        click_id(v, "meeting-notes-dictate");
        assert!(!fakes.monitor.emit(broscribe_platform::HotkeyAction::Cancel));
        let start = fakes.link.starts.lock().unwrap()[0].clone();
        assert_eq!(start.mode, DictationMode::Literal);
        assert!(!start.verify_target);
        assert!(!start.emit_partials);
        assert!(start.target_app.is_none() && start.translate_to.is_none() && !start.ai_rewrite);
        assert!(
            fakes
                .link
                .temporary
                .load(std::sync::atomic::Ordering::Relaxed)
        );
        let dictation_id = DictationId::generate();
        let (sender, _) = fakes.link.session();
        sender
            .unbounded_send(LinkEvent::Started(dictation_id.clone()))
            .unwrap();
        v.run_until_parked();
        click_id(v, "meeting-notes-dictate");
        view.update_in(v, |view, window, cx| {
            view.notes.input.update(cx, |input, cx| {
                input.focus_handle(cx).focus(window, cx);
                input.set_selected_range(2..2, cx);
            });
        });
        // Leaving after Stop must not throw away the only copy of the result.
        v.deactivate_window();
        assert!(!fakes.monitor.emit(broscribe_platform::HotkeyAction::Cancel));
        sender
            .unbounded_send(LinkEvent::Dictation(DictationEvent::TemporaryResult {
                dictation_id,
                result: Box::new(DictationText {
                    asr_model: None,
                    text: "Local words.".into(),
                    original_text: None,
                    source_language: None,
                    target_language: None,
                    ai_rewritten: false,
                }),
                rewrite_review: None,
                incomplete_reason: None,
            }))
            .unwrap();
        v.run_until_parked();
        view.read_with(v, |view, cx| {
            assert_eq!(view.notes.input.read(cx).selected_range(), 2..2);
            assert!(matches!(
                view.edit_status.get(&EditTarget::Notes),
                Some(Notice::Done(Key::MeetingNotesDictated))
            ));
            assert_eq!(
                view.notes.input.read(cx).value().as_str(),
                "Typed.\nCheck the draft.\nLocal words."
            )
        });
        v.update(|window, _| window.activate_window());
        v.run_until_parked();
        for expected in ["Typed.\nCheck the draft.", "Typed."] {
            v.dispatch_action(gpui::component::input::Undo);
            v.run_until_parked();
            view.read_with(v, |view, cx| {
                assert_eq!(view.notes.input.read(cx).value().as_str(), expected)
            });
        }
        // A blocked transformation is never a completed literal note.
        let result = TemporaryText {
            owner: view.entity_id(),
            id: DictationId::generate(),
            text: "After.".into(),
            original: None,
            incomplete: false,
            target_blocked: false,
        };
        fakes.controller.update(v, |_, cx| {
            cx.emit(TemporaryText {
                target_blocked: true,
                ..result.clone()
            });
        });
        v.run_until_parked();
        view.read_with(v, |view, cx| {
            assert_eq!(view.notes.input.read(cx).value().as_str(), "Typed.");
        });
        // A result cannot replace the marked word or disappear during composition.
        use gpui::EntityInputHandler as _;
        let input = view.read_with(v, |view, _| view.notes.input.clone());
        input.update_in(v, |input, window, cx| {
            input.set_selected_range(0..0, cx);
            input.replace_and_mark_text_in_range(None, "e", None, window, cx);
        });
        fakes.controller.update(v, |_, cx| cx.emit(result));
        v.run_until_parked();
        input.update_in(v, |input, window, cx| {
            assert!(input.is_composing());
            input.replace_text_in_range(None, "é", window, cx);
        });
        v.run_until_parked();
        input.read_with(v, |input, _| {
            assert_eq!(input.value().as_str(), "éTyped.\nAfter.")
        });
        view.update_in(v, |view, window, cx| {
            let typed = input.read(cx).value().to_string();
            view.notes.pending = Some("x".repeat(ops::NOTES_BODY_MAX_BYTES));
            view.append_pending_note(window, cx);
            assert!(input.read(cx).value().len() > ops::NOTES_BODY_MAX_BYTES);
            view.save_notes(window, cx);
            assert!(matches!(
                view.edit_status.get(&EditTarget::Notes),
                Some(Notice::Failure(Key::MeetingNotesInvalid))
            ));
            view.set_notes_for_test(&typed, window, cx);
        });
        // The speakers rail can be selected while Notes is still visible.
        view.update(v, |view, cx| view.set_tab(MeetingTab::Speakers, cx));
        v.run_until_parked();
        click_id(v, "meeting-notes-dictate");
        let capturing = |v: &mut gpui::VisualTestContext| {
            fakes.controller.read_with(v, |ctl, _| ctl.is_active())
        };
        assert!(capturing(v));
        v.simulate_keystrokes("escape");
        v.run_until_parked();
        assert!(!capturing(v));
        v.update(|window, cx| assert!(input.read(cx).focus_handle(cx).is_focused(window)));
        click_id(v, "meeting-notes-dictate");
        assert!(capturing(v));
        v.deactivate_window();
        assert!(!capturing(v));
        v.update(|window, _| window.activate_window());
        v.run_until_parked();
        // Stop while the connection is still opening must withdraw the start.
        click_id(v, "meeting-notes-dictate");
        click_id(v, "meeting-notes-dictate");
        assert_eq!(fakes.link.session().1, [LinkCommand::Cancel]);
        assert!(!capturing(v));
        click_id(v, "meeting-notes-dictate");
        click_id(v, "meeting-notes-cancel");
        v.update(|window, cx| assert!(input.read(cx).focus_handle(cx).is_focused(window)));
        click_id(v, "meeting-notes-dictate");
        assert!(capturing(v));
        main.update_in(v, |main, window, cx| {
            main.open_settings_with_follow_up(
                Some(crate::state::SettingsPage::General),
                true,
                crate::views::settings::SettingsPageFollowUp::None,
                window,
                cx,
            );
        });
        v.run_until_parked();
        assert!(!capturing(v));
        view.read_with(v, |view, _| {
            assert!(matches!(
                view.edit_status.get(&EditTarget::Notes),
                Some(Notice::Attention(Key::MeetingNotesInterrupted))
            ));
        });
        assert!(lib.load_meeting(&id).unwrap().notes_body.is_none());
    }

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
