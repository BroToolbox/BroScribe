//! The filters and virtualized action and decision sections.

use std::sync::{Arc, LazyLock};

use broscribe_core::PersonId;
use broscribe_core::schema::ActionStatus;
use gpui::component::{ActiveTheme as _, Disableable as _, scroll::ScrollableElement as _};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    Role, StatefulInteractiveElement as _, Styled as _, Window, div, rems,
};

use super::filter_picker::FilterPicker;
use super::{ActionsView, Due, Filters, Group, Pane, Row, Status, data};
use crate::i18n::{self, Key, PluralKey};
use crate::ui::brand::brand;
use crate::ui::format::{format_clock, local_date};
use crate::ui::icons::{SEARCH, icon};
use crate::ui::kit::{
    self, ActionSize, ActionStyle, ActionVariant, AvatarIdentity, AvatarSize, BadgeTone, Checkbox,
    FlagKind, Input, StatusKind,
};
use crate::ui::select::OptionItem;
use crate::ui::type_scale::{TextRole, TextRoleExt as _};
use crate::ui::{Spoken as _, heading, text_line};
#[cfg(test)]
use gpui::base::TestSupportExt as _;

static DUE_OPTIONS: LazyLock<Arc<[OptionItem]>> = LazyLock::new(|| {
    Due::OPTIONS
        .map(|(_, name)| OptionItem::new(name, name))
        .into()
});

// Reserve the docked sidebar's width when deciding whether two columns fit.
pub(super) fn wide(window: &Window) -> bool {
    window.viewport_size().width >= rems(69.).to_pixels(window.rem_size())
}

impl gpui::Render for ActionsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let wide = wide(window);
        // A new window width or text size swaps the two wide lists for the
        // combined one (or back): focus in a list no longer shown moves to
        // the list that shows its rows, so it never leaves the frame.
        for pane in [Pane::Combined, Pane::Actions, Pane::Decisions] {
            let shown = pane.in_layout(window);
            if shown != pane && self.panes[pane.slot()].focus.contains_focused(window, cx) {
                let target = self.panes[shown.slot()].focus.clone();
                window.defer(cx, move |window, cx| target.focus(window, cx));
            }
        }
        let no_items = self.results.as_ref().is_some_and(|r| r.catalog.is_empty());
        // The page scrolls when the window is too short for its filters
        // and lists: in the app's window at Largest, the toolbar leaves a
        // short window a strip of the page, and the filters were drawn
        // below its edge with no way to reach them (round 16; found when
        // the Tab-through tests moved into the real shell). The lists keep
        // a usable height and take the room the page leaves.
        let page = div()
            .id("actions-page")
            .role(Role::Group)
            .aria_label(i18n::t(Key::ActionsRegion, cx))
            .size_full()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .gap(kit::SPACE_4)
            .p(kit::DESK_PADDING)
            .child(self.filters_bar(cx))
            .child(self.feedback(cx))
            .when(no_items, |page| {
                page.child(kit::empty_state(
                    "actions-empty-heading",
                    i18n::t(Key::ActionsEmptyTitle, cx),
                    text_line(
                        "actions-empty-body",
                        Role::Label,
                        i18n::t(Key::ActionsEmptyBody, cx),
                    )
                    .whitespace_normal(),
                    true,
                    Some(kit::design_button(
                        "actions-summary-settings",
                        i18n::t(Key::ActionsSummarySettings, cx),
                        ActionStyle::default(),
                        cx,
                        Self::summary_settings,
                    )),
                    Some(kit::design_button(
                        "actions-open-meetings",
                        i18n::t(Key::ActionsOpenMeetings, cx),
                        ActionStyle::default(),
                        cx,
                        Self::open_meetings,
                    )),
                    cx,
                ))
            })
            .when(!no_items && self.results.is_some(), |page| {
                let columns = div()
                    .flex_1()
                    .min_h(rems(16.))
                    .flex()
                    .min_w_0()
                    .gap(kit::SPACE_6);
                page.child(if wide {
                    columns
                        .child(self.pane(Pane::Actions, cx))
                        .child(self.pane(Pane::Decisions, cx))
                } else {
                    columns.child(self.pane(Pane::Combined, cx))
                })
            });
        div()
            .size_full()
            .min_h_0()
            .flex()
            .justify_center()
            .child(kit::ScrollArea::from_div(page).w_full().max_w(rems(72.)))
    }
}

fn status_label(status: ActionStatus) -> &'static str {
    match status {
        ActionStatus::Open => "Open",
        ActionStatus::Done => "Done",
        ActionStatus::Dropped => "Dropped",
    }
}

impl ActionsView {
    fn filters_bar(&self, cx: &Context<Self>) -> impl IntoElement {
        let meetings = self
            .results
            .as_ref()
            .map(|r| r.catalog.meetings.clone())
            .unwrap_or_default();
        div()
            .id("actions-filters")
            .role(Role::Group)
            .aria_label("Filter action items and decisions")
            .flex_none()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(kit::SPACE_2)
            .child(
                div().w(rems(20.)).max_w_full().child(
                    Input::new(&self.words)
                        .prefix(icon(SEARCH).text_color(cx.theme().muted_foreground))
                        .aria_label("Filter by words")
                        .cleanable(true),
                ),
            )
            .child(FilterPicker {
                id: "actions-meeting-filter",
                label: "Meeting",
                placeholder: "Meeting",
                options: meetings,
                selected: self
                    .filters
                    .meeting
                    .as_ref()
                    .map_or("", |id| id.as_str())
                    .into(),
                clearable: true,
                view: cx.weak_entity(),
                choose: |this, value, cx| {
                    this.filters.meeting = broscribe_core::MeetingId::parse(value).ok();
                    this.filter_changed(false, cx);
                },
            })
            // A named button, "Meeting date range, …", that opens the
            // calendar (the toolkit's picker could not be named).
            .child(
                div()
                    .id("actions-date-filter")
                    .flex_none()
                    .max_w_full()
                    .child(self.dates.clone()),
            )
            .when(self.filters != Filters::default(), |bar| {
                bar.child(caption_link(
                    "actions-clear",
                    "Clear filters",
                    false,
                    cx,
                    Self::clear,
                ))
            })
    }

    fn feedback(&self, cx: &Context<Self>) -> impl IntoElement {
        div()
            .flex_none()
            .flex()
            .flex_col()
            .gap(kit::SPACE_1)
            .when_some(self.results.as_ref(), |el, results| {
                let catalog = &results.catalog;
                el.when(!catalog.is_empty(), |el| {
                    let sources = [
                        (catalog.manual_actions, PluralKey::ActionsSourceManual),
                        (catalog.summary_meetings, PluralKey::ActionsSourceSummaries),
                    ]
                    .into_iter()
                    .filter(|(count, _)| *count > 0)
                    .map(|(count, key)| i18n::plural(key, count as u64, cx))
                    .collect::<Vec<_>>()
                    .join(" · ");
                    el.child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap_x(kit::SPACE_2)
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
            })
            .when(self.read.is_some(), |el| {
                el.child(kit::notice_line(
                    "actions-loading",
                    StatusKind::Pending,
                    "Loading action items and decisions…",
                    "",
                    None,
                    cx,
                ))
            })
            .when_some(self.read_error.as_deref(), |el, error| {
                el.child(kit::notice_line(
                    "actions-read-error",
                    StatusKind::Failed,
                    "Couldn't read action items and decisions",
                    error,
                    Some(
                        kit::text_action("actions-retry", "Try again", cx, |this, _, cx| {
                            this.read(true, false, cx);
                        })
                        .into_any_element(),
                    ),
                    cx,
                ))
            })
            .when_some(self.outcome.as_ref(), |el, (kind, text)| {
                el.child(kit::notice_line(
                    "actions-write-status",
                    *kind,
                    text.clone(),
                    "",
                    self.undo_offer(cx).map(|offer| {
                        let generation = offer.generation;
                        kit::text_action("actions-undo", "Undo", cx, move |this, window, cx| {
                            this.undo_shown(generation, window, cx);
                        })
                        .accessibility_label(format!("Undo status change for {}", offer.edit.text))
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
        // Every row but a due-date heading holds Tab stops; Tab reaches the
        // rows below the fold too.
        let tab_rows: std::rc::Rc<Vec<bool>> = std::rc::Rc::new(
            self.rows[pane.slot()]
                .iter()
                .map(|row| !matches!(row, Row::ActionGroup(_)))
                .collect(),
        );
        let (id, label, grow) = match pane {
            Pane::Actions => ("actions-list", "Action item list", 1.35),
            Pane::Decisions => ("decisions-list", "Decision list", 1.),
            Pane::Combined => (
                "actions-and-decisions-list",
                "Action items and decisions",
                1.,
            ),
        };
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
            .flex_grow(grow)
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
            .vertical_scrollbar(&list_state);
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
            Row::Actions => self.column_header(true, pane, cx).into_any_element(),
            Row::Decisions => self.column_header(false, pane, cx).into_any_element(),
            Row::ActionGroup(group) => {
                let count = rows[index + 1..]
                    .iter()
                    .take_while(|row| matches!(row, Row::Action(_)))
                    .count();
                let heading = heading(("action-due-heading", index), group.label())
                    .text_role(TextRole::Label)
                    .font_weight(FontWeight::SEMIBOLD)
                    .aria_level(3);
                #[cfg(test)]
                let heading = heading.test_support();
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(kit::SPACE_2)
                    .pt(kit::SPACE_1)
                    .pb(kit::SPACE_2)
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
                    .pb(kit::SPACE_2)
                    .child(
                        kit::text_action(
                            ("decision-meeting", item),
                            data::meeting_title(decision.meeting_title.as_deref()).to_owned(),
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
                        local_date(&decision.started_at),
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
                            "Action item · {} · {}",
                            action.text,
                            status_label(action.status)
                        ),
                    )
                } else {
                    let decision = &results.decisions[item];
                    (
                        format!(
                            "decision-row-{}-{}",
                            decision.meeting_id, decision.decision_id
                        ),
                        format!("Decision · {}", decision.text),
                    )
                };
                let same_group_row = |other: &Row| {
                    matches!(
                        (row, other),
                        (Row::Action(_), Row::Action(_)) | (Row::Decision(_), Row::Decision(_))
                    )
                };
                let first = index == 0 || !same_group_row(&rows[index - 1]);
                let last = rows.get(index + 1).is_none_or(|next| !same_group_row(next));
                let border = cx.theme().border;
                let row_bg = brand(cx).card;
                // Consecutive virtual rows paint a single list frame. The first
                // and last row supply the corners, and each row owns its top rule.
                let base = kit::selected_row(div().id(id).bg(row_bg), selected, focused, cx)
                    .spoken(Role::ListItem, spoken)
                    .flex()
                    .flex_col()
                    .gap(kit::SPACE_HALF)
                    .border_x_1()
                    .border_t_1()
                    .border_color(border)
                    .when(first, |row| row.rounded_t(kit::RADIUS_INSET))
                    .when(last, |row| row.rounded_b(kit::RADIUS_INSET).border_b_1())
                    .px(kit::SPACE_4)
                    .py(kit::SPACE_3)
                    .min_w_0()
                    .when(selected && focused, |row| row.aria_active_descendant());
                #[cfg(test)]
                let base = base.test_support();
                let inset = if matches!(row, Row::Action(_)) {
                    base.children(self.action_contents(item, pane, selected, cx))
                } else {
                    base.children(self.decision_contents(item, pane, selected, cx))
                };
                div()
                    .when(last, |group| group.pb(kit::SPACE_3))
                    .child(inset)
                    .into_any_element()
            }
        }
    }

    fn column_header(&self, actions: bool, pane: Pane, cx: &Context<Self>) -> impl IntoElement {
        let results = self.results.as_ref().expect("populated rows");
        let (id, name, count, caption, empty) = if actions {
            let count = results.actions.len();
            let caption = match (
                self.read.is_some() || self.read_error.is_some(),
                self.filters.status,
            ) {
                (true, _) => count_words(count, "item"),
                (false, Status::Open) => count_words(count, "open item"),
                (false, Status::Done) => count_words(count, "done item"),
                (false, Status::Dropped) => count_words(count, "dropped item"),
                (false, Status::All) => format!(
                    "{} · {} open",
                    count_words(count, "item"),
                    results
                        .actions
                        .iter()
                        .filter(|item| item.status == ActionStatus::Open)
                        .count(),
                ),
            };
            (
                "action-items-heading",
                "Action items",
                count,
                caption,
                if self.filters.status == Status::Done {
                    "Nothing done yet"
                } else {
                    "No action items match"
                },
            )
        } else {
            let count = results.decisions.len();
            (
                "decisions-heading",
                "Decisions",
                count,
                count_words(count, "decision"),
                "No decisions match",
            )
        };
        div()
            .flex()
            .flex_col()
            .gap(kit::SPACE_3)
            .pb(kit::SPACE_3)
            .child(
                div()
                    .id(id)
                    .spoken(Role::Heading, format!("{name} ({count})"))
                    .aria_level(2)
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(kit::SPACE_2)
                    .child(div().text_role(TextRole::Subheading).child(name))
                    .child(
                        div()
                            .text_role(TextRole::Caption)
                            .text_color(cx.theme().muted_foreground)
                            .child(caption),
                    ),
            )
            .child(if actions {
                self.action_filters(cx).into_any_element()
            } else {
                FilterPicker {
                    id: "actions-topic-filter",
                    label: "Topic",
                    placeholder: "Topic",
                    options: results.catalog.topics.clone(),
                    selected: self.filters.topic.clone().unwrap_or_default(),
                    clearable: true,
                    view: cx.weak_entity(),
                    choose: |this, value, cx| {
                        this.filters.topic = (!value.is_empty()).then(|| value.to_owned());
                        this.filter_changed(false, cx);
                    },
                }
                .into_any_element()
            })
            .when(count == 0, |el| {
                let id = if actions {
                    "no-action-items"
                } else {
                    "no-decisions"
                };
                el.child(
                    kit::desk_card(("actions-empty-section", usize::from(actions)), cx)
                        .rounded(kit::RADIUS_INSET)
                        .child(kit::empty_state(
                            id,
                            empty,
                            text_line(
                                ("actions-empty-section-body", usize::from(actions)),
                                Role::Label,
                                "Change or clear the filters to see more.",
                            )
                            .whitespace_normal(),
                            false,
                            None,
                            None,
                            cx,
                        )),
                )
            })
            .when(!actions && pane == Pane::Combined, |el| el.pt(kit::SPACE_1))
    }

    fn action_filters(&self, cx: &Context<Self>) -> impl IntoElement {
        let owners = self
            .results
            .as_ref()
            .expect("populated rows")
            .catalog
            .owners
            .clone();
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(kit::SPACE_2)
            .child(
                Status::OPTIONS.into_iter().enumerate().fold(
                    kit::ChoiceGroup::new(
                        div().flex().flex_wrap().max_w_full(),
                        "actions-status-filter",
                        "Action item status",
                    )
                    .segmented(),
                    |group, (index, (status, name))| {
                        group.option(kit::radio_option(
                            ("actions-status-choice", index),
                            name,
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
            .child(FilterPicker {
                id: "actions-owner-filter",
                label: "Owner",
                placeholder: "Owner",
                options: owners,
                selected: self
                    .filters
                    .owner
                    .as_ref()
                    .map_or("", PersonId::as_str)
                    .into(),
                clearable: true,
                view: cx.weak_entity(),
                choose: |this, value, cx| {
                    this.filters.owner = PersonId::parse(value).ok();
                    this.filter_changed(false, cx);
                },
            })
            .child(FilterPicker {
                id: "actions-due-filter",
                label: "Due date",
                placeholder: "Due",
                options: DUE_OPTIONS.clone(),
                selected: self.filters.due.label().into(),
                clearable: false,
                view: cx.weak_entity(),
                choose: |this, value, cx| {
                    this.filters.due = Due::OPTIONS
                        .iter()
                        .find(|(_, name)| *name == value)
                        .map_or(Due::Any, |(due, _)| *due);
                    this.filter_changed(false, cx);
                },
            })
    }

    fn action_contents(
        &self,
        index: usize,
        pane: Pane,
        selected: bool,
        cx: &Context<Self>,
    ) -> [AnyElement; 2] {
        let results = self.results.as_ref().expect("populated rows");
        let item = &results.actions[index];
        let status = status_label(item.status);
        let done = item.status == ActionStatus::Done;
        let edit = data::Edit::toggle(item);
        let checkbox_edit = edit.clone();
        let checkbox = Checkbox::new(("action-item-done", index))
            .checked(done)
            .disabled(self.write.is_some() || item.status == ActionStatus::Dropped)
            .flex_none()
            .accessibility_label(format!("Done: {}", item.text))
            .on_change(cx.listener(move |this, _, window, cx| {
                this.toggle_shown(checkbox_edit.clone(), pane, window, cx)
            }));
        let title = div()
            .flex()
            .items_start()
            .gap(kit::SPACE_2)
            .min_w_0()
            .child(checkbox)
            .child(
                text_line(("action-item-text", index), Role::Label, item.text.clone())
                    .text_role(TextRole::Body)
                    .flex_1()
                    .whitespace_normal()
                    .min_w_0()
                    .when(done, |title| {
                        title
                            .line_through()
                            .text_color(kit::row_metadata_colour(selected, cx))
                    }),
            );
        let overdue = data::group(item, results.today) == Group::Overdue;
        let due = item.due.map_or_else(
            || "No due date".into(),
            |date| {
                let date = date.format("%-d %b %Y");
                if overdue {
                    format!("Overdue · was due {date}")
                } else {
                    format!("Due {date}")
                }
            },
        );
        let due_id = ("action-item-due", index);
        let due = if overdue {
            kit::selected_flag(due_id, FlagKind::Attention, due, selected, cx).into_any_element()
        } else {
            kit::state_badge(due_id, BadgeTone::Quiet, due, cx)
                .when(selected, |badge| {
                    badge.text_color(kit::row_metadata_colour(true, cx))
                })
                .into_any_element()
        };
        let facts = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_x(kit::SPACE_2)
            .gap_y(kit::SPACE_HALF)
            .pl(kit::SPACE_4 + kit::SPACE_2)
            .min_w_0()
            .child(self.person(
                ("action-item-owner", index),
                item.owner_person_id.as_ref(),
                item.owner.as_deref(),
                "No owner",
                selected,
                cx,
            ))
            .child(due)
            .child(kit::state_badge(
                ("action-item-status", index),
                if done {
                    BadgeTone::Strong
                } else {
                    BadgeTone::Neutral
                },
                status,
                cx,
            ))
            .when(item.stale, |facts| {
                facts.child(metadata(
                    ("action-item-stale", index),
                    "Kept from an earlier summary",
                    selected,
                    cx,
                ))
            })
            .when(item.enrichment_stale, |facts| {
                facts.child(metadata(
                    ("action-item-summary-stale", index),
                    "Summary predates transcript changes",
                    selected,
                    cx,
                ))
            })
            .when(
                item.status == ActionStatus::Dropped && self.write.is_none(),
                |facts| {
                    facts.child(
                        kit::text_action(
                            ("action-item-restore", index),
                            "Reopen",
                            cx,
                            move |this, window, cx| {
                                this.toggle_shown(edit.clone(), pane, window, cx);
                            },
                        )
                        .accessibility_label(format!("Reopen action: {}", item.text)),
                    )
                },
            )
            .when(item.meeting_id.is_some(), |facts| {
                facts.child(self.source_link(
                    Row::Action(index),
                    pane,
                    data::meeting_title(item.meeting_title.as_deref()).to_owned(),
                    None,
                    selected,
                    cx,
                ))
            });
        [title.into_any_element(), facts.into_any_element()]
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
            ("Open meeting".into(), None)
        } else {
            let time = format_clock(decision.at_s);
            (
                format!("Decided at {time}"),
                Some(format!(
                    "Open the transcript at {}",
                    crate::ui::format::spoken_position(decision.at_s)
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
                "Speaker unknown",
                selected,
                cx,
            ))
            .child(metadata(
                ("decision-topics", index),
                if decision.topics.is_empty() {
                    "No topic".into()
                } else {
                    decision.topics.join(" · ")
                },
                selected,
                cx,
            ))
            .when(decision.enrichment_stale, |facts| {
                facts.child(metadata(
                    ("decision-stale", index),
                    "Summary predates transcript changes",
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
            let name = identity.accessible_name();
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
                .child(div().min_w_0().whitespace_normal().child(name))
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
        let (label, index) = match row {
            Row::Action(i) => ("action-item-meeting", i),
            Row::Decision(i) => ("decision-source", i),
            _ => unreachable!(),
        };
        let open_name = (matches!(row, Row::Decision(_)) && spoken.is_none()).then(|| {
            let decision = &self.results.as_ref().expect("populated rows").decisions[index];
            format!(
                "Open meeting {}",
                data::meeting_title(decision.meeting_title.as_deref())
            )
        });
        caption_link((label, index), title, selected, cx, move |this, _, cx| {
            this.open_source(source.clone(), pane, cx);
        })
        .when_some(open_name, |link, name| link.accessibility_label(name))
        .when_some(spoken, |link, description| link.tooltip(description))
    }
}

fn count_words(count: usize, noun: &str) -> String {
    let plural = if count == 1 { "" } else { "s" };
    format!("{count} {noun}{plural}")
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
