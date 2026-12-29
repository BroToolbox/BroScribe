//! Hand a reviewed copy to an existing editor. Dropping the picker also
//! cancels its pending handoff, even if the same row is opened again.
use super::*;
use crate::ui::select::{OptionItem, Picker};
use crate::views::{actions::data::meeting_options, meeting::NotesDraft};
use broscribe_core::{
    Error, MeetingId,
    dictation::DictationStore,
    index::{Index, IndexDatabase},
};
use gpui::{AppContext as _, Task};
use std::sync::Arc;

pub(super) struct Draft {
    input: Arc<DictationEntry>,
    options: Arc<[OptionItem]>,
    meeting: Option<MeetingId>,
    loading: Option<Task<()>>,
    focus_picker: std::cell::Cell<bool>,
}

impl DictationView {
    pub(crate) fn cancel_draft(&mut self, cx: &mut Context<Self>) {
        if self.draft.take().is_some() {
            cx.notify();
        }
    }

    fn draft_current(&self, input: &DictationEntry, cx: &App) -> bool {
        let state = self.state.read(cx);
        let max = state.config().dictation.history_max;
        state.route() == &Route::Dictation
            && self.visit == Some(state.route_visit())
            && self.library == state.config().library
            && self.controller(cx).is_some_and(|ctl| {
                ctl.read(cx)
                    .recents()
                    .is_some_and(|rows| rows.iter().take(max.into()).any(|row| row == input))
            })
    }

    pub(super) fn drop_stale_draft(&mut self, cx: &App) {
        if self
            .draft
            .as_ref()
            .is_some_and(|draft| !self.draft_current(&draft.input, cx))
        {
            self.draft = None;
        }
    }

    fn choose_meeting(&mut self, input: &DictationEntry, cx: &mut Context<Self>) {
        if !self.draft_current(input, cx) || self.draft.is_some() {
            return;
        }
        let lib = self.state.read(cx).library().clone();
        let locale = i18n::locale(cx);
        let request = Arc::new(input.clone());
        let work = cx.background_spawn(async move {
            match Index::open_readonly(lib.root()) {
                Ok(index) => meeting_options(&index, locale),
                Err(error @ Error::NotFound(_)) => {
                    let health = Index::health(lib.root())?;
                    if health.database == IndexDatabase::NotNeeded && health.is_current() {
                        Ok(Arc::default())
                    } else {
                        Err(error)
                    }
                }
                Err(error) => Err(error),
            }
        });
        self.recent_issue = None;
        self.draft = Some(Draft {
            input: request.clone(),
            options: Arc::default(),
            meeting: None,
            focus_picker: std::cell::Cell::new(true),
            loading: Some(cx.spawn(async move |this, cx| {
                let options = work.await;
                let _ = this.update(cx, |this, cx| {
                    this.drop_stale_draft(cx);
                    let Some(draft) = this
                        .draft
                        .as_mut()
                        .filter(|d| Arc::ptr_eq(&d.input, &request))
                    else {
                        return;
                    };
                    match options {
                        Ok(options) if !options.is_empty() => {
                            draft.options = options;
                            draft.loading = None;
                        }
                        result => {
                            this.draft = None;
                            this.recent_issue = Some(if result.is_ok() {
                                Key::DictationDraftEmpty
                            } else {
                                Key::DictationDraftFailed
                            });
                        }
                    }
                    cx.notify();
                });
            })),
        });
        cx.notify();
    }

    fn open_draft(
        &mut self,
        input: &Arc<DictationEntry>,
        id: &MeetingId,
        action: bool,
        cx: &mut Context<Self>,
    ) {
        if !self.draft_current(input, cx) {
            return;
        }
        let Some(draft) = self.draft.as_mut().filter(|d| {
            Arc::ptr_eq(&d.input, input) && d.meeting.as_ref() == Some(id) && d.loading.is_none()
        }) else {
            return;
        };
        let state = self.state.read(cx);
        let store = DictationStore::new(&state.paths().data_dir);
        let lib = state.library().clone();
        let request = input.clone();
        let shown = input.clone();
        let id = id.clone();
        let work =
            cx.background_spawn(
                async move { store.meeting_draft(&lib, &id, &shown.id, Some(&shown)) },
            );
        draft.loading = Some(cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                this.drop_stale_draft(cx);
                if this
                    .draft
                    .as_ref()
                    .is_none_or(|d| !Arc::ptr_eq(&d.input, &request))
                {
                    return;
                }
                this.draft = None;
                let opened =
                    result
                        .map_err(|_| Key::DictationDraftFailed)
                        .and_then(|(target, entry)| {
                            this.state.update(cx, |state, cx| {
                                if action {
                                    let text = entry.action_draft(target.id.clone()).text;
                                    cx.emit(AppEvent::NewMeetingAction {
                                        meeting: target.id,
                                        line: Some(crate::state::ActionDraft { text, start: None }),
                                    });
                                    Ok(())
                                } else {
                                    NotesDraft::append(state, &target, &entry.text, cx)
                                }
                            })
                        });
                if let Err(key) = opened {
                    this.recent_issue = Some(key);
                    if let Some(ctl) = this.controller(cx) {
                        ctl.update(cx, |ctl, cx| ctl.refresh_recents(cx));
                    }
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    pub(super) fn draft_button(
        &self,
        index: usize,
        entry: &DictationEntry,
        cx: &Context<Self>,
    ) -> Option<Button> {
        if !entry.can_draft()
            || index >= usize::from(self.state.read(cx).config().dictation.history_max)
        {
            return None;
        }
        let input = entry.clone();
        let label = i18n::t(Key::DictationDraftOpen, cx);
        Some(
            kit::disable_action(
                Button::new(("dictation-draft", index))
                    .ghost()
                    .small()
                    .icon(crate::ui::icons::ADD)
                    .accessibility_label(label)
                    .tooltip(label),
                self.draft.is_some(),
                cx,
            )
            .on_click(cx.listener(move |this, _, _, cx| this.choose_meeting(&input, cx))),
        )
    }

    pub(super) fn draft_row(
        &self,
        index: usize,
        entry: &DictationEntry,
        cx: &Context<Self>,
    ) -> Option<gpui::Div> {
        let draft = self.draft.as_ref().filter(|d| *d.input == *entry)?;
        let mut area = kit::stack().w_full().min_w_0().gap(kit::SPACE_2);
        let mut buttons = div().flex().flex_wrap().items_center().gap(kit::SPACE_2);
        if draft.loading.is_some() {
            area = area.child(kit::status_line(
                ("dictation-draft-loading", index),
                StatusKind::Pending,
                i18n::t(Key::CommonLoading, cx),
                cx,
            ));
        } else {
            let input = draft.input.clone();
            area = area
                .child(
                    Picker::shared(
                        ("dictation-meeting", index),
                        i18n::t(Key::NavMeeting, cx),
                        draft.options.clone(),
                        draft.meeting.as_ref().map_or("", MeetingId::as_str),
                        cx,
                        move |this, value, _, cx| {
                            if let Some(d) = this
                                .draft
                                .as_mut()
                                .filter(|d| Arc::ptr_eq(&d.input, &input) && d.loading.is_none())
                            {
                                d.meeting = MeetingId::parse(value).ok();
                                cx.notify();
                            }
                        },
                    )
                    .placeholder(i18n::t(Key::DictationDraftChoose, cx))
                    .focus_on_mount(draft.focus_picker.replace(false)),
                )
                .child(
                    text_line(
                        ("dictation-draft-info", index),
                        Role::Label,
                        i18n::t(Key::DictationDraftHint, cx),
                    )
                    .whitespace_normal()
                    .text_role(TextRole::Caption)
                    .text_color(cx.theme().muted_foreground),
                );
            if let Some(id) = &draft.meeting {
                for (action, name, key) in [
                    (false, "dictation-draft-notes", Key::DictationDraftNotes),
                    (true, "dictation-draft-action", Key::DictationDraftAction),
                ] {
                    let id = id.clone();
                    let input = draft.input.clone();
                    buttons = buttons.child(kit::design_button(
                        (name, index),
                        i18n::t(key, cx),
                        ActionStyle::default(),
                        cx,
                        move |this, window, cx| {
                            this.focus.focus(window, cx);
                            this.open_draft(&input, &id, action, cx);
                        },
                    ));
                }
            }
        }
        let input = draft.input.clone();
        Some(area.child(buttons.child(kit::text_action(
            ("dictation-draft-cancel", index),
            i18n::t(Key::CommonCancel, cx),
            cx,
            move |this, window, cx| {
                if this
                    .draft
                    .as_ref()
                    .is_some_and(|d| Arc::ptr_eq(&d.input, &input))
                {
                    this.focus.focus(window, cx);
                    this.cancel_draft(cx);
                }
            },
        ))))
    }
}
