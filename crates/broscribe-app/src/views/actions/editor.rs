//! Inline manual action form and checked owner/deadline corrections for summary rows.

use std::cell::RefCell;
use std::rc::Rc;

use broscribe_core::index::{ActionItem, ActionSource, week_end};
use broscribe_core::manual_actions::{self, Create};
use broscribe_core::{MeetingId, PersonId, ops};
use chrono::{Days, Local, NaiveDate};
use gpui::component::ActiveTheme as _;
use gpui::component::input::{InputEvent, InputState};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, AppContext as _, Context, Entity, Focusable as _, InteractiveElement as _, IntoElement,
    KeyDownEvent, ParentElement as _, Role, Styled as _, Subscription, Window, div, rems,
};
use gpui::{StatefulInteractiveElement as _, component::Disableable as _};

use super::{ActionsView, Pane, data, key_id};
use crate::i18n::{self, Key};
use crate::state::ActionDraft;
use crate::ui::kit::{DateField, DateFieldEvent, DateSelection};
use crate::ui::select::{OptionItem, Picker};
use crate::ui::type_scale::{TextRole, TextRoleExt as _};
use crate::ui::{Spoken as _, format};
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
    /// Start of the transcript line a new action comes from.
    at_s: Option<f64>,
    // Keep an explicit relative choice until submit. Without one, or with
    // Choose a date, the day in `date` stays fixed across a local day change.
    pub(super) preset: Option<Key>,
    pub(super) date: Entity<DateField>,
    pub(super) due_focus: Rc<RefCell<Option<gpui::FocusHandle>>>,
    _subscriptions: [Subscription; 2],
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

    pub(super) fn fields(&self, today: NaiveDate, cx: &App) -> Result<Create, Key> {
        let due = deadline(self.preset, self.date.read(cx).date(cx).start(), today);
        let text = self.text.read(cx).value().trim().to_owned();
        if self.manual()
            && (text.is_empty()
                || text.chars().count() > manual_actions::MAX_TEXT
                || text.chars().any(broscribe_core::names::is_name_control))
        {
            return Err(Key::ActionsTextRequired);
        }
        if self.preset == Some(Key::MeetingActionChooseDate) && due.is_none() {
            return Err(Key::MeetingActionChooseDate);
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
            at_s: self.at_s,
            due,
        })
    }
}

fn deadline(preset: Option<Key>, fixed: Option<NaiveDate>, today: NaiveDate) -> Option<NaiveDate> {
    presets(today)
        .into_iter()
        .find(|(key, _)| Some(*key) == preset)
        .map_or(fixed, |(_, date)| date)
}

fn presets(today: NaiveDate) -> [(Key, Option<NaiveDate>); 5] {
    let sunday = week_end(today);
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
        line: Option<ActionDraft>,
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
        self.set_pane(Pane::Actions);
        let previous_outcome = self.outcome.take();
        let text =
            cx.new(|cx| InputState::new(window, cx).placeholder(i18n::t(Key::ActionsWhat, cx)));
        let words = shown.as_ref().map(|item| &item.text);
        if let Some(words) = words.or(line.as_ref().map(|line| &line.text)) {
            text.update(cx, |input, cx| input.set_value(words.clone(), window, cx));
        }
        let input = cx.subscribe_in(&text, window, |this, _, event, window, cx| match event {
            InputEvent::PressEnter { .. } => this.submit(window, cx),
            InputEvent::Change => cx.notify(),
            _ => {}
        });
        let date = cx.new(|cx| {
            let mut date = DateField::single(
                "action-edit-date",
                i18n::t(Key::ActionsDue, cx),
                i18n::t(Key::MeetingActionChooseDate, cx),
                window,
                cx,
            );
            let due = shown.as_ref().and_then(|item| item.due);
            date.set_date(DateSelection::Single(due), window, cx);
            date
        });
        let picked = cx.subscribe_in(
            &date,
            window,
            |this, date, _: &DateFieldEvent, window, cx| {
                if let Some(editor) = &mut this.editor {
                    if date.read(cx).date(cx).start().is_some() {
                        // Even a day a preset names stays in the field.
                        editor.preset = Some(Key::MeetingActionChooseDate);
                    } else {
                        // Clear removes the field: the picker takes over.
                        editor.preset = Some(Key::ActionsNoDue);
                        if let Some(focus) = editor.due_focus.borrow().as_ref() {
                            focus.focus(window, cx);
                        }
                    }
                }
                cx.notify();
            },
        );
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
        let defaults = shown.is_none() && line.as_ref().is_none_or(|draft| draft.start.is_some());
        let mut editor = Editor {
            opener,
            previous_outcome,
            text,
            preset: defaults.then_some(Key::ActionsThisWeek),
            owner: shown.as_ref().and_then(|item| item.owner_person_id.clone()),
            unlinked_owner: shown
                .as_ref()
                .is_some_and(|item| item.owner.is_some() && item.owner_person_id.is_none()),
            default_owner: defaults,
            at_s: line.and_then(|line| line.start),
            meeting: meeting.or_else(|| shown.as_ref().and_then(|item| item.meeting_id.clone())),
            shown,
            date,
            due_focus: Rc::default(),
            _subscriptions: [input, picked],
        };
        if let Some(catalog) = self.editor_catalog(cx) {
            editor.initial_owner(catalog);
        }
        editor.text.update(cx, |input, cx| input.focus(window, cx));
        self.editor = Some(editor);
        cx.notify();
    }

    pub(super) fn cancel_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.write.is_none()
            && let Some(editor) = self.editor.take()
        {
            self.outcome = editor.previous_outcome;
            editor.opener.focus(window, cx);
            cx.notify();
        }
    }

    /// Escape closes an open calendar, back to its button, before the form.
    fn escape(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(editor) = &self.editor
            && editor.date.update(cx, |date, cx| date.close(window, cx))
        {
            editor.date.focus_handle(cx).focus(window, cx);
        } else {
            self.cancel_editor(window, cx);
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
        editor.date.update(cx, |date, cx| date.close(window, cx));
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
        let stored = editor.date.read(cx).date(cx).start();
        let dates = choices
            .iter()
            .map(|(key, _)| *key)
            .chain([Key::MeetingActionChooseDate])
            .map(|key| OptionItem::new(key_id(key), t(key)))
            .collect();
        let selected = editor
            .preset
            .or_else(|| {
                choices
                    .iter()
                    .find(|(_, date)| *date == stored)
                    .map(|entry| entry.0)
            })
            .unwrap_or(Key::MeetingActionChooseDate);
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
                    this.escape(window, cx);
                }),
            )
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" && !event.keystroke.modifiers.modified() {
                    this.escape(window, cx);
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
                    .child(
                        Picker::shared(
                            "action-edit-owner",
                            owner,
                            owners,
                            chosen,
                            cx,
                            |this, value, _, cx| {
                                if let Some(editor) = &mut this.editor {
                                    editor.owner = PersonId::parse(value).ok();
                                    editor.default_owner = false;
                                    editor.unlinked_owner = value == key_id(Key::ActionsNoOwner);
                                    cx.notify();
                                }
                            },
                        )
                        .clearable(t(Key::ActionsNoOwner))
                        .fit_content()
                        .disabled(busy || catalog.is_none()),
                    )
                    .child(
                        div().w(rems(12.)).max_w_full().child(
                            Picker::new(
                                "action-edit-due",
                                t(Key::ActionsDue),
                                dates,
                                key_id(selected),
                                cx,
                                move |this, value, window, cx| {
                                    if let Some(editor) = &mut this.editor {
                                        // A preset removes the field.
                                        editor.date.update(cx, |date, cx| date.close(window, cx));
                                        let chosen =
                                            choices.iter().find(|entry| key_id(entry.0) == value);
                                        if chosen.is_none() {
                                            // Start from the deadline in effect.
                                            let today = Local::now().date_naive();
                                            editor.date.update(cx, |date, cx| {
                                                let due = deadline(
                                                    editor.preset,
                                                    date.date(cx).start(),
                                                    today,
                                                );
                                                date.set_date(
                                                    DateSelection::Single(due),
                                                    window,
                                                    cx,
                                                );
                                                date.open(window, cx);
                                            });
                                        }
                                        editor.preset = Some(
                                            chosen.map_or(Key::MeetingActionChooseDate, |entry| {
                                                entry.0
                                            }),
                                        );
                                        cx.notify();
                                    }
                                },
                            )
                            .track_control_focus(editor.due_focus.clone())
                            .compact()
                            .searchable(false)
                            .disabled(busy),
                        ),
                    )
                    .when(selected == Key::MeetingActionChooseDate, |row| {
                        // The field has no disabled state: only its date
                        // stays while a save runs.
                        if busy {
                            let date = editor.date.read(cx).shown_label(cx);
                            row.child(text_line("action-edit-date-saving", Role::Label, date))
                        } else {
                            row.child(editor.date.clone())
                        }
                    })
                    .when(editor.manual(), |row| {
                        row.child(
                            Picker::shared(
                                "action-edit-meeting",
                                t(Key::NavMeeting),
                                catalog.map(|c| c.meetings.clone()).unwrap_or_default(),
                                editor.meeting.as_ref().map_or("", MeetingId::as_str),
                                cx,
                                |this, value, _, cx| {
                                    if let Some(editor) = &mut this.editor {
                                        let next = MeetingId::parse(value).ok();
                                        if editor.meeting != next {
                                            editor.meeting = next;
                                            editor.at_s = None;
                                        }
                                        cx.notify();
                                    }
                                },
                            )
                            .clearable(t(Key::ActionsNoMeeting))
                            .fit_content()
                            .disabled(busy || catalog.is_none()),
                        )
                    })
                    .when_some(editor.at_s, |row, at| {
                        let time = format::format_clock(at);
                        let spoken = format::spoken_position_in(self.locale, at);
                        row.child(
                            div()
                                .id("action-edit-line")
                                .spoken(
                                    Role::Label,
                                    i18n::fmt(Key::ActionsFromLine, &[("time", &spoken)], cx),
                                )
                                .text_role(TextRole::Caption)
                                .text_color(cx.theme().muted_foreground)
                                .child(i18n::fmt(Key::ActionsFromLine, &[("time", &time)], cx)),
                        )
                    })
                    // One child, so that they wrap together.
                    .child(
                        div()
                            .flex()
                            .flex_none()
                            .items_center()
                            .gap(kit::SPACE_2)
                            .ml_auto()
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
                    ),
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
