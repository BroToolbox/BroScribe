//! Two independently scrollable, virtualized lists share the words, meeting and date filters.

use broscribe_core::PersonId;
use broscribe_core::index::{ActionItem, ActionSource};
use broscribe_core::schema::ActionStatus;
use gpui::assets::IconName;
use gpui::component::{ActiveTheme as _, Disableable as _};
use gpui::component::{Sizable as _, button::ButtonVariants as _};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    Role, StatefulInteractiveElement as _, Styled as _, Window, div, rems,
};

use super::data::Sort;
use super::{ActionsView, Due, Filters, Pane, Row, Status, data, key_id};
use crate::i18n::{self, Key, PluralKey};
use crate::ui::brand::brand;
use crate::ui::format::{self, format_clock, local_date_in};
use crate::ui::icons::{SEARCH, icon};
use crate::ui::kit::{
    self, ActionSize, ActionStyle, ActionVariant, AvatarIdentity, AvatarSize, BadgeTone, Checkbox,
    Input, OpensMenu as _, StatusKind,
};
use crate::ui::select::{OptionItem, Picker};
use crate::ui::type_scale::{TextRole, TextRoleExt as _};
use crate::ui::{Spoken as _, heading, text_line};
#[cfg(test)]
use gpui::base::TestSupportExt as _;

impl gpui::Render for ActionsView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = |key| i18n::t(key, cx);
        let page = div()
            .id("actions-page")
            .role(Role::Group)
            .aria_label(t(Key::ActionsRegion))
            .size_full()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .when_some(self.editor.as_ref(), |page, editor| {
                page.child(self.editor_form(editor, cx))
            })
            .child(self.filters_bar(cx))
            .when(
                self.read.is_some()
                    || self.read_error.is_some()
                    || self.outcome.is_some()
                    || self.copy_notice.is_some(),
                |page| page.child(self.feedback(cx)),
            )
            .when_some(self.results.as_ref(), |page, r| {
                let actions = self.pane == Pane::Actions;
                let empty = if actions {
                    r.actions.is_empty()
                } else {
                    r.decisions.is_empty()
                };
                page.when(empty, |page| {
                    let none = r.catalog.is_empty();
                    let title = if none {
                        Key::ActionsEmptyTitle
                    } else if !actions {
                        Key::ActionsNoDecisions
                    } else if self.filters.status == Status::Done {
                        Key::ActionsNotDone
                    } else {
                        Key::ActionsNoMatches
                    };
                    page.child(
                        div().flex_none().p(kit::SPACE_4).child(kit::empty_state(
                            if none {
                                "actions-empty-heading"
                            } else if actions {
                                "no-action-items"
                            } else {
                                "no-decisions"
                            },
                            t(title),
                            text_line(
                                "actions-empty-body",
                                Role::Label,
                                if none {
                                    gpui::SharedString::from(i18n::fmt(
                                        Key::ActionsEmptyBody,
                                        &[(
                                            "destinations",
                                            &self
                                                .state
                                                .read(cx)
                                                .summary_receiver_names(self.locale),
                                        )],
                                        cx,
                                    ))
                                } else {
                                    t(Key::ActionsChangeFilters).into()
                                },
                            )
                            .whitespace_normal(),
                            none,
                            none.then(|| {
                                kit::design_button(
                                    "actions-summary-settings",
                                    t(Key::ActionsSummarySettings),
                                    ActionStyle::default(),
                                    cx,
                                    Self::summary_settings,
                                )
                            }),
                            none.then(|| {
                                kit::design_button(
                                    "actions-open-meetings",
                                    t(Key::ActionsOpenMeetings),
                                    ActionStyle::default(),
                                    cx,
                                    Self::open_meetings,
                                )
                            }),
                            cx,
                        )),
                    )
                })
                .when(!empty, |page| {
                    page.child(
                        div()
                            .flex()
                            .flex_1()
                            .min_h(rems(12.))
                            .min_w_0()
                            .child(self.pane(self.pane, cx)),
                    )
                })
                .when(actions && empty, |page| page.child(self.footer(cx)))
            });
        kit::ScrollArea::from_div(page).w_full()
    }
}

fn status_label(status: ActionStatus, cx: &App) -> &'static str {
    i18n::t(
        match status {
            ActionStatus::Open => Key::ActionsOpen,
            ActionStatus::Done => Key::ActionsDone,
            ActionStatus::Dropped => Key::ActionsDropped,
        },
        cx,
    )
}

impl ActionsView {
    fn filters_bar(&self, cx: &Context<Self>) -> impl IntoElement {
        let t = |key| i18n::t(key, cx);
        let catalog = self.results.as_ref().map(|r| &r.catalog);
        let actions = self.pane == Pane::Actions;
        let can_copy = self.can_copy_list();
        let tabs = kit::tabs(
            "actions-tabs",
            t(Key::ActionsRegion),
            [t(Key::NavActions).into(), t(Key::ActionsDecisions).into()],
            self.pane.slot(),
            cx.listener(|this, index: &usize, _, cx| {
                this.set_pane(if *index == 0 {
                    Pane::Actions
                } else {
                    Pane::Decisions
                });
                cx.notify();
            }),
            cx,
        );
        let filtered = self.filters
            != Filters {
                sort: self.filters.sort,
                ..Default::default()
            };
        let row = || {
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(kit::SPACE_2)
                .min_w_0()
        };
        div()
            .id("actions-filters")
            .role(Role::Group)
            .aria_label(t(Key::ActionsFilterGroup))
            .flex_none()
            .flex()
            .flex_col()
            .gap(kit::SPACE_2)
            .px(kit::SPACE_4)
            .py(kit::SPACE_2)
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                row()
                    .child(kit::focus_target(tabs))
                    .child(div().flex_1())
                    .child(
                        div().w(rems(11.)).max_w_full().child(
                            Input::new(&self.words)
                                .prefix(icon(SEARCH).text_color(cx.theme().muted_foreground))
                                .aria_label(t(Key::ActionsWords))
                                .cleanable(true),
                        ),
                    )
                    .when(actions, |bar| {
                        bar.child(
                            row()
                                .child(metadata(
                                    "actions-owner-label",
                                    t(Key::ActionsOwner),
                                    false,
                                    cx,
                                ))
                                .child(
                                    Picker::shared(
                                        "actions-owner-filter",
                                        t(Key::ActionsOwner),
                                        catalog.map(|c| c.owners.clone()).unwrap_or_default(),
                                        self.filters.owner.as_ref().map_or("", PersonId::as_str),
                                        cx,
                                        |this, value, _, cx| {
                                            this.filters.owner = PersonId::parse(value).ok();
                                            this.filter_changed(false, cx);
                                        },
                                    )
                                    .clearable(t(Key::ActionsEveryone))
                                    .fit_content(),
                                ),
                        )
                        .child(
                            row()
                                .child(metadata(
                                    "actions-sort-label",
                                    t(Key::ActionsSort),
                                    false,
                                    cx,
                                ))
                                .child(
                                    div().w(rems(9.)).max_w_full().child(
                                        Picker::new(
                                            "actions-sort",
                                            t(Key::ActionsSort),
                                            vec![
                                                OptionItem::new(
                                                    key_id(Key::ActionsByDue),
                                                    t(Key::ActionsByDue),
                                                ),
                                                OptionItem::new(
                                                    key_id(Key::ActionsByOwner),
                                                    t(Key::ActionsByOwner),
                                                ),
                                            ],
                                            key_id(if self.filters.sort == Sort::Due {
                                                Key::ActionsByDue
                                            } else {
                                                Key::ActionsByOwner
                                            }),
                                            cx,
                                            |this, value, _, cx| {
                                                this.filters.sort =
                                                    if value == key_id(Key::ActionsByOwner) {
                                                        Sort::Owner
                                                    } else {
                                                        Sort::Due
                                                    };
                                                this.filter_changed(false, cx);
                                            },
                                        )
                                        .compact()
                                        .searchable(false),
                                    ),
                                ),
                        )
                    })
                    .when(!actions, |bar| {
                        bar.child(
                            Picker::shared(
                                "actions-topic-filter",
                                t(Key::ActionsTopic),
                                catalog.map(|c| c.topics.clone()).unwrap_or_default(),
                                self.filters.topic.clone().unwrap_or_default(),
                                cx,
                                |this, value, _, cx| {
                                    this.filters.topic =
                                        (!value.is_empty()).then(|| value.to_owned());
                                    this.filter_changed(false, cx);
                                },
                            )
                            .clearable(t(Key::ActionsTopic))
                            .fit_content(),
                        )
                    })
                    .child(kit::design_button(
                        "actions-more-filters",
                        t(if self.advanced {
                            Key::ActionsHideFilters
                        } else {
                            Key::ActionsFilters
                        }),
                        ActionStyle {
                            size: ActionSize::Small,
                            ..Default::default()
                        },
                        cx,
                        |this, _, cx| {
                            this.advanced = !this.advanced;
                            cx.notify();
                        },
                    ))
                    .child(kit::focus_target(
                        kit::design_button(
                            "actions-copy-list",
                            t(Key::ActionsCopyList),
                            ActionStyle {
                                size: ActionSize::Small,
                                ..Default::default()
                            },
                            cx,
                            Self::copy_list,
                        )
                        .debug_selector(|| "actions-copy-list".into())
                        .disabled(!can_copy),
                    ))
                    .when(filtered, |bar| {
                        bar.child(caption_link(
                            "actions-clear",
                            t(Key::ActionsClear),
                            false,
                            cx,
                            Self::clear,
                        ))
                    }),
            )
            .when(self.advanced, |bar| {
                bar.child(
                    row()
                        .child(
                            Picker::shared(
                                "actions-meeting-filter",
                                t(Key::NavMeeting),
                                catalog.map(|c| c.meetings.clone()).unwrap_or_default(),
                                self.filters.meeting.as_ref().map_or("", |id| id.as_str()),
                                cx,
                                |this, value, _, cx| {
                                    this.filters.meeting =
                                        broscribe_core::MeetingId::parse(value).ok();
                                    this.filter_changed(false, cx);
                                },
                            )
                            .clearable(t(Key::NavMeeting))
                            .fit_content(),
                        )
                        .child(
                            div()
                                .id("actions-date-filter")
                                .flex_none()
                                .max_w_full()
                                .child(self.dates.clone()),
                        )
                        .when(actions, |bar| {
                            bar.child(
                                Status::OPTIONS.into_iter().enumerate().fold(
                                    kit::ChoiceGroup::new(
                                        div().flex().flex_wrap().max_w_full(),
                                        "actions-status-filter",
                                        t(Key::ActionsStatus),
                                    )
                                    .segmented(),
                                    |group, (index, (status, key))| {
                                        group.option(kit::radio_option(
                                            ("actions-status-choice", index),
                                            t(key),
                                            self.filters.status == status,
                                            true,
                                            cx,
                                            move |this, _, cx| {
                                                this.filters.status = status;
                                                this.filter_changed(false, cx);
                                            },
                                        ))
                                    },
                                ),
                            )
                            .child(
                                div().w(rems(13.)).max_w_full().child(
                                    Picker::new(
                                        "actions-due-filter",
                                        t(Key::ActionsDue),
                                        Due::OPTIONS
                                            .iter()
                                            .enumerate()
                                            .map(|(i, (_, key))| {
                                                OptionItem::new(i.to_string(), t(*key))
                                            })
                                            .collect(),
                                        (self.filters.due as usize).to_string(),
                                        cx,
                                        |this, value, _, cx| {
                                            if let Some((due, _)) = value
                                                .parse::<usize>()
                                                .ok()
                                                .and_then(|i| Due::OPTIONS.get(i))
                                            {
                                                this.filters.due = *due;
                                                this.filter_changed(false, cx);
                                            }
                                        },
                                    )
                                    .compact()
                                    .searchable(false),
                                ),
                            )
                        }),
                )
            })
    }

    fn footer(&self, cx: &Context<Self>) -> impl IntoElement {
        let catalog = &self.results.as_ref().expect("loaded list").catalog;
        let count = catalog.without_summary;
        let copy = if count == 0 {
            i18n::t(Key::ActionsFrom, cx).to_owned()
        } else {
            i18n::plural(PluralKey::ActionsFromMissing, count as u64, cx)
        };
        let sources = [
            (catalog.manual_actions, PluralKey::ActionsSourceManual),
            (catalog.summary_meetings, PluralKey::ActionsSourceSummaries),
        ]
        .into_iter()
        .filter(|(count, _)| *count > 0)
        .map(|(count, key)| i18n::plural(key, count as u64, cx))
        .collect::<Vec<_>>()
        .join(" · ");
        div()
            .px(kit::SPACE_4)
            .py(kit::SPACE_4)
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(kit::SPACE_2)
                    .border_1()
                    .border_color(cx.theme().border)
                    .rounded(kit::RADIUS_INSET)
                    .p(kit::SPACE_3)
                    .child(
                        metadata("actions-from", copy, false, cx)
                            .flex_1()
                            .min_w_0()
                            .flex_basis(rems(20.)),
                    )
                    .when(count > 0, |row| {
                        row.child(kit::design_button(
                            "actions-without-summary",
                            i18n::t(Key::ActionsSeeMeetings, cx),
                            ActionStyle {
                                size: ActionSize::Small,
                                ..Default::default()
                            },
                            cx,
                            |this, _, cx| {
                                this.state.update(cx, |_, cx| {
                                    cx.emit(crate::state::AppEvent::MeetingsWithoutSummary)
                                });
                            },
                        ))
                    }),
            )
            .when(!sources.is_empty(), |el| {
                el.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(kit::SPACE_2)
                        .pt(kit::SPACE_1)
                        .child(metadata("actions-source", sources, false, cx))
                        .child(caption_link(
                            "actions-source-settings",
                            i18n::t(Key::ActionsSummarySettings, cx),
                            false,
                            cx,
                            Self::summary_settings,
                        )),
                )
            })
    }

    fn feedback(&self, cx: &Context<Self>) -> impl IntoElement {
        div()
            .flex_none()
            .flex()
            .flex_col()
            .gap(kit::SPACE_1)
            .px(kit::SPACE_4)
            .py(kit::SPACE_1)
            .when(self.read.is_some(), |el| {
                el.child(kit::notice_line(
                    "actions-loading",
                    StatusKind::Pending,
                    i18n::t(Key::ActionsLoading, cx),
                    "",
                    None,
                    cx,
                ))
            })
            .when_some(self.read_error, |el, error| {
                el.child(kit::notice_line(
                    "actions-read-error",
                    StatusKind::Failed,
                    i18n::t(Key::ActionsReadFailed, cx),
                    i18n::t(error, cx),
                    Some(
                        kit::text_action(
                            "actions-retry",
                            i18n::t(Key::CommonTryAgain, cx),
                            cx,
                            |this, _, cx| this.read(false, cx),
                        )
                        .into_any_element(),
                    ),
                    cx,
                ))
            })
            .when_some(self.copy_notice, |el, (pane, count)| {
                let key = if pane == Pane::Actions {
                    PluralKey::ActionsCopiedActions
                } else {
                    PluralKey::ActionsCopiedDecisions
                };
                el.child(kit::notice_line(
                    "actions-copy-status",
                    StatusKind::Done,
                    i18n::plural_in(self.locale, key, count as u64),
                    "",
                    None,
                    cx,
                ))
            })
            .when_some(self.outcome, |el, (kind, key)| {
                el.child(kit::notice_line(
                    "actions-write-status",
                    kind,
                    i18n::t(key, cx),
                    "",
                    self.undo_offer(cx).map(|offer| {
                        let generation = offer.generation;
                        kit::text_action(
                            "actions-undo",
                            i18n::t(Key::ActionsUndo, cx),
                            cx,
                            move |this, window, cx| {
                                this.undo_shown(generation, window, cx);
                            },
                        )
                        .accessibility_label(i18n::fmt(
                            Key::ActionsUndoNamed,
                            &[("text", &offer.edit.text)],
                            cx,
                        ))
                        .into_any_element()
                    }),
                    cx,
                ))
            })
    }
    fn pane(&self, pane: Pane, cx: &Context<Self>) -> impl IntoElement {
        let view = cx.entity();
        let list_state = self.panes[pane.slot()].list.clone();
        let focus = &self.panes[pane.slot()].focus;
        // Every row but a group heading holds Tab stops; Tab reaches the
        // rows below the fold too.
        let tab_rows: std::rc::Rc<Vec<bool>> = std::rc::Rc::new(
            self.rows[pane.slot()]
                .iter()
                .map(|row| !matches!(row, Row::ActionGroup(_)))
                .collect(),
        );
        let id = match pane {
            Pane::Actions => "actions-list",
            Pane::Decisions => "decisions-list",
        };
        let label = i18n::t(
            if pane == Pane::Actions {
                Key::ActionsList
            } else {
                Key::ActionsDecisionList
            },
            cx,
        );
        let shortcuts = if pane == Pane::Decisions {
            "ArrowUp ArrowDown Home End Enter"
        } else {
            "ArrowUp ArrowDown Home End Enter Space"
        };
        let list = div()
            .id(id)
            .debug_selector(move || id.into())
            .flex()
            .flex_col()
            .rounded(kit::RADIUS_INSET)
            .role(Role::List)
            .aria_label(label)
            .aria_keyshortcuts(shortcuts)
            // The list is a Tab stop: its arrow keys move the selection.
            // A div takes its Tab behaviour from the handle it tracks.
            .track_focus(&focus.clone().tab_stop(true))
            .capture_key_down(cx.listener(move |this, event, window, cx| {
                this.key(pane, event, window, cx);
            }))
            .flex_basis(rems(0.))
            .flex_grow(1.)
            .min_w_0()
            .min_h_0()
            .relative()
            .child(
                kit::virtual_list("actions-rows", &list_state, move |index, window, cx| {
                    view.update(cx, |view, cx| {
                        view.render_row(pane, index, window, cx).into_any_element()
                    })
                })
                .tab_items(move |index| tab_rows.get(index).copied().unwrap_or(false))
                .w_full()
                .flex_1()
                .pr(kit::LIST_SCROLLBAR_GUTTER)
                .min_h_0(),
            )
            .child(kit::vertical_scrollbar(&list_state));
        // Focus on the list is a ring around it; a fill is its selected
        // row's treatment. The page scrolls the list into view when it
        // takes focus.
        kit::focus_target(kit::focus_ring(focus, list).rounded(kit::RADIUS_INSET))
    }

    fn render_row(
        &self,
        pane: Pane,
        index: usize,
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        let rows = &self.rows[pane.slot()];
        let Some(row) = rows.get(index) else {
            return div().into_any_element();
        };
        match *row {
            Row::Footer => self.footer(cx).into_any_element(),
            Row::ActionGroup(group) => {
                let count = rows[index + 1..]
                    .iter()
                    .take_while(|row| matches!(row, Row::Action(_)))
                    .count();
                let heading = heading(("action-group-heading", index), status_label(group, cx))
                    .text_role(TextRole::Label)
                    .font_weight(FontWeight::SEMIBOLD)
                    .aria_level(2);
                #[cfg(test)]
                let heading = heading.test_support();
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(kit::SPACE_2)
                    .bg(brand(cx).surface_inset)
                    .px(kit::SPACE_4)
                    .py(kit::SPACE_2)
                    .child(heading)
                    .child(metadata(
                        ("action-group-count", index),
                        count.to_string(),
                        false,
                        cx,
                    ))
                    .into_any_element()
            }
            Row::DecisionMeeting(item) => {
                let decision = &self.results.as_ref().expect("populated rows").decisions[item];
                let meeting = decision.meeting_id.clone();
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(kit::SPACE_2)
                    .bg(brand(cx).surface_inset)
                    .px(kit::SPACE_4)
                    .py(kit::SPACE_2)
                    .child(
                        kit::text_action(
                            ("decision-meeting", item),
                            data::meeting_title(decision.meeting_title.as_deref(), self.locale)
                                .to_owned(),
                            cx,
                            move |this, _, cx| {
                                this.state.update(cx, |state, cx| {
                                    state.open_meeting(meeting.clone(), cx)
                                });
                            },
                        )
                        .py(kit::SPACE_HALF),
                    )
                    .child(metadata(
                        ("decision-meeting-date", item),
                        local_date_in(self.locale, &decision.started_at),
                        false,
                        cx,
                    ))
                    .into_any_element()
            }
            Row::Action(item) | Row::Decision(item) => {
                let selected = self.selection(row) == self.panes[pane.slot()].selected;
                let focused = self.panes[pane.slot()].focus.is_focused(window);
                let results = self.results.as_ref().expect("populated rows");
                let (id, spoken) = if matches!(row, Row::Action(_)) {
                    let action = &results.actions[item];
                    (
                        format!(
                            "action-item-row-{}-{}",
                            action
                                .meeting_id
                                .as_ref()
                                .map_or("", broscribe_core::MeetingId::as_str),
                            action.action_id
                        ),
                        format!(
                            "{} · {} · {}",
                            i18n::t(Key::ActionsShort, cx),
                            action.text,
                            status_label(action.status, cx)
                        ),
                    )
                } else {
                    let decision = &results.decisions[item];
                    (
                        format!(
                            "decision-row-{}-{}",
                            decision.meeting_id, decision.decision_id
                        ),
                        format!("{} · {}", i18n::t(Key::ActionsDecision, cx), decision.text),
                    )
                };
                let border = cx.theme().border;
                let row_bg = brand(cx).card;
                let base = kit::selected_row(div().id(id).bg(row_bg), selected, focused, cx)
                    .spoken(Role::ListItem, spoken)
                    .flex()
                    .flex_col()
                    .gap(kit::SPACE_HALF)
                    .border_b_1()
                    .border_color(border)
                    .px(kit::SPACE_4)
                    .py(kit::SPACE_2)
                    .min_w_0()
                    .when(selected && focused, |row| row.aria_active_descendant());
                #[cfg(test)]
                let base = base.test_support();
                let inset = if matches!(row, Row::Action(_)) {
                    base.child(self.action_contents(item, pane, selected, cx))
                } else {
                    base.children(self.decision_contents(item, pane, selected, cx))
                };
                inset.into_any_element()
            }
        }
    }

    fn options(&self, item: &ActionItem, cx: &Context<Self>) -> impl IntoElement {
        let view = cx.weak_entity();
        let item = item.clone();
        let name = i18n::fmt(Key::ActionsOptions, &[("text", &item.text)], cx);
        let busy = self.write.is_some() || self.editor.is_some();
        let id = format!(
            "actions-options-{}-{}",
            item.meeting_id.as_ref().map_or("", |m| m.as_str()),
            item.action_id
        );
        kit::Button::new(id)
            .icon(IconName::Ellipsis)
            .ghost()
            .small()
            .tooltip(i18n::t(Key::ActionsOptionsLabel, cx))
            .accessibility_label(name.clone())
            .opens_menu(name, move |menu, _, cx| {
                let edit = item.clone();
                let editor = view.clone();
                let drop = item.status != ActionStatus::Dropped;
                let status = data::Edit::set(
                    &item,
                    if drop {
                        ActionStatus::Dropped
                    } else {
                        ActionStatus::Open
                    },
                );
                let toggle = view.clone();
                let menu = menu
                    .item(
                        kit::MenuItem::new(i18n::t(
                            if item.source == ActionSource::Manual {
                                Key::ActionsEdit
                            } else {
                                Key::ActionsEditDetails
                            },
                            cx,
                        ))
                        .disabled(busy)
                        .on_click(move |window, cx| {
                            let _ = editor.update(cx, |this, cx| {
                                this.begin(Some(edit.clone()), None, None, window, cx)
                            });
                        }),
                    )
                    .item(
                        kit::MenuItem::new(i18n::t(
                            if drop {
                                Key::ActionsDrop
                            } else {
                                Key::ActionsRestore
                            },
                            cx,
                        ))
                        .disabled(busy)
                        .on_click(move |window, cx| {
                            let _ = toggle.update(cx, |this, cx| {
                                this.toggle_shown(status.clone(), Pane::Actions, window, cx)
                            });
                        }),
                    );
                if item.source == ActionSource::Manual {
                    let delete = view.clone();
                    let shown = item.clone();
                    menu.separator().item(
                        kit::MenuItem::new(i18n::t(Key::ActionsDelete, cx))
                            .disabled(busy)
                            .on_click(move |window, cx| {
                                let _ = delete
                                    .update(cx, |this, cx| this.confirm_delete(&shown, window, cx));
                            }),
                    )
                } else {
                    menu
                }
            })
            .align_end()
            .row_context_keys()
    }

    fn action_contents(
        &self,
        index: usize,
        pane: Pane,
        selected: bool,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let results = self.results.as_ref().expect("populated rows");
        let item = &results.actions[index];
        let edit = data::Edit::toggle(item);
        let dropped = item.status == ActionStatus::Dropped;
        let done = item.status == ActionStatus::Done;
        let checkbox = Checkbox::new(("action-item-done", index))
            .checked(done)
            .disabled(self.write.is_some() || self.editor.is_some() || dropped)
            .accessibility_label(i18n::fmt(
                Key::ActionsDoneNamed,
                &[("text", &item.text)],
                cx,
            ))
            .on_change(cx.listener(move |this, _, window, cx| {
                this.toggle_shown(edit.clone(), pane, window, cx)
            }));
        let overdue =
            item.status == ActionStatus::Open && item.due.is_some_and(|date| date < results.today);
        let due = item
            .due
            .map(|date| format::due_in(self.locale, date, results.today, overdue));
        let facts = div()
            .flex()
            .flex_wrap()
            .items_center()
            .min_w_0()
            .max_w_full()
            .gap(kit::SPACE_2)
            .when(overdue, |row| {
                row.child(kit::state_badge(
                    ("action-item-overdue", index),
                    BadgeTone::Failed,
                    i18n::t(Key::ActionsOverdue, cx),
                    cx,
                ))
            })
            .when(dropped, |row| {
                row.child(kit::state_badge(
                    ("action-item-dropped", index),
                    BadgeTone::Quiet,
                    i18n::t(Key::ActionsDropped, cx),
                    cx,
                ))
            })
            .when(item.stale, |row| {
                row.child(kit::state_badge(
                    ("action-item-stale", index),
                    BadgeTone::Suggested,
                    i18n::t(Key::ActionsStale, cx),
                    cx,
                ))
            })
            .when(item.enrichment_stale, |row| {
                row.child(metadata(
                    ("action-item-summary-stale", index),
                    i18n::t(Key::ActionsSummaryStale, cx),
                    selected,
                    cx,
                ))
            })
            .child(self.person(
                ("action-item-owner", index),
                item.owner_person_id.as_ref(),
                item.owner.as_deref(),
                i18n::t(Key::ActionsNoOwner, cx),
                selected,
                cx,
            ))
            .child(match due {
                Some((shown, spoken)) => div()
                    .id(("action-item-due", index))
                    .spoken(Role::Label, spoken)
                    .text_role(TextRole::Caption)
                    .text_color(kit::row_metadata_colour(selected, cx))
                    .child(shown),
                None => metadata(
                    ("action-item-due", index),
                    i18n::t(Key::ActionsNoDue, cx),
                    selected,
                    cx,
                ),
            })
            .when(item.meeting_id.is_some(), |row| {
                row.child(div().max_w(rems(16.)).min_w_0().child(self.source_link(
                    Row::Action(index),
                    pane,
                    data::meeting_title(item.meeting_title.as_deref(), self.locale).to_owned(),
                    None,
                    selected,
                    cx,
                )))
            });
        div()
            .flex()
            .items_center()
            .gap(kit::SPACE_2)
            .min_w_0()
            .child(kit::focus_target(checkbox))
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .flex_wrap()
                    .gap(kit::SPACE_2)
                    .child(
                        text_line(("action-item-text", index), Role::Label, item.text.clone())
                            .text_role(TextRole::Body)
                            .flex_1()
                            .flex_basis(rems(14.))
                            .min_w_0()
                            .whitespace_normal()
                            .when(done || dropped, |title| {
                                title
                                    .line_through()
                                    .text_color(kit::row_metadata_colour(selected, cx))
                            }),
                    )
                    .child(facts),
            )
            .child(kit::focus_target(self.options(item, cx)))
    }
    fn decision_contents(
        &self,
        index: usize,
        pane: Pane,
        selected: bool,
        cx: &Context<Self>,
    ) -> [AnyElement; 2] {
        let decision = &self.results.as_ref().expect("populated rows").decisions[index];
        let text = text_line(("decision-text", index), Role::Label, decision.text.clone())
            .text_role(TextRole::Body)
            .min_w_0()
            .whitespace_normal();
        let (source, spoken) = if decision.enrichment_stale {
            (i18n::t(Key::ActionsOpenMeeting, cx).into(), None)
        } else {
            let time = format_clock(decision.at_s);
            (
                i18n::fmt(Key::ActionsDecidedAt, &[("time", &time)], cx),
                Some(i18n::fmt(
                    Key::ActionsOpenTranscript,
                    &[(
                        "time",
                        &format::spoken_position_in(self.locale, decision.at_s),
                    )],
                    cx,
                )),
            )
        };
        let facts = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_x(kit::SPACE_2)
            .gap_y(kit::SPACE_HALF)
            .min_w_0()
            .child(self.person(
                ("decision-person", index),
                decision.by_person_id.as_ref(),
                decision.by.as_deref(),
                i18n::t(Key::ActionsUnknown, cx),
                selected,
                cx,
            ))
            .child(metadata(
                ("decision-topics", index),
                if decision.topics.is_empty() {
                    i18n::t(Key::ActionsNoTopic, cx).into()
                } else {
                    decision.topics.join(" · ")
                },
                selected,
                cx,
            ))
            .when(decision.enrichment_stale, |facts| {
                facts.child(metadata(
                    ("decision-stale", index),
                    i18n::t(Key::ActionsSummaryStale, cx),
                    selected,
                    cx,
                ))
            })
            .child(self.source_link(Row::Decision(index), pane, source, spoken, selected, cx));
        [text.into_any_element(), facts.into_any_element()]
    }

    fn person(
        &self,
        id: (&'static str, usize),
        person: Option<&PersonId>,
        label: Option<&str>,
        missing: &'static str,
        selected: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let catalog = &self.results.as_ref().expect("populated rows").catalog;
        if let Some(person) = person
            .and_then(|id| catalog.by_person.get(id))
            .map(|i| &catalog.people[*i])
        {
            let identity = if person.is_self {
                AvatarIdentity::Me
            } else {
                AvatarIdentity::Person {
                    name: &person.name,
                    hue: person.hue,
                }
            };
            let name = identity.accessible_name(cx);
            div()
                .id(id)
                .spoken(Role::Label, name.clone())
                .flex()
                .items_center()
                .gap(kit::SPACE_1)
                .min_w_0()
                .max_w_full()
                .text_role(TextRole::Caption)
                .font_weight(FontWeight::MEDIUM)
                .child(kit::profile_avatar(identity, AvatarSize::Sm, None, cx))
                .tooltip(kit::title_tooltip(name))
                .into_any_element()
        } else {
            metadata(id, label.unwrap_or(missing), selected, cx).into_any_element()
        }
    }

    fn source_link(
        &self,
        row: Row,
        pane: Pane,
        title: String,
        spoken: Option<String>,
        selected: bool,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let source = self.row_source(&row).expect("source link is on an item");
        let index = match row {
            Row::Action(i) | Row::Decision(i) => i,
            _ => unreachable!(),
        };
        let open_name = (matches!(row, Row::Decision(_)) && spoken.is_none()).then(|| {
            let decision = &self.results.as_ref().expect("populated rows").decisions[index];
            i18n::fmt(
                Key::ActionsOpenNamed,
                &[(
                    "meeting",
                    data::meeting_title(decision.meeting_title.as_deref(), self.locale),
                )],
                cx,
            )
        });
        caption_link(
            if matches!(row, Row::Action(_)) {
                ("action-item-meeting", index)
            } else {
                ("decision-source", index)
            },
            title,
            selected,
            cx,
            move |this, _, cx| {
                this.open_source(source.clone(), pane, cx);
            },
        )
        .when_some(open_name, |link, name| link.accessibility_label(name))
        .when_some(spoken, |link, description| link.tooltip(description))
    }
}

fn caption_link(
    id: impl Into<gpui::ElementId>,
    title: impl Into<gpui::SharedString>,
    selected: bool,
    cx: &Context<ActionsView>,
    action: impl Fn(&mut ActionsView, &mut Window, &mut Context<ActionsView>) + 'static,
) -> crate::ui::kit::Button {
    kit::design_button(
        id,
        title,
        ActionStyle {
            variant: ActionVariant::Link,
            size: ActionSize::Small,
            ..ActionStyle::default()
        },
        cx,
        action,
    )
    .min_h(kit::SPACE_4)
    .py(kit::SPACE_HALF)
    .text_color(kit::row_metadata_colour(selected, cx))
}

fn metadata(
    id: impl Into<gpui::ElementId>,
    value: impl Into<gpui::SharedString>,
    selected: bool,
    cx: &gpui::App,
) -> gpui::Stateful<gpui::Div> {
    text_line(id, Role::Label, value)
        .text_role(TextRole::Caption)
        .text_color(kit::row_metadata_colour(selected, cx))
        .whitespace_normal()
        .max_w_full()
}
