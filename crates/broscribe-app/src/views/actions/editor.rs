//! Inline manual action form and checked owner/deadline corrections for summary rows.

use broscribe_core::index::{ActionItem, ActionSource};
use broscribe_core::manual_actions::{self, Create};
use broscribe_core::{MeetingId, PersonId, ops};
use chrono::{Days, Local, NaiveDate};
use gpui::component::input::{InputEvent, InputState};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, AppContext as _, Context, Entity, InteractiveElement as _, IntoElement, KeyDownEvent,
    ParentElement as _, Role, Styled as _, Subscription, Window, div, rems,
};
use gpui::{StatefulInteractiveElement as _, component::Disableable as _};

use super::filter_picker::FilterPicker;
use super::{ActionsView, Pane, data, key_id};
use crate::i18n::{self, Key};
use crate::ui::select::{OptionItem, Picker};
use crate::ui::{kit, text_line};

pub(super) struct Editor {
    shown: Option<ActionItem>,
    previous_outcome: Option<(kit::StatusKind, Key)>,
    opener: gpui::FocusHandle,
    pub(super) text: Entity<InputState>,
    owner: Option<PersonId>,
    unlinked_owner: bool,
    default_owner: bool,
    meeting: Option<MeetingId>,
    // Keep an explicit relative choice until submit. Without a choice,
    // an existing item's date stays fixed even across a local day change.
    preset: Option<Key>,
    _input: Subscription,
}

impl Editor {
    pub(super) fn initial_owner(&mut self, catalog: &data::Catalog) {
        if self.default_owner {
            self.owner = catalog
                .people
                .iter()
                .find(|p| p.is_self)
                .map(|p| p.id.clone());
            self.default_owner = false;
        }
    }

    fn manual(&self) -> bool {
        self.shown
            .as_ref()
            .is_none_or(|item| item.source == ActionSource::Manual)
    }

    fn fields(&self, today: NaiveDate, cx: &App) -> Result<Create, Key> {
        let due = deadline(
            self.preset,
            self.shown.as_ref().and_then(|item| item.due),
            today,
        );
        let text = self.text.read(cx).value().trim().to_owned();
        if self.manual()
            && (text.is_empty()
                || text.chars().count() > 4096
                || text.chars().any(broscribe_core::names::is_name_control))
        {
            return Err(Key::ActionsTextRequired);
        }
        if let Some(item) = &self.shown
            && (!self.manual() || item.text == text)
            && self.owner == item.owner_person_id
            && (item.owner_person_id.is_some() || self.unlinked_owner == item.owner.is_some())
            && due == item.due
            && self.meeting == item.meeting_id
        {
            return Err(Key::ActionsNoChanges);
        }
        Ok(Create {
            text,
            owner: self.owner.clone(),
            meeting_id: self.meeting.clone(),
            due,
        })
    }
}

fn deadline(preset: Option<Key>, stored: Option<NaiveDate>, today: NaiveDate) -> Option<NaiveDate> {
    presets(today)
        .into_iter()
        .find(|(key, _)| Some(*key) == preset)
        .map_or(stored, |(_, date)| date)
}

fn presets(today: NaiveDate) -> [(Key, Option<NaiveDate>); 5] {
    let sunday = data::week_end(today);
    [
        (Key::FormatToday, Some(today)),
        (Key::FormatTomorrow, today.succ_opt()),
        (Key::ActionsThisWeek, Some(sunday)),
        (Key::ActionsNextWeek, Some(sunday + Days::new(7))),
        (Key::ActionsNoDue, None),
    ]
}

impl ActionsView {
    // Cancel restores the last write notice, even if a refresh finished while editing.
    pub(super) fn last_write_notice(&mut self) -> &mut Option<(kit::StatusKind, Key)> {
        self.editor
            .as_mut()
            .map_or(&mut self.outcome, |editor| &mut editor.previous_outcome)
    }

    // On entry from a meeting the retained page may still have the people
    // from an earlier visit. Wait for the current catalog before choosing Me.
    fn editor_catalog(&self, cx: &App) -> Option<&data::Catalog> {
        let revision = Self::revisions(self.state.read(cx));
        self.results
            .as_ref()
            .filter(|_| self.results_revision == Some(revision))
            .map(|r| r.catalog.as_ref())
    }

    pub(super) fn begin(
        &mut self,
        shown: Option<ActionItem>,
        meeting: Option<MeetingId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.write.is_some() {
            self.outcome = Some((kit::StatusKind::Pending, Key::ActionsWaitForSave));
            cx.notify();
            return;
        }
        if let Some(editor) = &self.editor {
            editor.text.update(cx, |input, cx| input.focus(window, cx));
            self.outcome = Some((kit::StatusKind::Attention, Key::ActionsFinishEdit));
            cx.notify();
            return;
        }
        self.pane = Pane::Actions;
        let previous_outcome = self.outcome.take();
        let text =
            cx.new(|cx| InputState::new(window, cx).placeholder(i18n::t(Key::ActionsWhat, cx)));
        if let Some(item) = &shown {
            text.update(cx, |input, cx| {
                input.set_value(item.text.clone(), window, cx)
            });
        }
        let input = cx.subscribe_in(&text, window, |this, _, event, window, cx| match event {
            InputEvent::PressEnter { .. } => this.submit(window, cx),
            InputEvent::Change => cx.notify(),
            _ => {}
        });
        // The row menu restores its trigger before dispatching Edit. A
        // Meeting command navigates away from its original button, so return
        // to the equivalent toolbar action on this page.
        let opener = if shown.is_some() {
            window
                .focused(cx)
                .unwrap_or_else(|| self.panes[Pane::Actions.slot()].focus.clone())
        } else {
            self.new_action_focus.clone()
        };
        let mut editor = Editor {
            opener,
            previous_outcome,
            text,
            preset: shown.is_none().then_some(Key::ActionsThisWeek),
            owner: shown.as_ref().and_then(|item| item.owner_person_id.clone()),
            unlinked_owner: shown
                .as_ref()
                .is_some_and(|item| item.owner.is_some() && item.owner_person_id.is_none()),
            default_owner: shown.is_none(),
            meeting: meeting.or_else(|| shown.as_ref().and_then(|item| item.meeting_id.clone())),
            shown,
            _input: input,
        };
        if let Some(catalog) = self.editor_catalog(cx) {
            editor.initial_owner(catalog);
        }
        editor.text.update(cx, |input, cx| input.focus(window, cx));
        self.editor = Some(editor);
        cx.notify();
    }

    fn cancel_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.write.is_none()
            && let Some(editor) = self.editor.take()
        {
            self.outcome = editor.previous_outcome;
            editor.opener.focus(window, cx);
            cx.notify();
        }
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.write.is_some() || self.editor_catalog(cx).is_none() || self.read_error.is_some() {
            return;
        }
        let Some(editor) = &self.editor else { return };
        let Ok(fields) = editor.fields(Local::now().date_naive(), cx) else {
            return;
        };
        let shown = editor.shown.clone();
        let clear_unlinked = !editor.unlinked_owner;
        let success = if shown.is_none() {
            Key::ActionsAdded
        } else {
            Key::ActionsUpdated
        };
        self.change(success, window, cx, move |lib| {
            data::save_fields(lib, shown.as_ref(), fields, clear_unlinked)
        });
    }

    fn change(
        &mut self,
        success: Key,
        window: &mut Window,
        cx: &mut Context<Self>,
        change: impl FnOnce(&broscribe_core::Library) -> broscribe_core::Result<()> + Send + 'static,
    ) {
        if self.write.is_some() {
            return;
        }
        let lib = self.state.read(cx).library().clone();
        self.outcome = Some((kit::StatusKind::Pending, Key::CommonSaving));
        let job = cx.background_spawn(async move { change(&lib) });
        self.write = Some(cx.spawn_in(window, async move |weak, cx| {
            let result = job.await;
            let _ = weak.update_in(cx, |this, window, cx| {
                this.write = None;
                match result {
                    Ok(()) => {
                        // Keep the edited row in reach even if sorting or
                        // changing its meeting moved it. Never reuse a
                        // previous selection for an add or a deletion.
                        let updated = this.editor.take().and_then(|editor| {
                            editor.shown.map(|item| {
                                super::Selection::Action(data::Key {
                                    meeting: editor.meeting,
                                    id: item.action_id,
                                })
                            })
                        });
                        this.reveal_after_edit = this.active && updated.is_some();
                        this.panes[Pane::Actions.slot()].selected = updated;
                        this.undo = None;
                        this.outcome = Some((kit::StatusKind::Done, success));
                        this.library_changed(cx);
                    }
                    Err(error) => this.failed(&error, cx),
                }
                if this.active && this.editor.is_none() {
                    if this.pane == Pane::Actions
                        && this.results.as_ref().is_some_and(|results| {
                            results.actions.len() > usize::from(success == Key::ActionsDeleted)
                        })
                    {
                        this.panes[this.pane.slot()].focus.focus(window, cx);
                    } else {
                        this.focus_words(window, cx);
                    }
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    pub(super) fn confirm_delete(
        &mut self,
        item: &ActionItem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(expected) = item.revision.clone() else {
            return;
        };
        if self.editor.is_some() || self.write.is_some() {
            return;
        }
        let id = item.action_id.clone();
        let text = item.text.clone();
        let view = cx.weak_entity();
        let opener = window
            .focused(cx)
            .unwrap_or_else(|| self.panes[Pane::Actions.slot()].focus.clone());
        kit::confirm_dialog(
            opener,
            window,
            cx,
            move |cx| {
                let mut spec = kit::ConfirmSpec::new(
                    kit::confirm_line("action-delete-title", i18n::t(Key::ActionsDeleteTitle, cx)),
                    "action-delete-body",
                    "action-delete-footer",
                    "action-delete-cancel",
                    kit::confirm_line(
                        "action-delete-confirm",
                        i18n::t(Key::ActionsDeleteConfirm, cx),
                    ),
                );
                spec.goes
                    .push(kit::confirm_line("action-delete-text", text.clone()));
                spec.stays.push(kit::confirm_line(
                    "action-delete-stays",
                    i18n::t(Key::ActionsDeleteStays, cx),
                ));
                Some(spec)
            },
            |_, _| true,
            move |window, cx| {
                let id = id.clone();
                let expected = expected.clone();
                let _ = view.update(cx, |this, cx| {
                    this.change(Key::ActionsDeleted, window, cx, move |lib| {
                        ops::with_index(lib, |tx, index| {
                            manual_actions::delete(tx, index, &id, &expected)
                        })
                        .map(drop)
                    });
                });
                true
            },
        );
    }

    pub(super) fn editor_form(&self, editor: &Editor, cx: &Context<Self>) -> impl IntoElement {
        let t = |key| i18n::t(key, cx);
        let busy = self.write.is_some();
        let catalog = self.editor_catalog(cx);
        let owner = t(Key::ActionsOwner);
        let mut owners = catalog.map(|c| c.owners.clone()).unwrap_or_default();
        let unlinked = key_id(Key::ActionsNoOwner);
        let mut chosen = editor.owner.as_ref().map_or("", PersonId::as_str);
        if editor.unlinked_owner
            && let Some(label) = editor.shown.as_ref().and_then(|item| item.owner.as_ref())
        {
            chosen = &unlinked;
            owners = std::iter::once(OptionItem::new(chosen, label.clone()))
                .chain(owners.iter().cloned())
                .collect();
        }
        let today = Local::now().date_naive();
        let choices = presets(today);
        let stored = editor.shown.as_ref().and_then(|item| item.due);
        let mut dates: Vec<_> = choices
            .iter()
            .map(|(key, _)| OptionItem::new(key_id(*key), t(*key)))
            .collect();
        let selected = editor
            .preset
            .or_else(|| {
                choices
                    .iter()
                    .find(|(_, date)| *date == stored)
                    .map(|entry| entry.0)
            })
            .unwrap_or(Key::ActionsDue);
        if selected == Key::ActionsDue
            && let Some(date) = stored
        {
            dates.push(OptionItem::new(
                key_id(selected),
                crate::ui::format::due_in(self.locale, date, today, false).0,
            ));
        }
        let reason = if busy {
            Some(Key::CommonSaving)
        } else if self.read_error.is_some() {
            Some(Key::ActionsCheckLibrary)
        } else if catalog.is_none() {
            Some(Key::ActionsLoading)
        } else {
            editor.fields(today, cx).err()
        };
        let editing = editor.shown.is_some();
        let title = t(if editing {
            Key::ActionsEdit
        } else {
            Key::ActionsNew
        });
        div()
            .id("actions-editor")
            .key_context("ActionEditor")
            .role(Role::Group)
            .aria_label(title)
            .flex()
            .flex_col()
            .flex_none()
            .gap(kit::SPACE_2)
            .px(kit::SPACE_4)
            .py(kit::SPACE_3)
            .on_action(
                cx.listener(|this, _: &gpui::base::actions::Cancel, window, cx| {
                    this.cancel_editor(window, cx);
                }),
            )
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" && !event.keystroke.modifiers.modified() {
                    this.cancel_editor(window, cx);
                    cx.stop_propagation();
                }
            }))
            .when(!editor.manual(), |form| {
                form.child(
                    text_line(
                        "action-edit-summary",
                        Role::Label,
                        t(Key::ActionsSummaryCorrection),
                    )
                    .whitespace_normal(),
                )
            })
            .child(
                kit::Input::new(&editor.text)
                    .aria_label(t(Key::ActionsWhat))
                    .disabled(busy)
                    .readonly(!editor.manual()),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(kit::SPACE_2)
                    .child(FilterPicker {
                        id: "action-edit-owner",
                        label: owner,
                        placeholder: t(Key::ActionsNoOwner),
                        options: owners,
                        selected: chosen.into(),
                        clearable: true,
                        disabled: busy || catalog.is_none(),
                        view: cx.weak_entity(),
                        choose: |this, value, cx| {
                            if let Some(editor) = &mut this.editor {
                                editor.owner = PersonId::parse(value).ok();
                                editor.default_owner = false;
                                editor.unlinked_owner = value == key_id(Key::ActionsNoOwner);
                                cx.notify();
                            }
                        },
                    })
                    .child(
                        div().w(rems(12.)).max_w_full().child(
                            Picker::new(
                                "action-edit-due",
                                t(Key::ActionsDue),
                                dates,
                                key_id(selected),
                                cx,
                                move |this, value, _, cx| {
                                    if let Some(editor) = &mut this.editor {
                                        let chosen =
                                            choices.iter().find(|entry| key_id(entry.0) == value);
                                        editor.preset = chosen.map(|entry| entry.0);
                                        cx.notify();
                                    }
                                },
                            )
                            .compact()
                            .searchable(false)
                            .disabled(busy),
                        ),
                    )
                    .when(editor.manual(), |row| {
                        row.child(FilterPicker {
                            id: "action-edit-meeting",
                            label: t(Key::NavMeeting),
                            placeholder: t(Key::ActionsNoMeeting),
                            options: catalog.map(|c| c.meetings.clone()).unwrap_or_default(),
                            selected: editor.meeting.as_ref().map_or("", MeetingId::as_str).into(),
                            clearable: true,
                            disabled: busy || catalog.is_none(),
                            view: cx.weak_entity(),
                            choose: |this, value, cx| {
                                if let Some(editor) = &mut this.editor {
                                    editor.meeting = MeetingId::parse(value).ok();
                                    cx.notify();
                                }
                            },
                        })
                    })
                    .child(div().flex_1())
                    .child(
                        kit::design_button(
                            "action-cancel",
                            t(Key::CommonCancel),
                            kit::ActionStyle {
                                variant: kit::ActionVariant::Ghost,
                                ..Default::default()
                            },
                            cx,
                            Self::cancel_editor,
                        )
                        .disabled(busy),
                    )
                    .child(kit::design_button(
                        "action-save",
                        t(if editing {
                            Key::ActionsSave
                        } else {
                            Key::ActionsAdd
                        }),
                        kit::ActionStyle {
                            variant: kit::ActionVariant::Primary,
                            disabled_reason: reason.map(|key| t(key).into()),
                            ..Default::default()
                        },
                        cx,
                        Self::submit,
                    )),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn local_due_presets_end_on_sunday_even_when_the_week_crosses_years() {
        let sunday = NaiveDate::from_ymd_opt(2026, 12, 27).unwrap();
        let dates = |day| presets(day).map(|(_, date)| date);
        let next = NaiveDate::from_ymd_opt(2027, 1, 3).unwrap();
        assert_eq!(
            dates(sunday),
            [
                Some(sunday),
                sunday.succ_opt(),
                Some(sunday),
                Some(next),
                None
            ]
        );
        let monday = sunday.succ_opt().unwrap();
        assert_eq!(
            deadline(Some(Key::ActionsThisWeek), None, monday),
            Some(next)
        );
        assert_eq!(
            deadline(Some(Key::FormatToday), Some(sunday), monday),
            Some(monday)
        );
        assert_eq!(deadline(None, Some(sunday), monday), Some(sunday));
        assert_eq!(
            deadline(Some(Key::ActionsNoDue), Some(sunday), monday),
            None
        );
    }
}
