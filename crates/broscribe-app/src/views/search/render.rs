//! The global result cards and the variable-height result list.

use broscribe_core::index::{MeetingHit, MetadataMatch};
use broscribe_core::render::NameStyle;
use gpui::component::{
    ActiveTheme as _, button::ButtonVariants as _, scroll::ScrollableElement as _,
};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, Context, Div, ElementId, InteractiveElement as _, IntoElement,
    ParentElement as _, Role, SharedString, Stateful, StatefulInteractiveElement as _, Styled as _,
    Window, div,
};

use super::{Load, MatchMode, Moment, ResultKey, Row, SearchEvent, SearchView, Section};
use crate::i18n::{self, Key};
use crate::ui::Spoken as _;
use crate::ui::format::{format_clock, length, local_date, local_date_time, spoken_position};
use crate::ui::kit::{self, AvatarIdentity, AvatarSize, MeetingRow, StatusKind};
use crate::ui::type_scale::{TextRole, TextRoleExt as _};
use crate::views::library::{highlighted_snippet, plain_snippet};

impl gpui::Render for SearchView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let view = cx.entity();
        let empty = self.rows.is_empty();
        let loading = self.running.as_ref().map(|job| job.kind);
        let prompt = self.query.is_empty();
        let settled_empty = empty
            && !prompt
            && self.depth > 0
            && loading.is_none()
            && self.error.is_none()
            && self.transcript_error.is_none();
        let has_more = self.depth > 0 && self.cursors.has_more(self.transcript_error.is_none());
        let selected = self.active.clone();
        let focused = self.focus_handle().is_focused(window);
        let padding = if window.viewport_size().width / window.rem_size() <= 47.5 {
            kit::SPACE_4
        } else {
            kit::DESK_PADDING
        };
        // The results take the room the page leaves; at large text in a
        // short window the page scrolls instead of squeezing them away.
        kit::scroll_y("search-view")
            .role(Role::Main)
            .aria_label("Search results")
            // A div ignores `tab_stop` for a handle it is given; the
            // handle carries it.
            // A kit scroll area that tracks a handle rings itself.
            .track_focus(&self.focus.clone().tab_stop(empty || !focused))
            .capture_key_down(cx.listener(Self::key))
            .size_full()
            .min_h_0()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(kit::SPACE_2)
            .p(padding)
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_start()
                    .justify_between()
                    .gap(kit::SPACE_2)
                    .child(div().flex_1().min_w_0().child(self.status(loading, cx)))
                    .child(
                        kit::Button::new("search-all-action-items")
                            .debug_selector(|| "search-all-action-items".into())
                            .ghost()
                            .label(i18n::t(Key::SearchAllActionItems, cx))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.update(cx, |state, cx| {
                                    state.navigate(crate::state::Route::Actions, cx);
                                });
                            })),
                    ),
            )
            .when(prompt || settled_empty, |page| {
                let (title, body, action, event) = if prompt {
                    (
                        "Type what you're looking for".into(),
                        "Search finds meetings, people, tags and moments in transcripts.",
                        "Search",
                        SearchEvent::FocusToolbar,
                    )
                } else {
                    (
                        format!("No results for “{}”", self.query),
                        "Check the spelling or try fewer words.",
                        "Clear search",
                        SearchEvent::Clear,
                    )
                };
                let button = kit::design_button(
                    "search-empty-action",
                    action,
                    kit::ActionStyle {
                        variant: kit::ActionVariant::Primary,
                        ..Default::default()
                    },
                    cx,
                    move |_, _, cx| {
                        cx.emit(match event {
                            SearchEvent::FocusToolbar => SearchEvent::FocusToolbar,
                            _ => SearchEvent::Clear,
                        })
                    },
                );
                page.child(kit::empty_state(
                    "search-empty",
                    title,
                    div()
                        .id("search-empty-body")
                        .whitespace_normal()
                        .child(body),
                    false,
                    Some(button),
                    None,
                    cx,
                ))
            })
            .when(!empty, |page| {
                let result_sizing = view.downgrade();
                let list_state = self.list.clone();
                let last = self.rows.len() - 1;
                let results =
                    kit::virtual_list("search-rows", &self.list, move |index, window, cx| {
                        view.update(cx, |view, cx| view.render_row(index, &selected, window, cx))
                    })
                    .size_full()
                    .pr(kit::LIST_SCROLLBAR_GUTTER)
                    .min_h_0();
                // Fit short results once the virtual list has measured its
                // rows. Long results still get the whole available viewport.
                let results = div().size_full().child(results).on_children_prepainted(
                    move |_, window, cx| {
                        let height = list_state
                            .bounds_for_item(0)
                            .zip(list_state.bounds_for_item(last))
                            .map(|(first, last)| last.bottom() - first.top())
                            .filter(|height| *height <= list_state.viewport_bounds().size.height);
                        if result_sizing
                            .upgrade()
                            .is_some_and(|view| view.read(cx).results_height != height)
                        {
                            let view = result_sizing.clone();
                            window.defer(cx, move |_, cx| {
                                let _ = view.update(cx, |view, cx| {
                                    view.results_height = height;
                                    cx.notify();
                                });
                            });
                        }
                    },
                );
                page.child(
                    kit::desk_card("search-result-card", cx)
                        .debug_selector(|| "search-result-card".into())
                        .when_else(
                            self.results_height.is_some(),
                            // Keep the measured list from shrinking below its own rows.
                            |card| card.flex_none(),
                            |card| card.flex_1().min_h(gpui::rems(10.)),
                        )
                        .min_w_0()
                        .overflow_hidden()
                        .child(
                            div()
                                .id("search-results-list")
                                .debug_selector(|| "search-results-list".into())
                                .role(Role::ListBox)
                                .aria_label("Results by category")
                                .aria_keyshortcuts("ArrowUp ArrowDown Home End Enter Space Escape")
                                .relative()
                                .size_full()
                                .min_h_0()
                                .when_some(self.results_height, |list, height| {
                                    list.h(height).flex_none()
                                })
                                .child(results)
                                .vertical_scrollbar(&self.list),
                        ),
                )
            })
            .when(
                has_more && loading.is_none() && self.error.is_none(),
                |page| {
                    // A mouse, keyboard or assistive-technology user can request
                    // the next page even when the first fits without scrolling.
                    page.child(kit::text_action(
                        "search-more",
                        "Load more",
                        cx,
                        |view, window, cx| {
                            view.focus_handle().focus(window, cx);
                            view.load_more(window, cx);
                        },
                    ))
                },
            )
    }
}

impl SearchView {
    fn status(&self, loading: Option<Load>, cx: &Context<Self>) -> Div {
        let mut status = div().flex().flex_col().gap(kit::SPACE_1);
        if let Some((load, error)) = &self.error {
            let label = if *load == Load::More {
                "Couldn't load more search results."
            } else {
                "Couldn't search the library."
            };
            return status.child(self.failure(
                "search-failure",
                StatusKind::Failed,
                label,
                error,
                cx,
            ));
        }
        if let Some(error) = &self.transcript_error {
            let label = if self.mode.is_some() {
                "Couldn't load all transcript matches."
            } else {
                "Couldn't search transcripts. Showing title, people and tag matches."
            };
            status = status.child(self.failure(
                "search-transcript-failure",
                StatusKind::Attention,
                label,
                error,
                cx,
            ));
        }
        if let Some(mode) = &self.mode {
            let (words, reason) = match mode {
                MatchMode::Hybrid => ("Matched by words and by meaning", ""),
                MatchMode::Semantic => ("Matched by meaning", ""),
                MatchMode::Keyword(reason) => ("Matched by exact words", *reason),
            };
            status = status.child(
                kit::desk_card("search-mode-card", cx).child(kit::notice_line(
                    "search-mode",
                    StatusKind::Info,
                    words,
                    reason,
                    None,
                    cx,
                )),
            );
        }
        if let Some(words) = match loading {
            Some(Load::First) => Some("Searching…"),
            Some(Load::More) => Some("Loading more results…"),
            Some(Load::Refresh) if self.rows.is_empty() => Some("Searching…"),
            _ => None,
        } {
            status = status.child(kit::notice_line(
                "search-loading",
                StatusKind::Pending,
                words,
                "",
                None,
                cx,
            ));
        }
        status
    }

    fn failure(
        &self,
        id: &'static str,
        kind: StatusKind,
        label: &'static str,
        error: &str,
        cx: &Context<Self>,
    ) -> Div {
        kit::notice_line(
            id,
            kind,
            label,
            error.to_owned(),
            Some(
                kit::text_action(
                    SharedString::from(format!("{id}-retry")),
                    "Try again",
                    cx,
                    Self::retry,
                )
                .into_any_element(),
            ),
            cx,
        )
    }

    fn render_row(
        &self,
        index: usize,
        active: &Option<ResultKey>,
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        let Some(row) = self.rows.get(index) else {
            return div().into_any_element();
        };
        match row {
            Row::Heading(section, count) => {
                kit::card_header(section.id(), section.title(), Some(*count), [], cx)
                    .when(index != 0, |header| {
                        header.border_t_1().border_color(cx.theme().border)
                    })
                    .px(kit::SPACE_4)
                    .pt(kit::SPACE_4)
                    .pb(kit::SPACE_2)
                    .into_any_element()
            }
            Row::MeetingGroup(label) => group_heading(*label, *label, None, cx).into_any_element(),
            Row::MomentGroup(index) => {
                let group = &self.results.groups[*index];
                group_heading(
                    SharedString::from(format!("search-moment-group-{}", group[0].meeting_id)),
                    title(&group[0].meeting_title),
                    Some(local_date(&group[0].started_at)),
                    cx,
                )
                .into_any_element()
            }
            Row::Result(key) => {
                let selected = active.as_ref() == Some(key);
                let focused = self.row_focus[key].is_focused(window);
                let result = match key {
                    ResultKey::Meeting(id) => self.meeting(
                        key,
                        self.results
                            .meetings
                            .iter()
                            .find(|hit| hit.meeting_id == *id),
                        self.results
                            .group_by_id
                            .get(id)
                            .map(|index| &self.results.groups[*index][0]),
                        selected,
                        focused,
                        cx,
                    ),
                    ResultKey::Person(id) => {
                        let person = self
                            .results
                            .people
                            .iter()
                            .find(|person| person.id == *id)
                            .expect("projected person");
                        let identity = if person.is_self {
                            AvatarIdentity::Me
                        } else {
                            AvatarIdentity::Person {
                                name: &person.name,
                                hue: person.hue,
                            }
                        };
                        let who = if person.is_self {
                            format!("{} (you)", person.name)
                        } else {
                            person.name.clone()
                        };
                        self.action_row(
                            SharedString::from(format!("search-person-{id}")),
                            key,
                            who.clone(),
                            selected,
                            focused,
                            cx,
                        )
                        .items_center()
                        .child(kit::person_avatar(
                            "search-person-avatar",
                            identity,
                            AvatarSize::Sm,
                            cx,
                        ))
                        .child(
                            div()
                                .min_w_0()
                                .whitespace_normal()
                                .text_role(TextRole::Label)
                                .child(who),
                        )
                    }
                    ResultKey::Tag(tag) => {
                        let (_, count) = self
                            .results
                            .tags
                            .iter()
                            .find(|(name, _)| name == tag)
                            .expect("projected tag");
                        let details = if *count == 1 {
                            "1 meeting".to_owned()
                        } else {
                            format!("{count} meetings")
                        };
                        self.action_row(
                            SharedString::from(format!("search-tag-{tag}")),
                            key,
                            format!("Show meetings tagged {tag}, {details}"),
                            selected,
                            focused,
                            cx,
                        )
                        .flex_wrap()
                        .items_center()
                        .child(
                            div()
                                .min_w_0()
                                .whitespace_normal()
                                .text_role(TextRole::Label)
                                .child(tag.clone()),
                        )
                        .child(
                            div()
                                .text_role(TextRole::Caption)
                                .text_color(kit::row_metadata_colour(selected, cx))
                                .child(details),
                        )
                    }
                    ResultKey::Moment(id, segment) => self.moment(
                        key,
                        self.results.moment(id, *segment),
                        selected,
                        focused,
                        cx,
                    ),
                };
                div()
                    .px(kit::SPACE_2)
                    .pb(kit::SPACE_HALF)
                    // A ring, not a fill: the fill is the selected row's.
                    .child(kit::focus_ring(&self.row_focus[key], result).rounded(cx.theme().radius))
                    .into_any_element()
            }
        }
    }

    fn meeting(
        &self,
        key: &ResultKey,
        hit: Option<&MeetingHit>,
        moment: Option<&Moment>,
        selected: bool,
        focused: bool,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let (id, name, date) = match (hit, moment) {
            (Some(hit), _) => (
                &hit.meeting_id,
                title(&hit.title),
                local_date_time(&hit.started_at),
            ),
            (None, Some(moment)) => (
                &moment.meeting_id,
                title(&moment.meeting_title),
                local_date_time(&moment.started_at),
            ),
            (None, None) => unreachable!("projected meeting"),
        };
        let mut facts = vec![date];
        let mut people = Vec::new();
        if let Some(hit) = hit {
            facts.push(length(hit.duration_s));
            if let Some(reason) = hit.metadata_match {
                facts.push(match reason {
                    MetadataMatch::Title => "Matched in title".into(),
                    MetadataMatch::People => hit.matched_person.as_ref().map_or_else(
                        || "Matched in people".into(),
                        |name| format!("Matched in people · {name}"),
                    ),
                    MetadataMatch::Tags => "Matched in tags".into(),
                });
            }
            people.extend(hit.row.participants.iter().map(|person| {
                if person.is_self {
                    AvatarIdentity::Me
                } else {
                    AvatarIdentity::Person {
                        name: &person.display_name,
                        hue: person.hue,
                    }
                }
            }));
        } else if let Some(moment) = moment {
            facts.push(format!(
                "{} · {}",
                NameStyle::Plain.apply(
                    moment
                        .speaker_display_name
                        .as_deref()
                        .unwrap_or(&moment.speaker_name)
                ),
                format_clock(moment.start)
            ));
        }
        let facts = facts.iter().map(String::as_str).collect::<Vec<_>>();
        let activate = key.clone();
        kit::meeting_row(
            SharedString::from(format!("search-meeting-{id}")),
            MeetingRow {
                title: name,
                facts: &facts,
                flag: None,
                people: &people,
                selected,
                list_focused: focused,
            },
            // As an action row: the focused selected row is a Tab stop.
            &self.row_focus[key].clone().tab_stop(selected && focused),
            cx,
            move |view, _, cx| view.activate(activate.clone(), cx),
        )
        .debug_selector(|| "search-meeting-row".into())
        .when_some(moment.filter(|_| hit.is_none()), |row, moment| {
            row.child(
                div()
                    .text_role(TextRole::Reading)
                    .min_w_0()
                    .w_full()
                    .flex_none()
                    .whitespace_normal()
                    .child(highlighted_snippet("", &moment.snippet, cx)),
            )
        })
    }

    fn moment(
        &self,
        key: &ResultKey,
        moment: &Moment,
        selected: bool,
        focused: bool,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let speaker = NameStyle::Plain.apply(
            moment
                .speaker_display_name
                .as_deref()
                .unwrap_or(&moment.speaker_name),
        );
        let plain = plain_snippet(&moment.snippet);
        let name = format!(
            "{} at {}, {}",
            speaker,
            spoken_position(moment.start),
            plain
        );
        let id = SharedString::from(format!(
            "search-moment-{}-{}",
            moment.meeting_id, moment.segment_id
        ));
        self.action_row(id, key, name, selected, focused, cx)
            .aria_description(format!(
                "Open this line in {}",
                title(&moment.meeting_title)
            ))
            .flex_col()
            .gap(kit::SPACE_1)
            .when(!selected && !focused, |row| kit::as_inset(row, cx))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(kit::SPACE_2)
                    .text_color(kit::row_metadata_colour(selected, cx))
                    .child(
                        div()
                            .text_role(TextRole::Mono)
                            .child(format_clock(moment.start)),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .whitespace_normal()
                            .text_role(TextRole::Caption)
                            .child(speaker),
                    ),
            )
            .child(
                div()
                    .min_w_0()
                    .whitespace_normal()
                    .text_role(TextRole::Reading)
                    .child(highlighted_snippet("", &moment.snippet, cx)),
            )
    }

    fn action_row(
        &self,
        id: impl Into<ElementId>,
        key: &ResultKey,
        name: String,
        selected: bool,
        focused: bool,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let focus = &self.row_focus[key];
        let activate = key.clone();
        kit::list_row(id, selected, focused, cx)
            .spoken(Role::ListBoxOption, name)
            .aria_selected(selected)
            .track_focus(&focus.clone().tab_stop(selected && focused))
            .py(kit::SPACE_2)
            .px(kit::SPACE_3)
            .on_click(cx.listener(move |view, _, _, cx| {
                view.activate(activate.clone(), cx);
                cx.stop_propagation();
            }))
    }
}

impl Section {
    fn id(self) -> &'static str {
        match self {
            Self::Meetings => "search-meetings",
            Self::People => "search-people",
            Self::Tags => "search-tags",
            Self::Moments => "search-moments",
        }
    }

    fn title(self) -> &'static str {
        match self {
            Self::Meetings => "Meetings",
            Self::People => "People",
            Self::Tags => "Tags",
            Self::Moments => "Moments",
        }
    }
}

fn title(title: &Option<String>) -> &str {
    title
        .as_deref()
        .filter(|text| !text.trim().is_empty())
        .unwrap_or("Untitled meeting")
}

fn group_heading(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    detail: Option<String>,
    cx: &App,
) -> Stateful<Div> {
    let label = label.into();
    let name = detail
        .as_ref()
        .map_or_else(|| label.clone(), |date| format!("{label}, {date}").into());
    div()
        .id(id)
        .spoken(Role::Heading, name)
        .aria_level(3)
        .flex()
        .flex_wrap()
        .items_baseline()
        .gap(kit::SPACE_2)
        .px(kit::SPACE_4)
        .pt(kit::SPACE_2)
        .pb(kit::SPACE_1)
        .child(
            div()
                .min_w_0()
                .whitespace_normal()
                .text_role(TextRole::Label)
                .child(label),
        )
        .when_some(detail, |row, date| {
            row.child(
                div()
                    .text_role(TextRole::Caption)
                    .text_color(cx.theme().muted_foreground)
                    .child(date),
            )
        })
}
