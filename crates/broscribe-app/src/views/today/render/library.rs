use std::collections::BTreeSet;

use crate::i18n::{self, Key, PluralKey};
use crate::ui::kit::Button;
use broscribe_core::schema::{ProcessingStatus, Source};
use chrono::Local;
use gpui::component::ActiveTheme as _;
use gpui::component::Disableable as _;
use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, Context, Div, InteractiveElement as _, IntoElement, ParentElement as _, Role,
    StatefulInteractiveElement as _, Styled as _, div, rems,
};

use super::{body, caption, column, row, section};
use crate::menu::UpdateMenu;
use crate::state::{AppEvent, Route, SettingsPage};
use crate::ui::kit::{
    self, ActionSize, ActionStyle, ActionVariant, AvatarIdentity, FlagKind, StatusKind,
};
use crate::ui::type_scale::{TextRole, TextRoleExt as _};
use crate::ui::{Spoken as _, format};
use crate::views::today::TodayView;
use crate::views::today::data::{
    IndexProblem, NEEDS_LIMIT, Recent, ReviewDestination, meeting_title, plural,
};

impl TodayView {
    fn prompt_rows(&self, cx: &Context<Self>) -> Vec<Div> {
        let prompts = self
            .notifications
            .as_ref()
            .filter(|_| self.capture.connected)
            .map(|host| host.read(cx).pending_asks())
            .into_iter()
            .flatten()
            .filter(|prompt| prompt.is_recording_prompt())
            .take(NEEDS_LIMIT);
        let mut rows = Vec::new();
        let locale = i18n::locale(cx);
        for prompt in prompts {
            let prompt = crate::notify::localize_notice(prompt, locale);
            let buttons = [
                (
                    crate::notify::RECORD,
                    Key::TrayPromptRecord,
                    Key::NotifyDetectedRecord,
                ),
                (
                    crate::notify::IGNORE,
                    Key::TrayPromptIgnore,
                    Key::NotifyDetectedIgnore,
                ),
            ]
            .map(|(action, key, spoken)| {
                let id = prompt.id.clone();
                let button = kit::design_button(
                    format!("today-prompt-{id}-{action}"),
                    i18n::t_in(locale, key),
                    small(),
                    cx,
                    move |view, _, cx| {
                        if let Some(host) = &view.notifications {
                            host.update(cx, |host, cx| host.act_on_prompt(&id, action, cx));
                        }
                    },
                )
                .accessibility_label(i18n::fmt_in(
                    locale,
                    spoken,
                    &[("body", &prompt.body)],
                ));
                kit::focus_target(button).into_any_element()
            });
            rows.push(need(
                format!("today-ask-{}", prompt.id),
                FlagKind::Attention,
                prompt.title,
                Some(prompt.body),
                buttons,
                cx,
            ));
        }

        rows
    }

    pub(super) fn needs(&self, cx: &Context<Self>) -> Option<Div> {
        let mut rows = self.prompt_rows(cx);
        let mut seen = BTreeSet::new();
        let failed = self
            .today_activity
            .failed_transcriptions
            .iter()
            .filter(|entry| {
                !self
                    .today_activity
                    .active_reprocess_meetings
                    .contains(&entry.meeting_id)
                    && !(entry.recording_backed
                        && self
                            .today_activity
                            .suppressed_recording_meetings
                            .contains(&entry.meeting_id))
            })
            .map(|entry| (&entry.meeting_id, entry.title.as_str(), entry.save_failed));
        let recent_failed = self
            .rows
            .iter()
            .flat_map(|rows| &rows.recent)
            .filter(|recent| {
                recent.hit.processing_status == ProcessingStatus::Failed
                    && !self
                        .today_activity
                        .active_reprocess_meetings
                        .contains(&recent.hit.meeting_id)
                    && !self
                        .today_activity
                        .suppressed_recording_meetings
                        .contains(&recent.hit.meeting_id)
                    && !recent.recording_session.as_deref().is_some_and(|session| {
                        self.today_activity
                            .suppressed_recording_sessions
                            .contains(session)
                    })
            })
            .map(|recent| {
                (
                    &recent.hit.meeting_id,
                    meeting_title(recent.hit.title.as_deref()),
                    false,
                )
            });
        for (id, title, save_failed) in failed.chain(recent_failed) {
            if !seen.insert(id.clone()) {
                continue;
            }
            let id = id.clone();
            let button = kit::design_button(
                format!("today-failed-open-{id}"),
                "Open meeting",
                small(),
                cx,
                {
                    let id = id.clone();
                    move |view, _, cx| view.open_meeting(id.clone(), cx)
                },
            )
            .accessibility_label(format!("Open meeting {title}"))
            .tooltip(title);
            rows.push(need(
                format!("today-failed-{id}"),
                FlagKind::Failed,
                if save_failed {
                    format!("Check the recording for “{title}”")
                } else {
                    format!("Couldn’t transcribe “{title}”")
                },
                None,
                [kit::focus_target(button).into_any_element()],
                cx,
            ));
            // Leave room for other kinds of decisions.
            break;
        }

        let update = match &self.update {
            UpdateMenu::Available(version) => {
                Some((format!("BroScribe {version} is available"), "Review update"))
            }
            UpdateMenu::Finish(version) if self.capture.live.is_some() => Some((
                format!("Keep BroScribe {version} or roll back"),
                "Open update settings",
            )),
            UpdateMenu::Recover if self.capture.live.is_some() => {
                Some(("An update needs attention".into(), "Open update settings"))
            }
            _ => None,
        };
        if let Some((title, action)) = update {
            let button = kit::design_button("today-update", action, small(), cx, |view, _, cx| {
                view.emit(AppEvent::OpenSettings(Some(SettingsPage::Updates)), cx);
            });
            rows.push(need(
                "today-update-row",
                FlagKind::Attention,
                title,
                None,
                [kit::focus_target(button).into_any_element()],
                cx,
            ));
        }

        if let Some(due) = self.due_today(cx) {
            rows.push(due);
        }
        let count = self.review_count.filter(|count| *count > 0);
        if count.is_some()
            && let Some(library) = &self.rows
        {
            for (i, review) in library.review.iter().enumerate() {
                let destination = review.destination.clone();
                let label = destination.label();
                let button = kit::design_button(
                    ("today-review-action", i),
                    label,
                    small(),
                    cx,
                    move |view, _, cx| {
                        view.state.update(cx, |state, cx| match &destination {
                            ReviewDestination::Identify(id) => {
                                state.open_identify(Some(id.clone()), cx)
                            }
                            ReviewDestination::Review => state.open_review(cx),
                            ReviewDestination::Duplicates => {
                                state.open_review_duplicates(cx);
                            }
                        });
                    },
                )
                .accessibility_label(format!("{label} · {}", review.title));
                rows.push(need(
                    ("today-review-row", i),
                    FlagKind::Attention,
                    review.title.clone(),
                    review.detail.clone(),
                    [kit::focus_target(button).into_any_element()],
                    cx,
                ));
            }
        }

        let caption = count.map(|count| format!("{} waiting in Review", plural(count, "decision")));
        let open = count.map(|_| {
            kit::text_action("today-open-review", "Open Review", cx, |view, _, cx| {
                view.state.update(cx, |state, cx| state.open_review(cx))
            })
            .map(kit::focus_target)
            .into_any_element()
        });
        if rows.is_empty()
            && count.is_none()
            && self.review_error.is_none()
            && self
                .rows
                .as_ref()
                .is_some_and(|rows| rows.recent.is_empty())
        {
            return None;
        }
        let mut section = section("today-needs", "Needs you", caption, open, cx);
        let loaded = self.rows.is_some() && self.review_count.is_some();
        if rows.is_empty() && self.review_error.is_none() {
            let text = if count.is_some() {
                "Speaker decisions are waiting in Review."
            } else if loaded {
                "Nothing needs you right now."
            } else {
                "Checking for decisions…"
            };
            section = section.child(
                kit::desk_card("today-needs-note", cx)
                    .p(kit::SPACE_4)
                    .child(body("today-needs-message", text)),
            );
        } else if !rows.is_empty() {
            section = section.child(
                kit::desk_card("today-needs-list", cx)
                    .role(Role::List)
                    .aria_label("Decisions that need you")
                    .children(rows.into_iter().take(NEEDS_LIMIT).enumerate().map(
                        |(index, need)| {
                            row(("today-need-row", index), index != 0, cx)
                                .role(Role::ListItem)
                                .child(need)
                        },
                    )),
            );
        }
        Some(section.children(self.review_error.as_ref().map(|message| {
            kit::status_line(
                "today-review-status",
                StatusKind::Failed,
                message.words_in(crate::i18n::locale(cx)),
                cx,
            )
        })))
    }

    fn due_today(&self, cx: &Context<Self>) -> Option<Div> {
        let n = self.rows.as_ref()?.actions.due_count;
        (n > 0).then(|| {
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .child(kit::focus_target(kit::text_action(
                    "today-actions-due",
                    i18n::plural(PluralKey::ActionsDueCount, n as u64, cx),
                    cx,
                    |view, _, cx| {
                        view.emit(AppEvent::OpenTodayActions { due_today: true }, cx);
                    },
                )))
        })
    }

    pub(super) fn actions(&self, cx: &Context<Self>) -> Option<Div> {
        let t = |key| i18n::t(key, cx);
        let feedback = self.action_feedback.map(|(kind, key)| {
            kit::notice_line(
                "today-action-status",
                kind,
                t(key),
                "",
                self.action_undo.as_ref().map(|edit| {
                    let edit = edit.clone();
                    let shown = self.library_version.clone();
                    let label = i18n::fmt(Key::ActionsUndoNamed, &[("text", &edit.text)], cx);
                    kit::text_action(
                        "today-action-undo",
                        t(Key::ActionsUndo),
                        cx,
                        move |view, _, cx| view.save_action(shown.as_ref(), edit.clone(), true, cx),
                    )
                    .accessibility_label(label)
                    .into_any_element()
                }),
                cx,
            )
        });
        // A saved edit can itself leave the index awaiting repair.
        let Some(rows) = &self.rows else {
            return feedback;
        };
        if rows.action_error {
            return Some(
                column(kit::SPACE_2)
                    .children(feedback)
                    .child(kit::focus_target(kit::retry_line(
                        "today-action-read-error",
                        t(Key::ActionsTodayFailed),
                        cx,
                        |view, _, cx| view.sync_library(true, cx),
                    ))),
            );
        }
        let actions = &rows.actions;
        let due = actions.due_count > 0;
        if actions.items.is_empty() && !due && feedback.is_none() {
            return None;
        }
        let all = kit::text_action(
            "today-all-actions",
            t(Key::ActionsAllItems),
            cx,
            |view, _, cx| {
                view.emit(AppEvent::OpenTodayActions { due_today: false }, cx);
            },
        );
        let mut section = section(
            "today-actions",
            t(if due {
                Key::ActionsToday
            } else {
                Key::ActionsYours
            }),
            Some(if due {
                format::integer_in(i18n::locale(cx), actions.due_count)
            } else {
                i18n::plural(PluralKey::ActionsPersonalCount, actions.total as u64, cx)
            }),
            Some(kit::focus_target(all).into_any_element()),
            cx,
        )
        .children(feedback);
        // Keep the five personal items available even when other people have deadlines today.
        let personal: Vec<_> = actions
            .items
            .iter()
            .filter(|item| !actions.today.contains(item))
            .collect();
        if due {
            section = section.child(
                kit::desk_card("today-due-list", cx)
                    .role(Role::List)
                    .aria_label(t(Key::ActionsToday))
                    .children(
                        actions
                            .today
                            .iter()
                            .enumerate()
                            .map(|(i, item)| self.action_row(i, i != 0, item, cx)),
                    ),
            );
            if !personal.is_empty() {
                section = section.child(
                    crate::ui::heading("today-personal", t(Key::ActionsYours))
                        .aria_level(3)
                        .text_role(TextRole::Label),
                );
            }
        }
        if !personal.is_empty() {
            section = section.child(
                kit::desk_card("today-action-list", cx)
                    .role(Role::List)
                    .aria_label(t(Key::ActionsYourList))
                    .children(personal.into_iter().enumerate().map(|(i, item)| {
                        self.action_row(actions.today.len() + i, i != 0, item, cx)
                    })),
            );
        }
        Some(section)
    }

    fn action_row(
        &self,
        i: usize,
        divider: bool,
        item: &broscribe_core::index::ActionItem,
        cx: &Context<Self>,
    ) -> gpui::Stateful<Div> {
        use crate::views::actions::data;
        let locale = i18n::locale(cx);
        let today = Local::now().date_naive();
        let edit = data::Edit::toggle(item);
        let shown = self.library_version.clone();
        let checkbox = kit::Checkbox::new(("today-action-done", i))
            .checked(false)
            .disabled(self.action_write.is_some())
            .accessibility_label(i18n::fmt(
                Key::ActionsDoneNamed,
                &[("text", &item.text)],
                cx,
            ))
            .on_change(cx.listener(move |view, _, _, cx| {
                view.save_action(shown.as_ref(), edit.clone(), false, cx)
            }));
        let meeting = item.meeting_id.clone().map(|id| {
            let title = item
                .meeting_title
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| i18n::t(Key::CommonUntitledMeeting, cx));
            kit::design_button(
                ("today-action-meeting", i),
                title.to_owned(),
                ActionStyle {
                    variant: ActionVariant::Link,
                    size: ActionSize::Small,
                    ..Default::default()
                },
                cx,
                move |view, _, cx| view.open_meeting(id.clone(), cx),
            )
            .text_color(cx.theme().muted_foreground)
            .tooltip(i18n::t(Key::ActionsOpenMeeting, cx))
        });
        row(("today-action-row", i), divider, cx)
            .role(Role::ListItem)
            .items_start()
            .gap(kit::SPACE_2)
            .py(if self.layout.compact() {
                kit::SPACE_1
            } else {
                kit::SPACE_2
            })
            .child(kit::focus_target(checkbox))
            .child(
                column(kit::SPACE_1)
                    .flex_1()
                    .min_w_0()
                    .child(body(("today-action-text", i), item.text.clone()))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(kit::SPACE_2)
                            .when_some(item.owner.as_ref(), |row, owner| {
                                row.child(caption(("today-action-owner", i), owner.clone(), cx))
                            })
                            .children(item.due.map(|date| {
                                let overdue = date < today;
                                let (shown, spoken) = format::due_in(locale, date, today, overdue);
                                div()
                                    .id(("today-action-due", i))
                                    .spoken(Role::Label, spoken)
                                    .text_role(TextRole::Caption)
                                    .whitespace_normal()
                                    .text_color(if overdue {
                                        crate::ui::brand::brand(cx).warning
                                    } else {
                                        cx.theme().muted_foreground
                                    })
                                    .child(i18n::fmt(
                                        if overdue {
                                            Key::ActionsOverdueDate
                                        } else {
                                            Key::FormatDueOn
                                        },
                                        &[("date", &shown)],
                                        cx,
                                    ))
                            }))
                            .children(meeting.map(kit::focus_target)),
                    ),
            )
    }

    pub(super) fn recent(&self, empty: bool, cx: &Context<Self>) -> Div {
        let all = (!empty).then(|| {
            kit::text_action("today-all-meetings", "All meetings", cx, |view, _, cx| {
                view.navigate(Route::Meetings, cx);
            })
            .map(kit::focus_target)
            .into_any_element()
        });
        let section = section("today-recent", "Recent", None, all, cx);
        if empty {
            let start = self.start_button("today-empty-start", ActionVariant::Primary, cx);
            let import = kit::design_button(
                "today-empty-import",
                "Import a recording…",
                ActionStyle::default(),
                cx,
                |_, window, cx| {
                    window.dispatch_action(Box::new(crate::views::library::ImportRecordings), cx)
                },
            );
            return section.child(kit::desk_card("today-empty-card", cx).child(kit::empty_state(
                "today-empty-title", "No meetings yet", body("today-empty-description",
                    "Record a call or import an existing recording. You can also drop files or folders on this window."),
                true, Some(start), Some(import), cx,
            )));
        }
        if let Some(problem) = self.index_problem {
            let (label, words) = match problem {
                IndexProblem::Missing => (
                    "Rebuild index",
                    "The library index is missing. Your meetings are safe in their folders.",
                ),
                IndexProblem::NeedsRepair => (
                    "Repair index",
                    "The library index needs repair. Your meetings are safe in their folders.",
                ),
                IndexProblem::Unreadable => (
                    "Rebuild index",
                    "Couldn’t read the library index. Rebuild it from your library files.",
                ),
            };
            return section
                .child(
                    kit::banner(
                        "today-index-attention",
                        StatusKind::Attention,
                        Role::Status,
                        words,
                        cx,
                    )
                    .child(kit::focus_target(kit::button(
                        "today-index-repair",
                        label,
                        !self
                            .index_repair
                            .as_ref()
                            .is_some_and(|(status, _)| *status == StatusKind::Pending),
                        cx,
                        |view, _, cx| view.repair_index(cx),
                    ))),
                )
                .children(self.index_repair.as_ref().map(|(status, words)| {
                    kit::status_line("today-index-repair-status", *status, words.clone(), cx)
                }));
        }
        section.child(match &self.rows {
            Some(rows) => div()
                .grid()
                .grid_cols(self.layout.recent_columns())
                .gap(kit::SPACE_3)
                .children(
                    rows.recent
                        .iter()
                        .map(|recent| kit::focus_target(self.recent_card(recent, cx))),
                )
                .into_any_element(),
            None => kit::status_line(
                "today-library-loading",
                StatusKind::Pending,
                "Reading recent meetings…",
                cx,
            )
            .into_any_element(),
        })
    }

    fn recent_card(&self, recent: &Recent, cx: &Context<Self>) -> Button {
        let hit = &recent.hit;
        let id = hit.meeting_id.clone();
        let source = hit.app.as_deref().unwrap_or(match hit.source {
            Source::Import => "Imported",
            Source::Recording => "Recording",
        });
        let length = format::length(hit.duration_s);
        let facts = format!(
            "{} · {length} · {source}",
            format::local_date_time(&hit.started_at)
        );
        let spoken_facts = format!(
            "{} · {length} · {source}",
            format::spoken_date_time(&hit.started_at)
        );
        let preview = recent.preview.as_ref().map(|(summary, text)| {
            if *summary {
                format!("Summary · {text}")
            } else {
                format!("“{text}”")
            }
        });
        let people: Vec<_> = hit
            .row
            .participants
            .iter()
            .map(|person| {
                if person.is_self {
                    AvatarIdentity::Me
                } else {
                    AvatarIdentity::Person {
                        name: &person.display_name,
                        hue: person.hue,
                    }
                }
            })
            .collect();
        let flag = match hit.processing_status {
            ProcessingStatus::Queued => Some((FlagKind::Pending, "Processing".into())),
            ProcessingStatus::Analyzed => Some((FlagKind::Pending, "Identifying speakers".into())),
            ProcessingStatus::Failed => Some((FlagKind::Failed, "Couldn’t transcribe".into())),
            ProcessingStatus::Done => {
                hit.row
                    .unnamed_voice_count
                    .filter(|count| *count > 0)
                    .map(|count| {
                        (
                            FlagKind::Attention,
                            broscribe_core::ops::speakers_to_check(count as usize),
                        )
                    })
            }
            ProcessingStatus::Provisional => None,
        };
        kit::meeting_card(
            format!("today-recent-card-{id}"),
            kit::MeetingCard {
                title: meeting_title(hit.title.as_deref()),
                facts: &facts,
                spoken_facts: &spoken_facts,
                preview: preview.as_deref(),
                flag: flag.as_ref().map(|(kind, text)| (*kind, text.as_str())),
                people: &people,
            },
            cx,
            move |view, _, cx| view.open_meeting(id.clone(), cx),
        )
    }
}

fn need(
    id: impl Into<gpui::ElementId>,
    kind: FlagKind,
    title: String,
    detail: Option<String>,
    actions: impl IntoIterator<Item = AnyElement>,
    cx: &App,
) -> Div {
    let id = id.into();
    div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(kit::SPACE_2)
        .min_w_0()
        .w_full()
        .child(
            column(kit::SPACE_1)
                .flex_basis(rems(10.))
                .flex_1()
                .min_w_0()
                .child(kit::flag(id.clone(), kind, title, cx).text_role(TextRole::Label))
                .when_some(detail, |body, detail| {
                    body.child(caption((id, "context"), detail, cx))
                }),
        )
        .child(div().flex().flex_wrap().gap(kit::SPACE_1).children(actions))
}

fn small() -> ActionStyle {
    ActionStyle {
        size: ActionSize::Small,
        ..ActionStyle::default()
    }
}
