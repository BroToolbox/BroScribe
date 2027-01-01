//! The meeting's AI results and the speaker recap that is available before generation.

use super::templates::{ParsedResult, result_document};
use super::*;
use crate::ui::format::{due_labels_in, integer_in};
use crate::ui::kit::{Checkbox, DateField, DateSelection};
use crate::ui::rich_text::OpenLink;
use broscribe_core::summary_sources::{SourceState, SummarySources};
use gpui::FocusHandle;
use gpui::base::TestTextExt as _;
use gpui::component::popover::Popover;
use gpui::component::table::{Table, TableCell, TableHead, TableHeader, TableRow};
use gpui::component::{Disableable as _, IconName, Selectable as _};
use std::rc::Rc;

const READING_MEASURE: f32 = 42.;

#[derive(Clone, Copy, PartialEq, Eq)]
enum SortColumn {
    Owner,
    Due,
}

impl SortColumn {
    fn direction(self, descending: bool) -> Key {
        match (self, descending) {
            (Self::Owner, false) => Key::MeetingActionByName,
            (Self::Owner, true) => Key::MeetingActionReverseName,
            (Self::Due, false) => Key::MeetingActionSoonest,
            (Self::Due, true) => Key::MeetingActionLatest,
        }
    }
}

enum ActionEditorKind {
    Owner(Entity<PersonPicker>, ops::ActionOwnerExpectation),
    Due(Entity<DateField>),
}

struct ActionEditor {
    id: String,
    kind: ActionEditorKind,
    shown_due: Option<chrono::NaiveDate>,
    save_focus: FocusHandle,
    _subscription: Option<Subscription>,
}

#[derive(Clone, Debug, Default)]
pub(super) struct Sources {
    decisions: Vec<SourceState>,
    // Display order changes when the user sorts the table.
    actions: HashMap<String, (SourceState, bool)>,
}

impl Sources {
    pub(super) fn new(meeting: &Meeting, sources: &SummarySources<'_>) -> Self {
        let Some(result) = &meeting.enrichment else {
            return Self::default();
        };
        // A summary without any citations gets one notice, not one per row.
        if result.sources.is_empty() {
            return Self::default();
        }
        Self {
            decisions: result
                .decisions
                .iter()
                .map(|d| sources.decision(d))
                .collect(),
            actions: result
                .actions
                .iter()
                .map(|a| (a.id.clone(), (sources.action(a), a.is_user_edited())))
                .collect(),
        }
    }
}

#[derive(Default)]
pub(super) struct Overview {
    summary: Option<ParsedResult>,
    open_sources: BTreeSet<String>,
    /// Keep a link's exact target only while its transcript row has focus.
    pub(super) focused_source: Option<(u32, Subscription)>,
    sort: Option<(SortColumn, bool)>,
    action_editor: Option<ActionEditor>,
    /// The options button the last action editor opened from, by action:
    /// focus goes back to it when the editor closes (ACC-24).
    action_opener: Option<(String, FocusHandle)>,
}

impl Overview {
    pub(super) fn update(&mut self, data: &MeetingData, locale: Locale) {
        self.open_sources.clear();
        self.focused_source = None;
        let Some(result) = &data.meeting.enrichment else {
            self.summary = None;
            return;
        };
        let names = ResultNames {
            locale,
            meeting: &data.meeting,
            people: &data.people,
            line_people: &result.line_people,
        };
        if !self
            .summary
            .as_ref()
            .is_some_and(|old| old.matches(&result.summary, &names))
        {
            self.summary = Some(ParsedResult::new(&result.summary, &names));
        }
    }

    fn sort_by(&mut self, column: SortColumn) {
        let descending = matches!(self.sort, Some((current, false)) if current == column);
        self.sort = Some((column, descending));
    }

    fn rows(&self, data: &MeetingData, locale: Locale) -> Vec<ActionRow> {
        let mut rows = action_rows_in(locale, &data.meeting, &data.people);
        if let Some((column, descending)) = self.sort {
            rows.sort_by(|a, b| {
                let order = match column {
                    SortColumn::Owner => match (a.owner.is_empty(), b.owner.is_empty()) {
                        (false, false) => a.owner.to_lowercase().cmp(&b.owner.to_lowercase()),
                        (a, b) => return a.cmp(&b),
                    },
                    SortColumn::Due => match (a.due, b.due) {
                        (Some(a), Some(b)) => a.cmp(&b),
                        (a, b) => return a.is_none().cmp(&b.is_none()),
                    },
                };
                if descending { order.reverse() } else { order }
            });
        }
        rows
    }
}

impl MeetingView {
    pub(super) fn summary_section(&self, generation_below: bool, cx: &Context<Self>) -> AnyElement {
        let mut summary = kit::stack().w_full().when(generation_below, |summary| {
            summary.child(self.generate.clone())
        });
        if let Some(parsed) = &self.overview.summary {
            summary = summary.children(self.generate.read(cx).summary_run_details(cx));
            let blocks = &parsed.blocks;
            let mut document = kit::stack()
                .id("summary-reading")
                .debug_selector(|| "summary-reading".into())
                .w_full()
                .min_w_0()
                .max_w(rems(READING_MEASURE));
            if blocks.is_empty() {
                document = document.child(text_line(
                    "summary-no-text",
                    Role::Label,
                    i18n::t(Key::MeetingOverviewNoSummary, cx),
                ));
            } else {
                let templates = self.templates.downgrade();
                let open: OpenLink = Rc::new(move |url, _, cx| {
                    templates.update(cx, |tab, cx| tab.open_link(url, cx)).ok();
                });
                document = document.children(result_document(
                    "summary",
                    0,
                    i18n::t(Key::MeetingAboutSummary, cx),
                    blocks,
                    open,
                    cx,
                ));
            }
            if self
                .data
                .as_ref()
                .and_then(|d| d.meeting.enrichment.as_ref())
                .is_some_and(|e| {
                    e.sources.is_empty() && (!e.decisions.is_empty() || !e.actions.is_empty())
                })
            {
                document = document.child(
                    text_line(
                        "summary-no-sources",
                        Role::Label,
                        i18n::t(Key::SummarySourceUnavailable, cx),
                    )
                    .text_role(TextRole::Caption)
                    .text_color(cx.theme().muted_foreground),
                );
            }
            summary = summary.child(kit::as_ai_result(
                document.children(self.generate.read(cx).summary_credit(cx)),
                cx,
            ));
        }
        summary.into_any_element()
    }

    pub(super) fn overview_decisions(
        &self,
        data: &MeetingData,
        result: &Enrichment,
        cx: &Context<Self>,
    ) -> Option<Div> {
        if result.decisions.is_empty() {
            return None;
        }
        let locale = i18n::locale(cx);
        let names = ResultNames {
            locale,
            meeting: &data.meeting,
            people: &data.people,
            line_people: &result.line_people,
        };
        let items = result.decisions.iter().enumerate().map(|(ix, decision)| {
            let at = decision.at_s;
            let text = names.text(&decision.text);
            let who = names.who(decision.by_speaker, decision.by_name.as_deref());
            let time = spoken_position_in(locale, at);
            let sentence = crate::jobs::sentence(&text);
            let name = match &who {
                Some(who) => i18n::fmt(
                    Key::MeetingOverviewDecisionByAt,
                    &[("sentence", &sentence), ("name", who), ("time", &time)],
                    cx,
                ),
                None => i18n::fmt(
                    Key::MeetingOverviewDecisionAt,
                    &[("sentence", &sentence), ("time", &time)],
                    cx,
                ),
            };
            div()
                .id(("decision", ix))
                .spoken(Role::ListItem, name)
                .w_full()
                .min_w_0()
                .max_w(rems(READING_MEASURE))
                .flex()
                .flex_col()
                .gap(kit::SPACE_HALF)
                .pl(kit::SPACE_3)
                .border_l_2()
                .border_color(cx.theme().border)
                .child(
                    div()
                        .debug_selector(move || format!("decision-body-{ix}"))
                        .min_w_0()
                        .whitespace_normal()
                        .text_role(TextRole::Reading)
                        .child(text.clone()),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(kit::SPACE_1)
                        .text_role(TextRole::Caption)
                        .text_color(cx.theme().muted_foreground)
                        .children(who.map(|name| {
                            text_line(
                                ("decision-author", ix),
                                Role::Label,
                                i18n::fmt(Key::MeetingOverviewDecidedBy, &[("name", &name)], cx),
                            )
                            .min_w_0()
                        }))
                        .child(kit::focus_target(timestamp(("decision-at", ix), at, cx))),
                )
                .when_some(data.summary_sources.decisions.get(ix), |el, state| {
                    el.child(self.summary_source(
                        data,
                        format!("decision-source-{ix}"),
                        &text,
                        state,
                        false,
                        cx,
                    ))
                })
        });
        Some(
            kit::stack().child(
                kit::stack()
                    .id("decisions")
                    .role(Role::List)
                    .aria_label(i18n::t(Key::MeetingOverviewDecisions, cx))
                    .w_full()
                    .min_w_0()
                    .gap(kit::SPACE_3)
                    .children(items),
            ),
        )
    }

    fn show_transcript_at(&mut self, at: f64, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(data) = &self.data
            && !data.lines.is_empty()
        {
            let index = line_at(&data.lines, at).unwrap_or(0);
            self.set_tab(MeetingTab::Transcript, cx);
            self.following_transcript = false;
            self.select_transcript_row(index, window, cx);
        }
    }

    pub(super) fn source_link(
        &self,
        data: &MeetingData,
        key: SharedString,
        id: u32,
        cx: &Context<Self>,
    ) -> Button {
        let segment = &data.meeting.segments[data.segment_indices[&id]];
        let track = passages::track(&data.meeting, &segment.track, cx);
        let shown = data.meeting.clone();
        button(
            key,
            format_clock(segment.start),
            true,
            cx,
            move |view, window, cx| {
                // A reload can reuse a segment ID for different words.
                if !view
                    .data
                    .as_ref()
                    .is_some_and(|d| std::sync::Arc::ptr_eq(&d.meeting, &shown))
                {
                    return;
                }
                view.close_question(window, cx);
                if !view.translation.language().is_empty() {
                    view.select_translation("", window, cx);
                    if !view.translation.language().is_empty() {
                        return;
                    }
                }
                view.set_tab(MeetingTab::Transcript, cx);
                view.reveal_transcript_segment(id, true, window, cx);
                if let Some(row) = view.transcript_cursor {
                    let blur = cx.on_blur(&view.transcript_rows[row], window, |view, _, cx| {
                        view.overview.focused_source = None;
                        cx.notify();
                    });
                    view.overview.focused_source = Some((id, blur));
                }
            },
        )
        .link()
        .small()
        .map(tabular)
        .accessibility_label(i18n::fmt(
            Key::SummarySourceOpen,
            &[
                ("time", &spoken_position_in(i18n::locale(cx), segment.start)),
                ("track", track),
            ],
            cx,
        ))
    }

    fn summary_source(
        &self,
        data: &MeetingData,
        key: String,
        item: &str,
        state: &SourceState,
        edited: bool,
        cx: &Context<Self>,
    ) -> Div {
        let mut group = kit::stack()
            .min_w_0()
            .gap(kit::SPACE_HALF)
            .text_role(TextRole::Caption)
            .text_color(cx.theme().muted_foreground)
            .whitespace_normal();
        if edited {
            group = group.child(text_line(
                SharedString::from(format!("{key}-edited")),
                Role::Label,
                i18n::t(Key::SummarySourceEdited, cx),
            ));
        }
        let ids = match state {
            SourceState::Current(ids) => ids,
            SourceState::Stale | SourceState::Unavailable => {
                let label = if matches!(state, SourceState::Stale) {
                    Key::SummarySourceStale
                } else {
                    Key::SummarySourceUnavailable
                };
                return group.child(text_line(
                    SharedString::from(format!("{key}-status")),
                    Role::Label,
                    i18n::t(label, cx),
                ));
            }
        };
        let open = self.overview.open_sources.contains(&key);
        let label = i18n::plural(i18n::PluralKey::SummarySourceCheck, ids.len() as u64, cx);
        let toggle = key.clone();
        group = group.child(kit::focus_target(
            kit::disclosure(
                SharedString::from(key.clone()),
                label.clone(),
                open,
                cx,
                move |view, _, cx| {
                    if !view.overview.open_sources.remove(&toggle) {
                        view.overview.open_sources.insert(toggle.clone());
                    }
                    cx.notify();
                },
            )
            .small()
            .accessibility_label(format!("{label} · {item}")),
        ));
        if !open {
            return group;
        }
        for (i, &id) in ids.iter().enumerate() {
            let segment = &data.meeting.segments[data.segment_indices[&id]];
            let track = passages::track(&data.meeting, &segment.track, cx);
            let link =
                self.source_link(data, SharedString::from(format!("{key}-link-{i}")), id, cx);
            group = group
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(kit::SPACE_1)
                        .child(kit::focus_target(link))
                        .child(
                            text_line(
                                SharedString::from(format!("{key}-track-{i}")),
                                Role::Label,
                                track.to_owned(),
                            )
                            .min_w_0(),
                        ),
                )
                .child(
                    text_line(
                        SharedString::from(format!("{key}-text-{i}")),
                        Role::Label,
                        segment.text.clone(),
                    )
                    .w_full()
                    .min_w_0()
                    .whitespace_normal()
                    .text_color(cx.theme().foreground),
                );
        }
        group
    }

    fn action_sort(&self, column: SortColumn, stacked: bool, cx: &Context<Self>) -> Button {
        let (id, field, sort) = match column {
            SortColumn::Owner => (
                "sort-action-owner",
                Key::ActionsOwner,
                Key::MeetingActionSortOwner,
            ),
            SortColumn::Due => (
                "sort-action-due",
                Key::MeetingActionDue,
                Key::MeetingActionSortDue,
            ),
        };
        let active = self
            .overview
            .sort
            .filter(|(selected, _)| *selected == column);
        let field = i18n::t(field, cx);
        let name = i18n::t(sort, cx);
        let help = active.map_or(name, |(_, descending)| {
            i18n::t(column.direction(descending), cx)
        });
        button(id, "", true, cx, move |this: &mut Self, _, cx| {
            this.overview.sort_by(column);
            cx.notify();
        })
        .ghost()
        .xsmall()
        .selected(active.is_some())
        .when(active.is_some() || !stacked, |button| {
            button.icon(match active {
                Some((_, true)) => IconName::ChevronDown,
                Some((_, false)) => IconName::ChevronUp,
                None => IconName::SortAscending,
            })
        })
        .when(stacked, |button| {
            button.child(
                div()
                    .text_role(TextRole::Caption)
                    .child(field)
                    .test_text(field),
            )
        })
        .tooltip(help)
        .accessibility_label(name)
    }

    pub(super) fn overview_actions(
        &self,
        data: &MeetingData,
        wide: bool,
        cx: &Context<Self>,
    ) -> Option<Div> {
        let locale = i18n::locale(cx);
        let rows = self.overview.rows(data, locale);
        let detached_editor = self.overview.action_editor.as_ref().and_then(|editor| {
            (matches!(editor.kind, ActionEditorKind::Due(_))
                && !rows.iter().any(|row| row.id == editor.id))
            .then(|| self.action_editor_panel(cx))
        });
        if rows.is_empty() {
            return detached_editor;
        }
        let today = chrono::Local::now().date_naive();
        let due_date = |row: &ActionRow| {
            row.due.map(|day| {
                let overdue = row.open && day < today;
                let caption = (!wide).then_some(Key::FormatDueOn);
                let (shown, spoken) = due_labels_in(locale, day, today, overdue, caption);
                (shown, spoken, overdue)
            })
        };
        if !wide {
            let list = kit::as_inset(kit::stack(), cx)
                .id("actions-list")
                .w_full()
                .min_w_0()
                .gap_0()
                .role(Role::List)
                .aria_label(i18n::t(Key::MeetingActionList, cx))
                .children(rows.iter().enumerate().map(|(ix, row)| {
                    let mut caption = div()
                        .flex()
                        .flex_wrap()
                        .gap_2()
                        .items_center()
                        .text_role(TextRole::Caption);
                    if !row.owner.is_empty() {
                        caption = caption.child(text_line(
                            ("action-owner", ix),
                            Role::Label,
                            row.owner.clone(),
                        ));
                    }
                    if let Some((shown, spoken, overdue)) = due_date(row) {
                        caption = caption
                            .child(
                                div()
                                    .id(("action-due", ix))
                                    .spoken(Role::Label, spoken)
                                    .child(shown),
                            )
                            .when(overdue, |el| {
                                el.child(attention_badge(i18n::t(Key::ActionsOverdue, cx), cx))
                            });
                    }
                    caption = caption.child(kit::focus_target(timestamp(
                        ("action-at", ix),
                        row.at_s,
                        cx,
                    )));
                    kit::stack()
                        .id(("action-summary", ix))
                        .w_full()
                        .min_w_0()
                        .gap(kit::SPACE_1)
                        .p(kit::SPACE_2)
                        .when(ix > 0, |row| {
                            row.border_t_1().border_color(cx.theme().border)
                        })
                        .role(Role::ListItem)
                        .aria_label(i18n::fmt(
                            Key::MeetingActionNumber,
                            &[("number", &integer_in(locale, ix + 1))],
                            cx,
                        ))
                        .child(
                            div()
                                .flex()
                                .w_full()
                                .min_w_0()
                                .items_start()
                                .gap(kit::SPACE_2)
                                .child(
                                    div()
                                        .flex_none()
                                        .child(kit::focus_target(self.action_checkbox(row, cx))),
                                )
                                .child(self.action_text(data, ix, row, cx).flex_1())
                                .child(
                                    div()
                                        .flex_none()
                                        .child(kit::focus_target(self.action_controls(row, cx))),
                                ),
                        )
                        .child(caption.pl(kit::CONTROL_SM).max_w_full())
                        .opens_context_menu(
                            Self::action_menu_name(row, cx),
                            Self::action_menu_builder(row, self.busy.is_none(), cx),
                        )
                }));
            return Some(
                kit::stack()
                    .w_full()
                    .min_w_0()
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap(kit::SPACE_2)
                            .items_center()
                            .id("meeting-action-sort")
                            .track_focus(&self.action_sort_focus)
                            .child(kit::focus_target(self.action_sort(
                                SortColumn::Owner,
                                true,
                                cx,
                            )))
                            .child(kit::focus_target(self.action_sort(
                                SortColumn::Due,
                                true,
                                cx,
                            ))),
                    )
                    .when_some(self.overview.sort, |sort, (column, descending)| {
                        let words = i18n::t(column.direction(descending), cx);
                        sort.child(
                            text_line("action-sort-direction", Role::Label, words)
                                .w_full()
                                .min_w_0()
                                .whitespace_normal()
                                .text_role(TextRole::Caption)
                                .text_color(cx.theme().muted_foreground)
                                .test_text(words),
                        )
                    })
                    .child(list)
                    .children(detached_editor),
            );
        }

        let header = TableHeader::new().child(
            TableRow::new().children(ACTION_COLUMNS.iter().enumerate().map(
                |(ix, (name, width))| {
                    let content = div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .child(text_line(
                            ("action-column", ix),
                            Role::Label,
                            i18n::t(*name, cx),
                        ))
                        .when(ix == 2, |el| {
                            el.child(self.action_sort(SortColumn::Owner, false, cx))
                        })
                        .when(ix == 3, |el| {
                            el.child(self.action_sort(SortColumn::Due, false, cx))
                        });
                    let cell = TableHead::new().child(content).px_1();
                    match width {
                        Some(w) => cell.w(rems(*w)).flex_none(),
                        None => cell.flex_1().min_w(rems(12.)),
                    }
                },
            )),
        );
        let table = Table::new()
            .w_full()
            .min_w_0()
            .accessibility_label(i18n::t(Key::MeetingAboutActions, cx))
            .child(header)
            .children(rows.iter().enumerate().map(|(ix, row)| {
                let due_date = due_date(row);
                let due_cell = match due_date {
                    Some((shown, spoken, overdue)) => kit::stack()
                        .child(
                            div()
                                .id(("action-due", ix))
                                .spoken(Role::Label, spoken)
                                .child(shown),
                        )
                        .when(overdue, |el| {
                            el.child(attention_badge(i18n::t(Key::ActionsOverdue, cx), cx))
                        }),
                    None => kit::stack().child(text_line(
                        ("action-due", ix),
                        Role::Label,
                        i18n::t(Key::ActionsNoDue, cx),
                    )),
                };
                let owner = if row.owner.is_empty() {
                    i18n::t(Key::ActionsNoOwner, cx)
                } else {
                    &row.owner
                };
                TableRow::new()
                    .id(SharedString::from(format!("action-row-{}", row.id)))
                    .child(
                        TableCell::new()
                            .w(rems(2.5))
                            .flex_none()
                            .px_1()
                            .child(kit::focus_target(self.action_checkbox(row, cx))),
                    )
                    .child(
                        TableCell::new().flex_1().min_w(rems(12.)).px_1().child(
                            self.action_text(data, ix, row, cx)
                                .id(("action-context", ix))
                                .opens_context_menu(
                                    Self::action_menu_name(row, cx),
                                    Self::action_menu_builder(row, self.busy.is_none(), cx),
                                ),
                        ),
                    )
                    .child(
                        TableCell::new()
                            .w(rems(9.))
                            .flex_none()
                            .px_1()
                            .child(text_line(
                                ("action-owner", ix),
                                Role::Label,
                                owner.to_owned(),
                            )),
                    )
                    .child(
                        TableCell::new()
                            .w(rems(7.))
                            .flex_none()
                            .px_1()
                            .child(due_cell),
                    )
                    .child(
                        TableCell::new().w(rems(6.5)).flex_none().px_1().child(
                            div()
                                .flex()
                                .items_center()
                                .child(timestamp(("action-at", ix), row.at_s, cx))
                                .child(kit::focus_target(self.action_controls(row, cx))),
                        ),
                    )
            }));
        Some(
            div()
                .w_full()
                .child(div().id("actions-table").child(table))
                .children(detached_editor),
        )
    }

    /// The action's options menu, named as its options button is.
    fn action_menu_name(row: &ActionRow, cx: &App) -> String {
        i18n::fmt(Key::ActionsOptions, &[("text", &row.action)], cx)
    }

    fn action_menu_builder(
        row: &ActionRow,
        enabled: bool,
        cx: &Context<Self>,
    ) -> impl Fn(kit::MenuItems, &mut Window, &mut App) -> kit::MenuItems + 'static + use<> {
        let view = cx.weak_entity();
        let row = row.clone();
        move |menu, _, cx| {
            let item = |key, status| {
                let id = row.id.clone();
                let shown = row.status_version;
                let view = view.clone();
                kit::MenuItem::new(i18n::t(key, cx))
                    .disabled(!enabled)
                    .on_click(move |window, cx| {
                        let _ = view.update(cx, |this, cx| {
                            this.set_action_status(id.clone(), shown, status, window, cx)
                        });
                    })
            };
            let edit = |key, owner| {
                let id = row.id.clone();
                let view = view.clone();
                let due = row.due;
                kit::MenuItem::new(i18n::t(key, cx))
                    .disabled(!enabled)
                    .on_click(move |window, cx| {
                        let _ = view.update(cx, |this, cx| {
                            this.open_action_editor(id.clone(), owner, due, window, cx)
                        });
                    })
            };
            let at = row.at_s;
            menu.width(gpui::rems(16.))
                .when(!row.dropped, |menu| {
                    menu.item(if row.done {
                        item(Key::MeetingActionReopen, ActionStatus::Open).icon(IconName::Undo)
                    } else {
                        item(Key::MeetingActionMarkDone, ActionStatus::Done).icon(IconName::Check)
                    })
                })
                .item(edit(Key::MeetingActionChangeOwner, true).icon(IconName::User))
                .item(edit(Key::MeetingActionChangeDue, false).icon(IconName::Calendar))
                .when(at.is_finite() && at > 0., |menu| {
                    let view = view.clone();
                    menu.item(
                        kit::MenuItem::new(i18n::fmt(
                            Key::MeetingActionShowTranscript,
                            &[("time", &crate::views::generate::elapsed_text(at as i64))],
                            cx,
                        ))
                        .on_click(move |window, cx| {
                            let _ =
                                view.update(cx, |this, cx| this.show_transcript_at(at, window, cx));
                        }),
                    )
                })
                .separator()
                .item(if row.dropped {
                    item(Key::ActionsRestore, ActionStatus::Open).icon(IconName::Undo)
                } else {
                    item(Key::ActionsDrop, ActionStatus::Dropped).icon(IconName::Minus)
                })
        }
    }

    fn action_controls(&self, row: &ActionRow, cx: &Context<Self>) -> AnyElement {
        let name = Self::action_menu_name(row, cx);
        let trigger = Button::new(SharedString::from(format!("action-menu-{}", row.id)))
            .icon(IconName::Ellipsis)
            .ghost()
            .small()
            .tooltip(i18n::t(Key::ActionsOptionsLabel, cx))
            .accessibility_label(name.clone());
        // The handle focus goes back to from the editor the menu opens.
        let opener = self
            .overview
            .action_opener
            .as_ref()
            .filter(|(id, _)| id == &row.id)
            .map(|(_, focus)| focus.clone());
        let Some(editor) = self
            .overview
            .action_editor
            .as_ref()
            .filter(|editor| editor.id == row.id)
        else {
            return trigger
                .opens_menu(
                    name,
                    Self::action_menu_builder(row, self.busy.is_none(), cx),
                )
                .align_end()
                .row_context_keys()
                .when_some(opener, |menu, focus| menu.opener(&focus))
                .into_any_element();
        };
        let editor_focus = match &editor.kind {
            ActionEditorKind::Due(field) => field.read(cx).focus_handle(cx),
            ActionEditorKind::Owner(picker, _) => picker.read(cx).search_focus(cx),
        };
        let trigger = trigger.when_some(opener, |trigger, focus| trigger.track_focus(&focus));
        let view = cx.weak_entity();
        let close = cx.listener(|this, open: &bool, window, cx| {
            if !open {
                this.close_action_editor(window, cx);
            }
        });
        Popover::new(format!("action-editor-{}", row.id))
            .trigger(trigger)
            .open(true)
            .track_focus(&editor_focus)
            .overlay_closable(false)
            .on_open_change(close)
            .content(kit::layered(
                "action-editor-layer",
                i18n::t(Key::MeetingActionEditor, cx),
                move |_, _, cx| {
                    view.update(cx, |this, cx| this.action_editor_panel(cx))
                        .unwrap_or_else(|_| div())
                },
            ))
            .into_any_element()
    }

    fn open_action_editor(
        &mut self,
        id: String,
        owner: bool,
        due: Option<chrono::NaiveDate>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.busy.is_some() {
            return;
        }
        self.edit_status.remove(&EditTarget::Action(id.clone()));
        let (kind, subscription) = if owner {
            let Some(meeting) = self.data.as_ref().map(|data| &data.meeting) else {
                return;
            };
            let Some(action) = meeting
                .enrichment
                .as_ref()
                .and_then(|result| result.actions.iter().find(|action| action.id == id))
            else {
                return;
            };
            let shown_owner = ops::ActionOwnerExpectation::capture(meeting, action);
            let state = self.state.clone();
            let picker = cx.new(|cx| {
                let mut picker =
                    PersonPicker::new(state, i18n::t(Key::MeetingActionOwner, cx), window, cx);
                picker.set_existing_only();
                picker.constrain_results();
                picker
            });
            let action = id.clone();
            let subscription = cx.subscribe_in(
                &picker,
                window,
                move |this: &mut Self, _, event: &PersonPickerEvent, window, cx| {
                    if !this
                        .overview
                        .action_editor
                        .as_ref()
                        .is_some_and(|e| e.id == action)
                    {
                        return;
                    }
                    match event {
                        PersonPickerEvent::Picked(PersonChoice::Existing(owner)) => this
                            .save_action_edit(
                                action.clone(),
                                ops::ActionEdit {
                                    owner: Some(owner.clone()),
                                    ..Default::default()
                                },
                                window,
                                cx,
                            ),
                        PersonPickerEvent::Cancelled => this.close_action_editor(window, cx),
                        PersonPickerEvent::Picked(PersonChoice::Typed(_)) => {}
                    }
                },
            );
            (
                ActionEditorKind::Owner(picker, shown_owner),
                Some(subscription),
            )
        } else {
            self.about_expansion.open(about::Section::Actions);
            let field = cx.new(|cx| {
                let mut field = DateField::single(
                    "action-due-date",
                    i18n::t(Key::ActionsDue, cx),
                    i18n::t(Key::MeetingActionChooseDate, cx),
                    window,
                    cx,
                );
                field.set_date(DateSelection::Single(due), window, cx);
                field
            });
            (ActionEditorKind::Due(field), None)
        };
        if self
            .overview
            .action_opener
            .as_ref()
            .is_none_or(|(opener, _)| opener != &id)
        {
            self.overview.action_opener = Some((id.clone(), cx.focus_handle()));
        }
        self.overview.action_editor = Some(ActionEditor {
            id,
            kind,
            shown_due: due,
            save_focus: cx.focus_handle(),
            _subscription: subscription,
        });
        cx.notify();
    }

    pub(super) fn relabel_action_editor(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = &self.overview.action_editor else {
            return;
        };
        match &editor.kind {
            ActionEditorKind::Owner(picker, _) => picker.update(cx, |picker, cx| {
                picker.set_label(i18n::t(Key::MeetingActionOwner, cx), cx);
            }),
            ActionEditorKind::Due(field) => field.update(cx, |field, cx| {
                field.relabel(
                    i18n::t(Key::ActionsDue, cx),
                    i18n::t(Key::MeetingActionChooseDate, cx),
                    cx,
                );
            }),
        }
    }

    fn action_editor_panel(&self, cx: &Context<Self>) -> Div {
        let Some(editor) = &self.overview.action_editor else {
            return div();
        };
        let id = editor.id.clone();
        let mut panel = div().flex().flex_col().gap_2().w(rems(22.)).max_w_full();
        match &editor.kind {
            ActionEditorKind::Owner(person, _) => {
                panel = panel.child(person.clone()).child(
                    button(
                        "action-clear-owner",
                        i18n::t(Key::MeetingActionClearOwner, cx),
                        true,
                        cx,
                        move |this, window, cx| {
                            this.save_action_edit(
                                id.clone(),
                                ops::ActionEdit {
                                    clear_owner: true,
                                    ..Default::default()
                                },
                                window,
                                cx,
                            );
                        },
                    )
                    .ghost()
                    .small(),
                );
            }
            ActionEditorKind::Due(field) => {
                let field = field.clone();
                panel = panel
                    .child(text_line(
                        "action-due-label",
                        Role::Label,
                        i18n::t(Key::ActionsDue, cx),
                    ))
                    .child(field.clone())
                    .children(self.edit_line(
                        &EditTarget::Action(id.clone()),
                        "action-due-write",
                        cx,
                    ))
                    .child(kit::confirm_actions(
                        button(
                            "action-cancel-due",
                            i18n::t(Key::CommonCancel, cx),
                            true,
                            cx,
                            |this, window, cx| {
                                this.close_action_editor(window, cx);
                            },
                        )
                        .outline(),
                        button(
                            "action-save-due",
                            i18n::t(Key::ActionsSave, cx),
                            true,
                            cx,
                            move |this, window, cx| {
                                let due = field.read(cx).date(cx).start();
                                this.save_action_edit(
                                    id.clone(),
                                    ops::ActionEdit {
                                        due,
                                        clear_due: due.is_none(),
                                        ..Default::default()
                                    },
                                    window,
                                    cx,
                                );
                            },
                        )
                        .track_focus(&editor.save_focus)
                        .map(|button| kit::primary(button, false, cx)),
                        cx,
                    ));
            }
        }
        panel.when(
            matches!(editor.kind, ActionEditorKind::Owner(..)),
            |panel| {
                panel.children(
                    self.edit_line(
                        &EditTarget::Action(editor.id.clone()),
                        "action-owner-write",
                        cx,
                    )
                    .map(|line| line.debug_selector(|| "action-owner-write".into())),
                )
            },
        )
    }

    /// Closes the action editor and gives focus back to the options button
    /// it opened from.
    pub(super) fn close_action_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.overview.action_editor.take().is_none() {
            return;
        }
        if let Some((_, focus)) = &self.overview.action_opener {
            focus.focus(window, cx);
        }
        cx.notify();
    }

    fn save_action_edit(
        &mut self,
        action: String,
        mut edit: ops::ActionEdit,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let due_editor = |view: &MeetingView, cx: &App| {
            let editor = view.overview.action_editor.as_ref()?;
            let ActionEditorKind::Due(field) = &editor.kind else {
                return None;
            };
            Some((
                field.entity_id(),
                field.read(cx).date(cx).start(),
                editor.shown_due,
            ))
        };
        let saved_editor = self
            .overview
            .action_editor
            .as_ref()
            .filter(|editor| editor.id == action);
        let saving_focus = saved_editor.map(|editor| editor.save_focus.clone());
        let saving_date = due_editor(self, cx);
        edit.expected_due = saving_date.map(|(_, _, shown)| shown);
        if let Some(ActionEditorKind::Owner(_, shown)) = saved_editor.map(|editor| &editor.kind) {
            edit.expected_owner = Some(shown.clone());
        }
        let id = self.meeting_id.clone();
        self.run_write_then(
            EditTarget::Action(action.clone()),
            Key::MeetingWaitAction,
            window,
            cx,
            move |lib| {
                ops::with_index(lib, |tx, index| {
                    ops::edit_action(tx, index, &id, &action, edit)
                })
            },
            move |view, result, window, cx| {
                let committed_due = result.as_ref().ok().map(|action| action.due);
                let notice = Notice::action_result(result, Key::ActionsUpdated);
                if notice.kind() != StatusKind::Failed
                    && view
                        .overview
                        .action_editor
                        .as_ref()
                        .is_some_and(|editor| Some(&editor.save_focus) == saving_focus.as_ref())
                {
                    if due_editor(view, cx) == saving_date {
                        view.close_action_editor(window, cx);
                    } else if let Some(due) = committed_due
                        && let Some(editor) = view.overview.action_editor.as_mut()
                    {
                        // The same editor already contains the next draft.
                        editor.shown_due = due;
                    }
                }
                notice
            },
        );
    }

    fn action_checkbox(&self, row: &ActionRow, cx: &Context<Self>) -> Checkbox {
        let id = row.id.clone();
        let shown = row.status_version;
        let pending = self
            .busy
            .as_ref()
            .is_some_and(|(active, _)| active == &EditTarget::Action(id.clone()));
        Checkbox::new(SharedString::from(format!("action-done-{id}")))
            .checked(row.done)
            .disabled(pending || row.dropped)
            .when(row.dropped, |checkbox| {
                checkbox.tooltip(i18n::t(Key::MeetingActionRestoreFirst, cx))
            })
            .accessibility_label(i18n::fmt(
                Key::ActionsDoneNamed,
                &[("text", &row.action)],
                cx,
            ))
            .on_change(cx.listener(move |this, checked, window, cx| {
                let status = if *checked {
                    ActionStatus::Done
                } else {
                    ActionStatus::Open
                };
                this.set_action_status(id.clone(), shown, status, window, cx);
            }))
    }

    fn action_text(
        &self,
        data: &MeetingData,
        ix: usize,
        row: &ActionRow,
        cx: &Context<Self>,
    ) -> Div {
        let spoken = if row.stale {
            i18n::fmt(Key::MeetingActionStaleNamed, &[("text", &row.action)], cx)
        } else if row.dropped {
            i18n::fmt(Key::MeetingActionDroppedNamed, &[("text", &row.action)], cx)
        } else {
            row.action.clone()
        };
        kit::stack()
            .min_w_0()
            .gap_1()
            .child(
                div()
                    .debug_selector(move || format!("action-body-{ix}"))
                    .w_full()
                    .min_w_0()
                    .whitespace_normal()
                    .id(("action-text", ix))
                    .spoken(Role::Label, spoken)
                    .text_role(TextRole::Reading)
                    .when(row.done || row.dropped, |el| {
                        el.line_through().text_color(cx.theme().muted_foreground)
                    })
                    .child(row.action.clone()),
            )
            .when(row.stale, |el| {
                el.child(kit::badge(
                    kit::BadgeTone::Outline,
                    i18n::t(Key::ActionsStale, cx),
                    cx,
                ))
            })
            .when(row.dropped, |el| {
                el.child(kit::badge(
                    kit::BadgeTone::Outline,
                    i18n::t(Key::MeetingActionDropped, cx),
                    cx,
                ))
            })
            .when_some(
                data.summary_sources.actions.get(&row.id),
                |el, (state, edited)| {
                    el.child(self.summary_source(
                        data,
                        format!("action-source-{}", row.id),
                        &row.action,
                        state,
                        *edited,
                        cx,
                    ))
                },
            )
            .when(
                self.overview
                    .action_editor
                    .as_ref()
                    .is_none_or(|editor| editor.id != row.id),
                |el| {
                    el.children(self.edit_line(
                        &EditTarget::Action(row.id.clone()),
                        ("action-status", ix),
                        cx,
                    ))
                },
            )
    }
}

fn timestamp(id: impl Into<ElementId>, at: f64, cx: &Context<MeetingView>) -> Button {
    button(
        id,
        crate::views::generate::elapsed_text(at.max(0.) as i64),
        true,
        cx,
        move |this, window, cx| this.show_transcript_at(at, window, cx),
    )
    .link()
    .small()
    .map(tabular)
    .tooltip(i18n::fmt(
        Key::MeetingActionShowTranscript,
        &[("time", &spoken_position_in(i18n::locale(cx), at))],
        cx,
    ))
}

pub(super) fn visible_topics(result: &Enrichment) -> impl Iterator<Item = &str> {
    result
        .topics
        .iter()
        .map(String::as_str)
        .filter(|topic| !topic.trim().is_empty())
}

pub(super) fn topics(result: &Enrichment, cx: &Context<MeetingView>) -> Option<Div> {
    let topics: Vec<&str> = visible_topics(result).collect();
    if topics.is_empty() {
        return None;
    }
    let locale = i18n::locale(cx);
    let radius = cx.theme().radius_lg;
    Some(
        kit::stack().child(
            div()
                .id("overview-topic-list")
                .role(Role::List)
                .aria_label(i18n::t_in(locale, Key::MeetingOverviewTopics))
                .flex()
                .flex_wrap()
                .gap_2()
                .children(topics.into_iter().enumerate().map(|(ix, topic)| {
                    let target = topic.to_owned();
                    let label =
                        i18n::fmt_in(locale, Key::MeetingOverviewOpenTopic, &[("topic", topic)]);
                    div()
                        .id(("overview-topic", ix))
                        .spoken(Role::ListItem, target.clone())
                        .child(
                            kit::design_button(
                                ("overview-topic-link", ix),
                                target.clone(),
                                kit::ActionStyle {
                                    variant: kit::ActionVariant::Outline,
                                    size: kit::ActionSize::Small,
                                    ..Default::default()
                                },
                                cx,
                                move |this, _, cx| {
                                    let topic = target.clone();
                                    this.state.update(cx, |_, cx| {
                                        cx.emit(crate::state::AppEvent::OpenTopicMeetings(topic));
                                    });
                                },
                            )
                            .role(Role::Link)
                            .rounded(radius)
                            .accessibility_label(label.clone())
                            .tooltip(label),
                        )
                })),
        ),
    )
}

fn attention_badge(label: &str, cx: &App) -> Div {
    kit::badge(kit::BadgeTone::Attention, label.to_owned(), cx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::a11y_tree::draw_and_read;
    use crate::ui::kit::dialog_gate::{click, draw};
    use crate::ui::spoken_log::{assert_distinct, assert_shown, node, while_building};
    use gpui::{TestAppContext, VisualTestContext};

    fn result() -> Enrichment {
        serde_json::from_value(json!({
            "provider": "synthetic",
            "created_at": "2026-11-15T00:00:00Z",
            "summary": "## Release recap\n\nThe team **agreed**.\n\n- Plan the release.",
            "instructions": "Use synthetic examples.",
            "stale": true,
            "decisions": [
                {"id":"d1","text":"Ship the beta","at_s":0.0,"by_name":"Liro Sample"},
                {"id":"d2","text":"Review the draft","at_s":10.0}
            ],
            "actions": [
                {"id":"a1","text":"Draft the plan","at_s":10.0,"owner_name":"Zeno Sample","due":"2000-01-01","stale":true},
                {"id":"a2","text":"Book the room","at_s":0.0,"owner_name":"Cato Sample","due":"2099-01-01","status":"done"},
                {"id":"a3","text":"Send the notes","at_s":0.0}
            ],
            "topics": ["Beta planning", "Release notes"]
        })).unwrap()
    }

    #[gpui::test]
    fn summary_credit_and_header_actions_fit_in_about(cx: &mut TestAppContext) {
        use super::super::tests::{fake_cli, meeting_control_bounds, meeting_test_shell, reply};
        use crate::views::person_picker::fixtures;
        use broscribe_core::config::ReadingSize;

        let dir = tempfile::tempdir().unwrap();
        reply(
            dir.path(),
            json!({"providers": [{
                "id": "synthetic",
                "name": "Local notes model for the synthetic telescope observatory planning team",
                "purpose": "llm",
                "location": "local",
                "enabled": true,
                "consented": true
            }]}),
        );
        let (app, lib, fixture) =
            fixtures::state_with_fake_cli(cx, dir.path(), fake_cli(dir.path()));
        let mut enrichment = result();
        enrichment.stale = false;
        enrichment.instructions = None;
        let expected = crate::ui::format::local_date_time_in(
            crate::i18n::Locale::EnUs,
            &enrichment.created_at,
        );
        lib.write(|tx| {
            let mut meeting = lib.load_meeting(&fixture.meeting)?;
            meeting.enrichment = Some(enrichment);
            tx.save_meeting(&meeting)
        })
        .unwrap();
        app.update(cx, |state, cx| state.open_meeting(fixture.meeting, cx));
        let size = gpui::size(1440_u32.into(), 900_u32.into());
        let (shell, window) = meeting_test_shell(cx, app.clone(), size);
        let view = shell.read_with(cx, |shell, _| shell.meeting_view().unwrap().clone());
        let mut visual = VisualTestContext::from_window(window, cx);
        for reading_size in [ReadingSize::Standard, ReadingSize::Largest] {
            app.update(&mut visual, |state, cx| {
                let mut config = state.config().clone();
                config.appearance.reading_size = reading_size;
                state.set_config(config, cx);
            });
            visual.run_until_parked();
            draw(&mut visual);
            visual.update(|window, cx| {
                view.update(cx, |view, cx| {
                    view.focus_about(super::super::about::Section::Summary, window, cx);
                });
            });
            draw(&mut visual);
            let heading = meeting_control_bounds(&mut visual, "about-summary");
            let copy = meeting_control_bounds(&mut visual, "overview-copy");
            let regenerate = meeting_control_bounds(&mut visual, "regenerate");
            let card = visual.debug_bounds("summary-reading").unwrap();
            let credit = visual.debug_bounds("enrichment-credit").unwrap();
            assert!(
                copy.right() <= regenerate.left(),
                "{copy:?}, {regenerate:?}"
            );
            let column = visual.debug_bounds("meeting-about").unwrap();
            assert!(
                regenerate.right() <= column.right(),
                "{regenerate:?}, {column:?}"
            );
            assert!(
                regenerate.bottom() <= card.top(),
                "{regenerate:?}, {card:?}"
            );
            if reading_size == ReadingSize::Standard {
                assert!(heading.right() <= copy.left(), "{heading:?}, {copy:?}");
                assert!(heading.top() <= copy.center().y && copy.center().y <= heading.bottom());
            } else {
                assert!(heading.bottom() <= copy.top(), "{heading:?}, {copy:?}");
            }
            visual.update(|window, _| {
                let texts = gpui::base::test_support::texts(window);
                let text = texts
                    .iter()
                    .find(|text| text.text().starts_with("AI summary · Local notes model"))
                    .expect("full visible summary credit");
                assert!(text.text().ends_with(&expected), "{text:?}");
                assert!(card.left() < credit.left() && credit.right() < card.right());
                assert!(
                    text.bounds().left() >= credit.left()
                        && text.bounds().right() <= credit.right(),
                    "{text:?} in {credit:?}"
                );
                if reading_size == ReadingSize::Standard {
                    assert!(text.bounds().size.height > window.rem_size(), "{text:?}");
                }
            });
        }
    }

    #[gpui::test]
    fn long_decisions_and_actions_wrap_inside_about_at_both_sizes(cx: &mut TestAppContext) {
        use super::super::{about::Section, tests::open_edited};

        let (handle, _, _, _, _dir) = open_edited(cx, |meeting, _| {
            let mut enrichment = result();
            let sentence =
                "Send the updated schedule and confirm the crew’s availability for each shift. ";
            enrichment.decisions[0].text = sentence.repeat(4);
            enrichment.actions[0].text = sentence.repeat(4);
            meeting.enrichment = Some(enrichment);
        });
        let mut visual = VisualTestContext::from_window(handle.into(), cx);
        visual.simulate_resize(gpui::size(1440_u32.into(), 900_u32.into()));
        for rem in [gpui::Pixels::from(16_u32), gpui::Pixels::from(32_u32)] {
            visual.update(|window, _| window.set_rem_size(rem));
            draw(&mut visual);
            for (section, id) in [
                (Section::Decisions, "decision-body-0"),
                (Section::Actions, "action-body-0"),
            ] {
                handle
                    .update(&mut visual, |view, window, cx| {
                        view.focus_about(section, window, cx);
                    })
                    .unwrap();
                draw(&mut visual);
                let card = visual.debug_bounds("meeting-about").unwrap();
                let body = visual.debug_bounds(id).unwrap();
                assert!(card.right() <= 1440_u32.into(), "{card:?}");
                assert!(
                    body.left() >= card.left() && body.right() <= card.right(),
                    "{id} {body:?}, {card:?}"
                );
                assert!(body.size.height > rem * 1.375, "{id} {body:?}");
            }
        }
    }

    #[gpui::test]
    fn about_decision_rules_are_separated_at_capture_size(cx: &mut TestAppContext) {
        use super::super::{about::Section, tests::meeting_control_bounds};

        let (handle, _, _, _, _dir) = super::super::tests::open_edited(cx, |meeting, _| {
            meeting.enrichment = Some(result());
        });
        let mut visual = VisualTestContext::from_window(handle.into(), cx);
        visual.simulate_resize(gpui::size(1440_u32.into(), 900_u32.into()));
        for rem in [gpui::Pixels::from(16_u32), gpui::Pixels::from(32_u32)] {
            visual.update(|window, _| window.set_rem_size(rem));
            draw(&mut visual);
            handle
                .update(&mut visual, |view, window, cx| {
                    view.focus_about(Section::Decisions, window, cx);
                })
                .unwrap();
            draw(&mut visual);
            let first = meeting_control_bounds(&mut visual, "decision-at-0");
            let second = visual.debug_bounds("decision-body-1").unwrap();
            assert!(
                second.top() - first.bottom() >= kit::SPACE_3.to_pixels(rem),
                "{first:?}, {second:?}"
            );
        }
    }

    #[gpui::test]
    fn stacked_action_sort_shows_fields_and_reverses_the_visible_direction(
        cx: &mut TestAppContext,
    ) {
        use super::super::{about::Section, tests::meeting_control_bounds};

        let (handle, _, _, _, _dir) = super::super::tests::open_edited(cx, |meeting, _| {
            meeting.enrichment = Some(result());
        });
        let mut visual = VisualTestContext::from_window(handle.into(), cx);
        visual.simulate_resize(gpui::size(1440_u32.into(), 900_u32.into()));
        visual.update(|window, _| window.set_rem_size(gpui::Pixels::from(32_u32)));
        draw(&mut visual);
        handle
            .update(&mut visual, |view, window, cx| {
                view.focus_about(Section::Actions, window, cx);
            })
            .unwrap();
        let tree = visual.update(draw_and_read);
        tree.find("actions-list");
        let card = visual.debug_bounds("meeting-about").unwrap();
        for (id, label) in [("sort-action-owner", "Owner"), ("sort-action-due", "Due")] {
            tree.assert_button_label(id, label);
            let button = meeting_control_bounds(&mut visual, id);
            assert!(button.left() >= card.left() && button.right() <= card.right());
            visual.update(|window, _| {
                assert!(
                    gpui::base::test_support::texts(window).iter().any(|text| {
                        text.text() == label
                            && text.visible()
                            && button.contains(&text.bounds().center())
                    }),
                    "missing visible {label} in {button:?}"
                );
            });
        }
        for (id, direction) in [
            ("sort-action-owner", "A to Z"),
            ("sort-action-owner", "Z to A"),
            ("sort-action-due", "Soonest first"),
            ("sort-action-due", "Latest first"),
        ] {
            click(&mut visual, id, Role::Button);
            let tree = visual.update(draw_and_read);
            assert!(
                tree.read(tree.find("action-sort-direction"))
                    .1
                    .starts_with(direction)
            );
            visual.update(|window, _| {
                assert!(
                    gpui::base::test_support::texts(window)
                        .iter()
                        .any(|text| text.visible() && text.text().starts_with(direction))
                );
            });
        }
        visual.simulate_resize(gpui::size(px(880.), px(720.)));
        for (locale, latest) in [
            (Locale::PtBr, "Prazos mais distantes primeiro"),
            (Locale::FrFr, "Les plus tardives d’abord"),
        ] {
            visual.update(|_, cx| i18n::apply_locale(locale, cx));
            draw(&mut visual);
            let tree = visual.update(draw_and_read);
            tree.assert_button_label("sort-action-owner", i18n::t_in(locale, Key::ActionsOwner));
            assert!(
                tree.read(tree.find("action-sort-direction"))
                    .1
                    .starts_with(latest)
            );
            let hint = visual.update(|window, _| {
                gpui::base::test_support::texts(window)
                    .iter()
                    .find(|text| text.visible() && text.text().starts_with(latest))
                    .expect("visible sort direction")
                    .bounds()
            });
            let card = visual.debug_bounds("meeting-about").unwrap();
            assert!(
                hint.left() >= card.left() && hint.right() <= card.right(),
                "{locale:?}: {hint:?} outside {card:?}"
            );
        }
    }

    #[gpui::test]
    fn overview_reading_order_markdown_credit_and_copy(cx: &mut TestAppContext) {
        let (handle, _, lib, fixture, dir) = super::super::tests::open_edited(cx, |meeting, _| {
            meeting.enrichment = Some(result());
        });
        super::super::tests::reply(dir.path(), json!({"providers": []}));
        handle
            .update(cx, |view, window, cx| {
                window.resize(gpui::size(px(1200.), px(1140.)));
                gpui::init(cx);
                view.set_tab(MeetingTab::Overview, cx);
                view.about_expansion
                    .open(super::super::about::Section::Topics);
            })
            .unwrap();
        cx.run_until_parked();
        let mut visual = VisualTestContext::from_window(handle.into(), cx);
        draw(&mut visual);
        let named = handle
            .update(&mut visual, |view, window, cx| {
                while_building(|| view.about_card(window, cx)).1
            })
            .unwrap();
        assert_distinct(&named, &["action-owner-*", "action-due-*"]);
        assert_shown(
            &named,
            &["Release recap", "The team agreed.", "Plan the release."],
        );
        assert_eq!(
            node(&named, "decision-0"),
            (
                Role::ListItem,
                "Ship the beta. Decided by Liro Sample at 0 seconds."
            )
        );
        assert_eq!(
            node(&named, "overview-topic-1"),
            (Role::ListItem, "Release notes")
        );

        let tree = visual.update(draw_and_read);
        let outline = [
            "about-summary",
            "about-decisions",
            "about-actions",
            "about-topics",
            "about-speakers",
        ];
        assert!(
            outline
                .map(|id| tree.find(id))
                .windows(2)
                .all(|pair| pair[0] < pair[1])
        );
        assert!(tree.all("overview-summary").is_empty());
        assert!(tree.find("about-summary") < tree.find("summary-h-0-0"));
        assert_eq!(
            tree.read(tree.find("summary-ai-note")),
            (
                "Label",
                crate::i18n::t_in(crate::i18n::Locale::EnUs, crate::i18n::Key::ResultNote)
            )
        );
        assert_eq!(tree.all("summary-stale").len(), 1);
        assert_eq!(tree.all("summary-no-sources").len(), 1);
        assert!(tree.find("summary-stale") < tree.find("summary-h-0-0"));
        assert!(tree.find("summary-h-0-0") < tree.find("enrichment-credit"));
        assert!(tree.find("enrichment-credit") < tree.find("summary-ai-note"));
        assert!(
            tree.read(tree.find("enrichment-credit"))
                .1
                .starts_with("AI summary by unknown provider (synthetic)")
        );
        assert_eq!(
            tree.read(tree.find("decisions")),
            ("List", "Decisions list")
        );
        assert_eq!(
            tree.read(tree.find("overview-topic-list")),
            ("List", "Topics list")
        );
        for (locale, decided, topics) in [
            (Locale::FrFr, "Décision de Liro Sample", "Liste des sujets"),
            (Locale::PtBr, "Decisão de Liro Sample", "Lista de assuntos"),
        ] {
            visual.update(|_, cx| i18n::apply_locale(locale, cx));
            let tree = visual.update(draw_and_read);
            let decision = tree.read(tree.find("decision-0")).1;
            assert!(decision.contains(decided) && decision.contains("Ship the beta"));
            assert!(decision.contains(&spoken_position_in(locale, 0.)));
            assert_eq!(tree.read(tree.find("overview-topic-list")).1, topics);
            assert_eq!(tree.read(tree.find("overview-topic-1")).1, "Release notes");
        }
        visual.update(|_, cx| i18n::apply_locale(Locale::EnUs, cx));
        click(&mut visual, "credit-instructions", Role::Link);
        let tree = visual.update(draw_and_read);
        assert_eq!(
            tree.read(tree.find("credit-instructions-words")),
            ("Label", "Use synthetic examples.")
        );
        visual.simulate_keystrokes("escape");
        click(&mut visual, "overview-copy", Role::Button);
        let current = lib.load_meeting(&fixture.meeting).unwrap();
        let expected = broscribe_core::export::render_export(
            &current,
            &lib.people_lookup().unwrap(),
            &[
                broscribe_core::export::ExportSection::Summary,
                broscribe_core::export::ExportSection::Decisions,
                broscribe_core::export::ExportSection::Actions,
            ],
            broscribe_core::export::ExportFormat::Markdown,
            true,
        )
        .unwrap();
        assert_eq!(
            visual.read_from_clipboard().unwrap().text().unwrap(),
            expected.content
        );
        let tree = visual.update(draw_and_read);
        assert_eq!(
            tree.read(tree.find("overview-copied")),
            ("Status", "Copied.")
        );
    }

    #[gpui::test]
    fn meeting_status_refuses_a_stale_control(cx: &mut TestAppContext) {
        let (handle, _, lib, fixture, _dir) =
            super::super::tests::open_edited(cx, |meeting, _| meeting.enrichment = Some(result()));
        let shown = (&result().actions[0]).into();
        ops::with_index(&lib, |tx, index| {
            ops::set_action_status(tx, index, &fixture.meeting, "a1", ActionStatus::Dropped)
        })
        .unwrap();
        handle
            .update(cx, |view, window, cx| {
                view.set_action_status("a1".into(), shown, ActionStatus::Done, window, cx);
            })
            .unwrap();
        cx.run_until_parked();
        let meeting = lib.load_meeting(&fixture.meeting).unwrap();
        assert_eq!(
            meeting.enrichment.unwrap().actions[0].status,
            ActionStatus::Dropped
        );
        handle
            .update(cx, |view, _, _| {
                let notice = view.last_notice().unwrap();
                assert_eq!(notice.kind(), StatusKind::Failed);
                assert!(
                    notice
                        .text_in(Locale::EnUs, None, None, None)
                        .contains("This action item changed")
                );
                assert!(view.undo_edits.is_empty());
            })
            .unwrap();
    }

    #[gpui::test]
    fn action_history_restores_provenance_and_retires_a_published_undo(cx: &mut TestAppContext) {
        let (handle, _, lib, fixture, _dir) =
            super::super::tests::open_edited(cx, |m, _| m.enrichment = Some(result()));
        let read = || {
            lib.load_meeting(&fixture.meeting)
                .unwrap()
                .enrichment
                .unwrap()
                .actions
                .remove(0)
        };
        let original = read();
        let toggle = |cx: &mut TestAppContext| {
            handle
                .update(cx, |view, window, cx| {
                    view.set_action_status(
                        "a1".into(),
                        (&original).into(),
                        ActionStatus::Done,
                        window,
                        cx,
                    );
                })
                .unwrap();
            cx.run_until_parked();
        };
        let replay = |redo, cx: &mut TestAppContext| {
            handle
                .update(cx, |view, window, cx| view.replay_edit(redo, window, cx))
                .unwrap();
            cx.run_until_parked();
        };
        toggle(cx);
        let done = read();
        assert_eq!(done.status, ActionStatus::Done);
        replay(false, cx);
        assert_eq!(read(), original);
        replay(true, cx);
        assert_eq!(read(), done);

        crate::test_support::reject_meeting_index_updates(&lib);
        replay(false, cx);
        assert_eq!(read(), original);
        let check_warning = |cx: &mut TestAppContext| {
            handle
                .update(cx, |view, _, _| {
                    assert!(matches!(view.last_notice(), Some(Notice::Attention(_))));
                    assert!(view.undo_edits.is_empty() && view.redo_edits.is_empty());
                })
                .unwrap();
        };
        check_warning(cx);
        toggle(cx);
        assert_eq!(read().status, ActionStatus::Done);
        check_warning(cx);
    }

    #[gpui::test]
    fn published_due_edit_closes_with_a_warning_when_indexing_fails(cx: &mut TestAppContext) {
        let (handle, _, lib, fixture, _dir) =
            super::super::tests::open_edited(cx, |m, _| m.enrichment = Some(result()));
        crate::test_support::reject_meeting_index_updates(&lib);
        handle
            .update(cx, |view, window, cx| {
                gpui::init(cx);
                view.open_action_editor("a1".into(), false, result().actions[0].due, window, cx);
                view.save_action_edit(
                    "a1".into(),
                    ops::ActionEdit {
                        clear_due: true,
                        ..Default::default()
                    },
                    window,
                    cx,
                );
            })
            .unwrap();
        cx.run_until_parked();
        let meeting = lib.load_meeting(&fixture.meeting).unwrap();
        assert_eq!(meeting.enrichment.unwrap().actions[0].due, None);
        handle
            .update(cx, |view, _, _| {
                assert!(view.overview.action_editor.is_none());
                assert!(matches!(view.last_notice(), Some(Notice::Attention(_))));
            })
            .unwrap();
    }

    #[gpui::test]
    fn successive_due_edits_use_the_last_committed_deadline(cx: &mut TestAppContext) {
        let (handle, _, lib, fixture, _dir) =
            super::super::tests::open_edited(cx, |meeting, _| meeting.enrichment = Some(result()));
        let initial = result().actions[0].due.unwrap();
        let first = initial.succ_opt().unwrap();
        let second = first.succ_opt().unwrap();
        let edit = |date| ops::ActionEdit {
            due: Some(date),
            ..Default::default()
        };
        handle
            .update(cx, |view, window, cx| {
                gpui::init(cx);
                view.open_action_editor("a1".into(), false, Some(initial), window, cx);
                let ActionEditorKind::Due(field) =
                    &view.overview.action_editor.as_ref().unwrap().kind
                else {
                    panic!("due")
                };
                let field = field.clone();
                field.update(cx, |f, cx| {
                    f.set_date(DateSelection::Single(Some(first)), window, cx)
                });
                view.save_action_edit("a1".into(), edit(first), window, cx);
                field.update(cx, |f, cx| {
                    f.set_date(DateSelection::Single(Some(second)), window, cx)
                });
            })
            .unwrap();
        cx.run_until_parked();
        handle
            .update(cx, |view, window, cx| {
                let editor = view.overview.action_editor.as_ref().unwrap();
                assert_eq!(editor.shown_due, Some(first));
                let ActionEditorKind::Due(field) = &editor.kind else {
                    panic!("due")
                };
                assert_eq!(field.read(cx).date(cx).start(), Some(second));
                view.save_action_edit("a1".into(), edit(second), window, cx);
            })
            .unwrap();
        cx.run_until_parked();
        let meeting = lib.load_meeting(&fixture.meeting).unwrap();
        assert_eq!(meeting.enrichment.unwrap().actions[0].due, Some(second));
    }

    #[gpui::test]
    fn meeting_due_editor_keeps_its_date_after_a_refusal(cx: &mut TestAppContext) {
        let (handle, _, lib, fixture, _dir) =
            super::super::tests::open_edited(cx, |meeting, _| meeting.enrichment = Some(result()));
        let due = chrono::NaiveDate::from_ymd_opt(2027, 1, 23).unwrap();
        handle
            .update(cx, |view, window, cx| {
                gpui::init(cx);
                view.open_action_editor("a1".into(), false, Some(due), window, cx);
            })
            .unwrap();
        lib.write(|tx| {
            let mut meeting = tx.load_meeting(&fixture.meeting)?;
            meeting.enrichment.as_mut().unwrap().actions.clear();
            tx.save_meeting(&meeting)
        })
        .unwrap();
        handle
            .update(cx, |view, window, cx| {
                view.save_action_edit(
                    "a1".into(),
                    ops::ActionEdit {
                        due: Some(due),
                        ..Default::default()
                    },
                    window,
                    cx,
                );
            })
            .unwrap();
        cx.run_until_parked();
        handle
            .update(cx, |view, _, cx| {
                let editor = view
                    .overview
                    .action_editor
                    .as_ref()
                    .expect("retain the draft");
                let ActionEditorKind::Due(field) = &editor.kind else {
                    panic!("due date editor")
                };
                assert_eq!(field.read(cx).date(cx).start(), Some(due));
                assert_eq!(view.last_notice().unwrap().kind(), StatusKind::Failed);
                let data = view.data.as_ref().unwrap();
                assert!(view.overview_actions(data, true, cx).is_some());
            })
            .unwrap();
    }

    #[gpui::test]
    fn r65_app_due_editor_refuses_to_replace_a_newer_deadline(cx: &mut TestAppContext) {
        let (handle, _, lib, fixture, _dir) =
            super::super::tests::open_edited(cx, |meeting, _| meeting.enrichment = Some(result()));
        let old = chrono::NaiveDate::from_ymd_opt(2000, 1, 1).unwrap();
        let newer = old.succ_opt().unwrap();
        handle
            .update(cx, |view, window, cx| {
                gpui::init(cx);
                view.open_action_editor("a1".into(), false, Some(old), window, cx);
            })
            .unwrap();
        ops::with_index(&lib, |tx, index| {
            ops::edit_action(
                tx,
                index,
                &fixture.meeting,
                "a1",
                ops::ActionEdit {
                    due: Some(newer),
                    ..Default::default()
                },
            )
        })
        .unwrap();
        handle
            .update(cx, |view, window, cx| {
                view.save_action_edit(
                    "a1".into(),
                    ops::ActionEdit {
                        clear_due: true,
                        ..Default::default()
                    },
                    window,
                    cx,
                );
            })
            .unwrap();
        cx.run_until_parked();
        let meeting = lib.load_meeting(&fixture.meeting).unwrap();
        assert_eq!(meeting.enrichment.unwrap().actions[0].due, Some(newer));
        handle
            .update(cx, |view, _, _| {
                assert!(view.overview.action_editor.is_some());
                let notice = view.last_notice().unwrap();
                assert_eq!(notice.kind(), StatusKind::Failed);
                assert!(
                    notice
                        .text_in(Locale::EnUs, None, None, None)
                        .contains("due date changed")
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn r67_largest_owner_picker_preserves_newly_named_speaker_and_fits(cx: &mut TestAppContext) {
        use super::super::tests::meeting_control_bounds;
        let speaker = broscribe_core::SpeakerId::new(1).unwrap();
        let (view, visual, _, lib, fixture, _dir) =
            super::super::tests::open_edited_rooted(cx, |meeting, _| {
                meeting.speaker_mut(speaker).unwrap().person_id = None;
                let mut enrichment = result();
                enrichment.actions[0].owner_speaker = Some(speaker);
                meeting.enrichment = Some(enrichment);
            });
        lib.write(|tx| {
            for i in 0..10 {
                tx.save_person(&broscribe_core::schema::Person::new(
                    broscribe_core::PersonId::random(),
                    format!("Synthetic sample {i}"),
                ))?;
            }
            broscribe_core::index::Index::rebuild(tx)?;
            Ok(())
        })
        .unwrap();
        crate::ui::kit::use_text_size(visual, broscribe_core::config::ReadingSize::Largest);
        view.update_in(visual, |view, window, cx| {
            view.set_tab(MeetingTab::Overview, cx);
            let actions = super::super::about::Section::Actions;
            view.reveal_about(actions);
            view.focus_about(actions, window, cx);
            view.open_action_editor("a1".into(), true, None, window, cx);
        });
        visual.run_until_parked();
        ops::with_index(&lib, |tx, index| {
            ops::name_speaker(
                tx,
                index,
                &fixture.meeting,
                speaker,
                fixture.ana.as_str(),
                Vec::new(),
                "fake",
            )
        })
        .unwrap();
        for edit in [
            ops::ActionEdit {
                clear_owner: true,
                ..Default::default()
            },
            ops::ActionEdit {
                owner: Some(fixture.ana.clone()),
                ..Default::default()
            },
        ] {
            view.update_in(visual, |view, window, cx| {
                view.save_action_edit("a1".into(), edit, window, cx);
            });
            visual.run_until_parked();
            let meeting = lib.load_meeting(&fixture.meeting).unwrap();
            assert_eq!(
                meeting.enrichment.unwrap().actions[0].owner_speaker,
                Some(speaker)
            );
            view.read_with(visual, |view, _| {
                assert!(view.overview.action_editor.is_some());
                let notice = view.last_notice().unwrap();
                assert_eq!(notice.kind(), StatusKind::Failed);
                assert!(
                    notice
                        .text_in(Locale::EnUs, None, None, None)
                        .contains("owner changed")
                );
            });
        }
        draw(visual);
        let clear = meeting_control_bounds(visual, "action-clear-owner");
        let refusal = visual
            .debug_bounds("action-owner-write")
            .expect("stale refusal bounds");
        for bounds in [clear, refusal] {
            assert!(
                bounds.top() >= 0_u32.into() && bounds.bottom() <= 900_u32.into(),
                "{bounds:?}"
            );
        }
    }

    #[gpui::test]
    fn r66_stale_owner_picker_preserves_newer_assignment(cx: &mut TestAppContext) {
        let (handle, _, lib, fixture, _dir) =
            super::super::tests::open_edited(cx, |meeting, _| meeting.enrichment = Some(result()));
        handle
            .update(cx, |view, window, cx| {
                gpui::init(cx);
                view.open_action_editor("a1".into(), true, None, window, cx);
            })
            .unwrap();
        lib.write(|tx| {
            let mut meeting = tx.load_meeting(&fixture.meeting)?;
            meeting.enrichment.as_mut().unwrap().actions[0].owner_name =
                Some("Synthetic Alex".into());
            tx.save_meeting(&meeting)
        })
        .unwrap();
        for edit in [
            ops::ActionEdit {
                clear_owner: true,
                ..Default::default()
            },
            ops::ActionEdit {
                owner: Some(fixture.ana.clone()),
                ..Default::default()
            },
        ] {
            handle
                .update(cx, |view, window, cx| {
                    view.save_action_edit("a1".into(), edit, window, cx);
                })
                .unwrap();
            cx.run_until_parked();
            let meeting = lib.load_meeting(&fixture.meeting).unwrap();
            assert_eq!(
                meeting.enrichment.unwrap().actions[0].owner_name.as_deref(),
                Some("Synthetic Alex")
            );
            handle
                .update(cx, |view, _, _| {
                    assert!(view.overview.action_editor.is_some());
                    let notice = view.last_notice().unwrap();
                    assert_eq!(notice.kind(), StatusKind::Failed);
                    assert!(
                        notice
                            .text_in(Locale::EnUs, None, None, None)
                            .contains("owner changed")
                    );
                })
                .unwrap();
        }
    }

    #[gpui::test]
    fn r65_app_due_calendar_has_named_keyboard_controls(cx: &mut TestAppContext) {
        let (handle, _, lib, fixture, _dir) =
            super::super::tests::open_edited(cx, |meeting, _| meeting.enrichment = Some(result()));
        cx.simulate_window_resize(handle.into(), crate::ui::windows::px_size((2200., 1800.)));
        let mut visual = VisualTestContext::from_window(handle.into(), cx);
        let old = chrono::NaiveDate::from_ymd_opt(2000, 1, 1).unwrap();
        handle
            .update(&mut visual, |view, window, cx| {
                gpui::init(cx);
                view.set_tab(MeetingTab::Overview, cx);
                view.open_action_editor("a1".into(), false, Some(old), window, cx);
            })
            .unwrap();
        visual.run_until_parked();
        let enter = |visual: &mut VisualTestContext| {
            visual.simulate_keystrokes("enter");
            visual.simulate_event(gpui::KeyUpEvent {
                keystroke: gpui::Keystroke::parse("enter").unwrap(),
            });
        };
        let tree = visual.update(draw_and_read);
        assert_eq!(
            tree.read(tree.find("action-due-date-button")),
            ("Button", "Due date, Saturday, January 1, 2000"),
        );
        enter(&mut visual);
        let tree = visual.update(draw_and_read);
        assert_eq!(
            tree.read(tree.find("action-due-date-next")),
            ("Button", "Next month"),
        );
        assert_eq!(
            tree.read(tree.find("action-due-date-day-2000-01-01")),
            ("Button", "Saturday, January 1, 2000, chosen"),
        );
        visual.simulate_keystrokes("right");
        draw(&mut visual);
        enter(&mut visual);
        for locale in [Locale::PtBr, Locale::FrFr] {
            visual.update(|_, cx| i18n::apply_locale(locale, cx));
            let tree = visual.update(draw_and_read);
            assert!(
                tree.read(tree.find("action-due-date-button"))
                    .1
                    .starts_with(i18n::t_in(locale, Key::ActionsDue))
            );
            assert_eq!(
                tree.read(tree.find("action-save-due")).1,
                i18n::t_in(locale, Key::ActionsSave)
            );
        }
        click(&mut visual, "action-save-due", Role::Button);
        visual.run_until_parked();
        let meeting = lib.load_meeting(&fixture.meeting).unwrap();
        assert_eq!(meeting.enrichment.unwrap().actions[0].due, old.succ_opt());
    }

    /// ACC-24: the action editor (owner or due date) closes on Escape and on
    /// Cancel, and focus goes back to the action's options button.
    #[gpui::test]
    fn action_editor_closes_on_escape_back_to_its_options_button(cx: &mut TestAppContext) {
        let (handle, _, _, _, _dir) = super::super::tests::open_edited(cx, |meeting, _| {
            meeting.enrichment = Some(result());
        });
        cx.simulate_window_resize(handle.into(), gpui::size(px(2200.), px(1800.)));
        let mut visual = VisualTestContext::from_window(handle.into(), cx);
        handle
            .update(&mut visual, |view, _, cx| {
                gpui::init(cx);
                view.set_tab(MeetingTab::Overview, cx);
            })
            .unwrap();
        visual.run_until_parked();
        draw(&mut visual);
        let open = |visual: &mut VisualTestContext, owner: bool| {
            handle
                .update(visual, |view, window, cx| {
                    view.open_action_editor("a1".into(), owner, None, window, cx)
                })
                .unwrap();
            visual.run_until_parked();
            draw(visual);
            draw(visual);
            handle
                .update(visual, |view, window, _| {
                    assert!(view.overview.action_editor.is_some(), "the editor opened");
                    let (id, opener) = view.overview.action_opener.clone().unwrap();
                    assert_eq!(id, "a1");
                    assert!(!opener.is_focused(window), "focus moved into the editor");
                })
                .unwrap();
        };
        let closed_on_opener = |visual: &mut VisualTestContext| {
            visual.run_until_parked();
            draw(visual);
            handle
                .update(visual, |view, window, _| {
                    assert!(view.overview.action_editor.is_none(), "the editor closed");
                    let (_, opener) = view.overview.action_opener.as_ref().unwrap();
                    assert!(
                        opener.is_focused(window),
                        "focus is back on the options button"
                    );
                })
                .unwrap();
            let tree = visual.update(draw_and_read);
            assert_eq!(
                tree.read(tree.find("action-menu-a1")),
                ("Button", "Options for Draft the plan")
            );
        };
        for owner in [false, true] {
            open(&mut visual, owner);
            if owner {
                let picker = handle
                    .update(&mut visual, |view, _, _| {
                        let ActionEditorKind::Owner(picker, _) =
                            &view.overview.action_editor.as_ref().unwrap().kind
                        else {
                            unreachable!()
                        };
                        picker.clone()
                    })
                    .unwrap();
                visual.update(|window, cx| {
                    assert!(
                        picker.read(cx).search_focused(window, cx),
                        "owner search focused on open"
                    );
                    picker.update(cx, |picker, cx| picker.set_query("Synthetic", window, cx))
                });
                for locale in [Locale::FrFr, Locale::PtBr, Locale::EnUs] {
                    visual.update(|_, cx| i18n::apply_locale(locale, cx));
                    let tree = visual.update(draw_and_read);
                    assert_eq!(
                        tree.read(tree.find("person-picker")).1,
                        i18n::t_in(locale, Key::MeetingActionOwner)
                    );
                    visual.update(|window, cx| {
                        assert_eq!(picker.read(cx).query(), "Synthetic");
                        assert!(picker.read(cx).search_focused(window, cx));
                    });
                }
            }
            visual.simulate_keystrokes("escape");
            closed_on_opener(&mut visual);
        }
        open(&mut visual, false);
        click(&mut visual, "action-cancel-due", Role::Button);
        closed_on_opener(&mut visual);
    }

    fn assert_action_menu(visual: &mut VisualTestContext, how: &str) {
        let tree = visual.update(draw_and_read);
        assert_eq!(
            tree.assert_menu("Options for Draft the plan"),
            [
                "Mark as done",
                "Change owner…",
                "Change due date…",
                "Show in transcript at 0:10",
                "Drop"
            ],
            "{how}"
        );
        assert_eq!(
            tree.nodes
                .iter()
                .filter(|node| node.role == "Splitter")
                .count(),
            1,
            "{how}: {tree:?}"
        );
    }

    /// Round 16 (focus part 6): an action's options are one named menu
    /// from its options button or a right click on the action, counted
    /// from 0 with a separator between its groups.
    #[gpui::test]
    fn r16_action_options_menu_is_named_from_its_button_and_a_right_click(cx: &mut TestAppContext) {
        let (handle, _, _, _, _dir) = super::super::tests::open_edited(cx, |meeting, _| {
            meeting.enrichment = Some(result());
        });
        cx.simulate_window_resize(handle.into(), gpui::size(px(2200.), px(1800.)));
        let mut visual = VisualTestContext::from_window(handle.into(), cx);
        handle
            .update(&mut visual, |view, _, cx| {
                gpui::init(cx);
                view.set_tab(MeetingTab::Overview, cx);
            })
            .unwrap();
        visual.run_until_parked();
        draw(&mut visual);
        click(&mut visual, "action-menu-a1", Role::Button);
        assert_action_menu(&mut visual, "its options button");
        visual.simulate_keystrokes("escape");
        draw(&mut visual);
        let text = visual
            .debug_bounds("action-body-0")
            .expect("the first action's text");
        visual.simulate_event(gpui::MouseDownEvent {
            position: text.center(),
            button: gpui::MouseButton::Right,
            modifiers: gpui::Modifiers::none(),
            click_count: 1,
            first_mouse: false,
        });
        visual.simulate_event(gpui::MouseUpEvent {
            position: text.center(),
            button: gpui::MouseButton::Right,
            modifiers: gpui::Modifiers::none(),
            click_count: 1,
        });
        visual.run_until_parked();
        assert_action_menu(&mut visual, "a right click");
    }

    #[gpui::test]
    fn r17_action_options_accept_both_context_menu_keys(cx: &mut TestAppContext) {
        let host = broscribe_platform::HostPlatform::Windows;
        cx.update(|cx| {
            let keys = crate::ui::keymap::key_bindings_for(host, cx);
            cx.bind_keys(keys);
        });
        let (handle, _, _, _, _dir) = super::super::tests::open_edited(cx, |meeting, _| {
            meeting.enrichment = Some(result());
        });
        cx.simulate_window_resize(handle.into(), gpui::size(2200_u32.into(), 1800_u32.into()));
        let mut visual = VisualTestContext::from_window(handle.into(), cx);
        handle
            .update(&mut visual, |view, _, cx| {
                gpui::init(cx);
                view.set_tab(MeetingTab::Overview, cx);
            })
            .unwrap();
        visual.run_until_parked();
        draw(&mut visual);
        click(&mut visual, "action-menu-a1", Role::Button);
        assert_action_menu(&mut visual, "its options button");
        visual.simulate_keystrokes("escape");
        draw(&mut visual);
        for key in ["shift-f10", "menu"] {
            visual.simulate_keystrokes(key);
            assert_action_menu(&mut visual, key);
            visual.simulate_keystrokes("escape");
            draw(&mut visual);
        }
    }

    #[gpui::test]
    fn summary_sources_follow_the_item_and_jump_to_the_exact_original(cx: &mut TestAppContext) {
        let (handle, _, lib, fixture, _dir) = super::super::tests::open_edited(cx, |meeting, _| {
            let mut summary = result();
            summary.stale = false;
            // Two people speak at the same time. Only one made the correction.
            meeting.segments[1].start = 15.;
            meeting.segments[1].end = 18.;
            meeting.segments[1].text = "No, Monday.".into();
            // The correction shares a displayed row with an earlier sentence.
            let mut earlier = meeting.segments[1].clone();
            earlier.id = 4;
            earlier.start = 10.;
            earlier.end = 13.;
            earlier.text = "Friday.".into();
            meeting.segments.insert(1, earlier);
            summary.revision = broscribe_core::index::meeting_window_revision(meeting);
            let cited = ops::segment_fingerprint(&meeting.segments[2]);
            summary.sources.decisions.insert(
                "d1".into(),
                vec![
                    ops::segment_fingerprint(&meeting.segments[0]),
                    cited.clone(),
                ],
            );
            summary.actions[1].due_user_set = true;
            summary.sources.actions.insert("a2".into(), vec![cited]);
            meeting.enrichment = Some(summary);
        });
        cx.simulate_window_resize(handle.into(), gpui::size(px(2100.), px(1650.)));
        let mut visual = VisualTestContext::from_window(handle.into(), cx);
        handle
            .update(&mut visual, |view, window, cx| {
                view.set_transcript_speaker("S3", window, cx);
                view.select_translation("fr", window, cx);
                view.set_tab(MeetingTab::Overview, cx);
            })
            .unwrap();
        visual.run_until_parked();
        click(&mut visual, "decision-source-0", Role::Button);
        let tree = visual.update(draw_and_read);
        assert_eq!(tree.read(tree.find("decision-source-0-text-0")).1, "line 1");
        assert_eq!(
            tree.read(tree.find("decision-source-0-text-1")).1,
            "No, Monday."
        );
        assert_eq!(tree.read(tree.find("decision-source-0-track-1")).1, "Audio");
        assert_eq!(
            tree.read(tree.find("decision-source-1-status")).1,
            "No source cited"
        );
        click(&mut visual, "sort-action-owner", Role::Button);
        click(&mut visual, "action-source-a2", Role::Button);
        let tree = visual.update(draw_and_read);
        assert_eq!(tree.read(tree.find("action-text-0")).1, "Book the room");
        assert_eq!(
            tree.read(tree.find("action-source-a2-edited")).1,
            "Includes your edits"
        );
        assert_eq!(
            tree.read(tree.find("action-source-a2-text-0")).1,
            "No, Monday."
        );
        click(&mut visual, "action-source-a2-link-0", Role::Link);
        handle
            .update(&mut visual, |view, window, cx| {
                assert_eq!(view.tab(), MeetingTab::Transcript);
                assert!(view.translation.language().is_empty());
                let line = view.focused_transcript_row(window).unwrap();
                assert_eq!(view.data.as_ref().unwrap().lines[line].segment_ids, [4, 2]);
                assert_eq!(view.focused_playback_position(window), Some(15.));
                assert!(!view.playback.playing);
                view.detail_focus.focus(window, cx);
            })
            .unwrap();
        visual.run_until_parked();
        handle
            .update(&mut visual, |view, window, cx| {
                view.focus_tab(MeetingTab::Transcript, window, cx);
                assert_eq!(view.focused_playback_position(window), Some(10.));
                view.set_tab(MeetingTab::Overview, cx);
            })
            .unwrap();
        lib.write(|tx| {
            let mut m = tx.library().load_meeting(&fixture.meeting)?;
            m.segments[2].text = "No, Tuesday.".into();
            tx.save_meeting(&m)
        })
        .unwrap();
        handle
            .update(&mut visual, |view, window, cx| view.reload(window, cx))
            .unwrap();
        visual.run_until_parked();
        let tree = visual.update(draw_and_read);
        assert_eq!(
            tree.read(tree.find("decision-source-0-status")).1,
            "Source out of date"
        );
        assert_eq!(
            tree.read(tree.find("decision-source-1-status")).1,
            "No source cited"
        );
        assert!(tree.all("action-source-a2-link-0").is_empty());
    }

    #[gpui::test]
    fn overview_table_sort_checkbox_dates_and_timestamp_jumps(cx: &mut TestAppContext) {
        let (handle, _, lib, fixture, _dir) = super::super::tests::open_edited(cx, |meeting, _| {
            meeting.enrichment = Some(result());
        });
        cx.simulate_window_resize(handle.into(), gpui::size(px(2100.), px(1650.)));
        let mut visual = VisualTestContext::from_window(handle.into(), cx);
        handle
            .update(&mut visual, |view, _, cx| {
                gpui::init(cx);
                view.set_tab(MeetingTab::Overview, cx);
            })
            .unwrap();
        visual.run_until_parked();
        draw(&mut visual);
        let tree = visual.update(draw_and_read);
        assert!(
            tree.nodes
                .iter()
                .any(|n| n.role == "Table" && n.name == "Action items")
        );
        for (index, label) in ["Done", "Action", "Owner", "Due", "Said at"]
            .into_iter()
            .enumerate()
        {
            let node = tree.find(&format!("action-column-{index}"));
            assert_eq!(tree.read(node), ("Label", label));
            assert_eq!(tree.read(tree.parent(node).unwrap()).0, "ColumnHeader");
        }
        assert_eq!(
            tree.read(tree.find("action-text-0")),
            ("Label", "Draft the plan, not in the latest summary")
        );
        assert_eq!(
            tree.read(tree.find("action-due-0")),
            ("Label", "Due Saturday, January 1, 2000, overdue")
        );
        let checkbox = |visual: &mut VisualTestContext, id: &str| {
            visual.update(|window, _| {
                gpui::base::test_support::snapshots(window)
                    .into_iter()
                    .find(|node| {
                        node.path()
                            .last()
                            .is_some_and(|part| part.to_string() == id)
                    })
                    .unwrap()
            })
        };
        let checked = |visual: &mut VisualTestContext, id| checkbox(visual, id).checked();
        assert_eq!(
            checkbox(&mut visual, "action-done-a1").label(),
            Some("Done: Draft the plan")
        );
        assert_eq!(checked(&mut visual, "action-done-a1"), Some(false));
        assert_eq!(checked(&mut visual, "action-done-a2"), Some(true));
        handle
            .update(&mut visual, |view, _, cx| {
                view.busy = Some((EditTarget::Action("a1".into()), Key::ReviewSaving));
                cx.notify();
            })
            .unwrap();
        let tree = visual.update(draw_and_read);
        assert_eq!(
            tree.read(tree.find("action-status-0")),
            ("Status", "Saving…")
        );
        assert_eq!(
            checkbox(&mut visual, "action-done-a1").disabled(),
            Some(true)
        );
        assert_ne!(
            checkbox(&mut visual, "action-done-a2").disabled(),
            Some(true)
        );
        handle
            .update(&mut visual, |view, _, cx| {
                view.busy = None;
                cx.notify();
            })
            .unwrap();
        click(&mut visual, "sort-action-owner", Role::Button);
        let tree = visual.update(draw_and_read);
        assert_eq!(tree.read(tree.find("action-text-0")).1, "Book the room");
        click(&mut visual, "sort-action-owner", Role::Button);
        let tree = visual.update(draw_and_read);
        assert!(
            tree.read(tree.find("action-text-0"))
                .1
                .starts_with("Draft the plan")
        );
        click(&mut visual, "sort-action-due", Role::Button);
        let tree = visual.update(draw_and_read);
        assert_eq!(tree.read(tree.find("action-owner-0")).1, "Zeno Sample");
        click(&mut visual, "sort-action-due", Role::Button);
        let tree = visual.update(draw_and_read);
        assert_eq!(tree.read(tree.find("action-owner-0")).1, "Cato Sample");
        for _ in 0..48 {
            if checkbox(&mut visual, "action-done-a1").focused() == Some(true) {
                break;
            }
            visual.update(|window, cx| window.focus_next(cx));
            draw(&mut visual);
        }
        assert_eq!(
            checkbox(&mut visual, "action-done-a1").focused(),
            Some(true)
        );
        super::super::tests::press_key(&mut visual, "space");
        visual.run_until_parked();
        draw(&mut visual);
        assert_eq!(checked(&mut visual, "action-done-a1"), Some(true));
        assert_eq!(
            checkbox(&mut visual, "action-done-a1").focused(),
            Some(true)
        );
        assert_eq!(
            lib.load_meeting(&fixture.meeting)
                .unwrap()
                .enrichment
                .unwrap()
                .actions[0]
                .status,
            ActionStatus::Done
        );
        let tree = visual.update(draw_and_read);
        assert_eq!(
            tree.read(tree.find("action-status-1")),
            ("Status", "Marked done.")
        );
        handle
            .update(&mut visual, |view, window, cx| {
                view.replay_edit(false, window, cx)
            })
            .unwrap();
        visual.run_until_parked();
        draw(&mut visual);
        assert_eq!(checked(&mut visual, "action-done-a1"), Some(false));

        let tree = visual.update(draw_and_read);
        let timestamp = &tree.nodes[tree.find("decision-at-0")];
        assert_eq!(timestamp.name, "0:00");
        assert_eq!(timestamp.description, "Show in transcript at 0 seconds");
        // A jump keeps the speaker filter while it shows the line.
        handle
            .update(&mut visual, |view, window, cx| {
                view.set_transcript_speaker("S1", window, cx)
            })
            .unwrap();
        click(&mut visual, "decision-at-0", Role::Link);
        let assert_jump = |visual: &mut VisualTestContext, index: usize| {
            handle
                .update(visual, |view, window, _| {
                    assert_eq!(view.tab(), MeetingTab::Transcript);
                    assert!(
                        view.transcript_rows[view.transcript_row(index).unwrap()]
                            .is_focused(window)
                    );
                    assert!(!view.playback.playing);
                })
                .unwrap();
        };
        assert_jump(&mut visual, 0);
        handle
            .update(&mut visual, |view, _, cx| {
                assert_eq!(view.transcript_speaker, "S1");
                view.set_tab(MeetingTab::Overview, cx)
            })
            .unwrap();
        let tree = visual.update(draw_and_read);
        let timestamp = tree.find("action-at-1");
        assert_eq!(tree.read(timestamp), ("Link", "0:10"));
        assert_eq!(
            tree.nodes[timestamp].description,
            "Show in transcript at 10 seconds"
        );
        click(&mut visual, "action-at-1", Role::Link);
        assert_jump(&mut visual, 1);
    }

    #[gpui::test]
    fn overview_has_speakers_without_ai_and_adapts_reading_and_actions(cx: &mut TestAppContext) {
        let (handle, _, lib, fixture, _dir) = super::super::tests::open_edited(cx, |meeting, _| {
            meeting.speakers[0].talk_s = 30.;
            meeting.speakers[1].talk_s = 90.;
            meeting.speakers[2].talk_s = 0.;
        });
        cx.simulate_window_resize(handle.into(), gpui::size(px(1400.), px(1000.)));
        let mut visual = VisualTestContext::from_window(handle.into(), cx);
        handle
            .update(&mut visual, |view, _, cx| {
                view.set_tab(MeetingTab::Overview, cx)
            })
            .unwrap();
        visual.run_until_parked();
        let tree = visual.update(draw_and_read);
        assert_eq!(
            tree.read(tree.find("speaker-list")),
            ("List", "Meeting speakers")
        );
        assert!(tree.find("speaker-talk-2") < tree.find("speaker-talk-1"));
        assert!(tree.read(tree.find("speaker-talk-2")).1.contains("minute"));
        assert!(tree.all("enrichment-credit").is_empty());
        assert!(tree.all("overview-topic-list").is_empty());
        lib.write(|tx| {
            let mut meeting = tx.library().load_meeting(&fixture.meeting)?;
            meeting.enrichment = Some(Enrichment {
                summary: String::new(),
                ..result()
            });
            tx.save_meeting(&meeting)
        })
        .unwrap();
        handle
            .update(&mut visual, |view, window, cx| view.reload(window, cx))
            .unwrap();
        visual.run_until_parked();
        handle
            .update(&mut visual, |view, _, cx| {
                view.about_expansion
                    .open(super::super::about::Section::Topics);
                cx.notify();
            })
            .unwrap();
        let tree = visual.update(draw_and_read);
        assert_eq!(
            tree.read(tree.find("summary-no-text")),
            (
                "Label",
                "The provider returned no summary text for this meeting."
            )
        );
        assert_eq!(
            tree.read(tree.find("overview-topic-0")),
            ("ListItem", "Beta planning")
        );
        // Whitespace-only topics are filtered out completely (no empty chips).
        handle
            .update(&mut visual, |view, _, cx| {
                let mut data = view.data.take().unwrap();
                std::sync::Arc::make_mut(&mut data.meeting).enrichment = Some(Enrichment {
                    topics: vec!["   ".into(), "\t".into()],
                    ..result()
                });
                view.overview.update(&data, i18n::locale(cx));
                view.data = Some(data);
                cx.notify();
            })
            .unwrap();
        let tree = visual.update(draw_and_read);
        assert!(tree.all("overview-topic-list").is_empty());
        handle
            .update(&mut visual, |view, _, cx| {
                let mut data = view.data.take().unwrap();
                std::sync::Arc::make_mut(&mut data.meeting).enrichment = Some(result());
                view.overview.update(&data, i18n::locale(cx));
                view.data = Some(data);
                cx.notify();
            })
            .unwrap();
        for rem in [16., 20.] {
            visual.update(|window, cx| {
                window.set_rem_size(px(rem));
                window.refresh();
                window.draw(cx).clear(cx);
            });
            let width = visual.debug_bounds("summary-reading").unwrap().size.width;
            let card = visual.debug_bounds("meeting-about").unwrap().size.width;
            assert!(width <= px(rem * READING_MEASURE));
            assert!(width < card && width > px(rem * 10.));
        }
        visual.simulate_resize(gpui::size(px(550.), px(1000.)));
        visual.run_until_parked();
        draw(&mut visual);
        handle
            .update(&mut visual, |view, _, cx| {
                view.reveal_about(super::super::about::Section::Summary);
                cx.notify();
            })
            .unwrap();
        let tree = visual.update(draw_and_read);
        assert_eq!(
            tree.read(tree.find("actions-list")),
            ("List", "Action items list")
        );
    }
    fn about_tab_reveals_controls_inside_a_summary_taller_than_the_viewport(
        cx: &mut TestAppContext,
        size: broscribe_core::config::ReadingSize,
    ) {
        use super::super::about::Section;

        let (view, visual, _, _, _, _dir) = super::super::tests::open_edited_rooted(
            cx,
            |meeting, _| {
                let mut enrichment = result();
                enrichment.stale = false;
                enrichment.summary = (0..20)
                        .map(|n| format!("Paragraph {n}. The synthetic team agreed on the next steps for the observatory volunteers and telescope stations."))
                        .collect::<Vec<_>>()
                        .join("\n\n");
                // Instructions long enough to scroll their popover.
                enrichment.instructions = Some(
                        (0..12)
                            .map(|n| format!("Synthetic instruction {n}: keep the observatory rota in plain words."))
                            .collect::<Vec<_>>()
                            .join(" "),
                    );
                meeting.enrichment = Some(enrichment);
            },
        );
        crate::ui::kit::use_text_size(visual, size);
        view.update_in(visual, |view, window, cx| {
            view.about_expansion.expand_all();
            view.focus_about(Section::Summary, window, cx);
        });
        // The templates section is laid out in the card, not scrolled.
        crate::ui::kit::assert_tab_regions(
            visual,
            &format!("About at {size:?}"),
            &["enrichment-content", "templates-content"],
            &["custom instructions", "Edit templates"],
        );
        // The credit's instructions open in a popover whose text scrolls.
        assert!(crate::ui::kit::tab_to(visual, "custom instructions"));
        visual.simulate_keystrokes("enter");
        visual.run_until_parked();
        assert!(crate::ui::kit::assert_text_region(
            visual,
            &format!("Credit instructions at {size:?}"),
            "credit-instructions-text",
            "Custom instructions",
        ));
        visual.simulate_keystrokes("escape");
        visual.run_until_parked();
    }

    #[gpui::test]
    fn about_tab_reveals_controls_inside_a_summary_taller_than_the_viewport_at_standard(
        cx: &mut TestAppContext,
    ) {
        about_tab_reveals_controls_inside_a_summary_taller_than_the_viewport(
            cx,
            broscribe_core::config::ReadingSize::Standard,
        );
    }

    #[gpui::test]
    fn about_tab_reveals_controls_inside_a_summary_taller_than_the_viewport_at_largest(
        cx: &mut TestAppContext,
    ) {
        about_tab_reveals_controls_inside_a_summary_taller_than_the_viewport(
            cx,
            broscribe_core::config::ReadingSize::Largest,
        );
    }
}
