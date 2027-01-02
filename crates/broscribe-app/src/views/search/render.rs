//! The global result cards and the variable-height result list.

use broscribe_core::index::{GeneratedHit, GeneratedKind, MeetingHit, MetadataMatch};
use gpui::assets::IconName;
use gpui::base::Selectable as _;
use gpui::component::{
    ActiveTheme as _, Sizable as _, button::ButtonVariants as _, input::InputState,
};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, Context, Div, ElementId, Entity, Focusable as _, InteractiveElement as _,
    IntoElement, ParentElement as _, Role, SharedString, Stateful, StatefulInteractiveElement as _,
    Styled as _, Window, div,
};

use super::{AppState, Load, MatchMode, Moment, ResultKey, Row, SearchEvent, SearchView, Section};
use crate::i18n::{self, Key, Locale, PluralKey};
use crate::ui::Spoken as _;
use crate::ui::format::{
    format_clock, length_in, local_date_in, local_date_time_in, spoken_date_time_in,
    spoken_length_in, spoken_local_date_in, spoken_position_in,
};
use crate::ui::kit::{self, AvatarIdentity, AvatarSize, MeetingRow, StatusKind};
use crate::ui::type_scale::{TextRole, TextRoleExt as _};
use crate::views::library::{
    highlighted_snippet, plain_snippet, search_speaker_in, snippet_position, spoken_snippet,
};
use crate::views::template_catalog::result_name_in;

impl Moment {
    fn speaker(&self, locale: Locale) -> String {
        search_speaker_in(
            locale,
            self.speaker_id,
            &self.speaker_name,
            self.speaker_display_name.as_deref(),
        )
    }
}

/// The choice to search by keywords only, inside both search fields so that
/// it can be made before typing. It shows while the words could go to a
/// search server, and while it is on, to turn it off.
pub(crate) fn keywords_only_toggle(
    id: &'static str,
    input: &Entity<InputState>,
    state: &Entity<AppState>,
    cx: &App,
) -> Option<kit::Button> {
    let on = state.read(cx).keywords_only(cx);
    if !on && !state.read(cx).searches_remotely() {
        return None;
    }
    let (icon, hint) = if on {
        (IconName::Lock, Key::SearchKeywordsOnlyOn)
    } else {
        (IconName::LockOpen, Key::SearchKeywordsOnlyOff)
    };
    let (input, state) = (input.clone(), state.clone());
    Some(
        kit::Button::new(id)
            .debug_selector(move || id.into())
            .icon(icon)
            .ghost()
            .xsmall()
            .selected(on)
            .toggled(on)
            .accessibility_label(i18n::t(Key::SearchKeywordsOnly, cx))
            .tooltip(i18n::t(hint, cx))
            .on_click(move |_, window, cx| {
                // Turned off, it empties the field: ready for new words.
                if state.read(cx).keywords_only(cx) && !input.read(cx).value().is_empty() {
                    input.focus_handle(cx).focus(window, cx);
                }
                state.update(cx, |state, cx| state.toggle_keywords_only(cx));
            }),
    )
}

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
            && self.transcript_error.is_none()
            && !self.incomplete;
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
            .aria_label(i18n::t(Key::SearchResults, cx))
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
                    .when(
                        self.state.read(cx).config().visual_context.meetings,
                        |row| {
                            row.child(
                                kit::Button::new("search-screen-toggle")
                                    .debug_selector(|| "search-screen-toggle".into())
                                    .ghost()
                                    .label(i18n::t(
                                        if self.screen.is_some() {
                                            Key::CommonClose
                                        } else {
                                            Key::SearchScreen
                                        },
                                        cx,
                                    ))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.toggle_screen(window, cx);
                                    })),
                            )
                        },
                    )
                    .child(
                        kit::Button::new("search-all-action-items")
                            .debug_selector(|| "search-all-action-items".into())
                            .ghost()
                            .label(i18n::t(Key::SearchAllActionItems, cx))
                            .on_click(cx.listener(|this, _, _, cx| {
                                cx.emit(SearchEvent::OpenActions(this.query.clone()));
                            })),
                    ),
            )
            .children(self.screen.as_ref().map(|panel| panel.render(cx)))
            .when(prompt || settled_empty, |page| {
                let (title, body, action, event) = if prompt {
                    (
                        i18n::t(Key::SearchPrompt, cx).to_owned(),
                        Key::SearchScope,
                        Key::NavSearch,
                        SearchEvent::FocusToolbar,
                    )
                } else {
                    (
                        i18n::fmt(Key::LibraryEmptyNoResults, &[("query", &self.query)], cx),
                        Key::SearchSuggestion,
                        Key::LibraryEmptyClearSearch,
                        SearchEvent::Clear,
                    )
                };
                let button = kit::design_button(
                    "search-empty-action",
                    i18n::t(action, cx),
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
                        .child(i18n::t(body, cx)),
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
                                .aria_label(i18n::t(Key::SearchCategories, cx))
                                .aria_keyshortcuts("ArrowUp ArrowDown Home End Enter Space Escape")
                                .relative()
                                .size_full()
                                .min_h_0()
                                .when_some(self.results_height, |list, height| {
                                    list.h(height).flex_none()
                                })
                                .child(results)
                                .child(kit::vertical_scrollbar(&self.list)),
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
                        i18n::t(Key::LibraryWaitingLoadMore, cx),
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
        let locale = i18n::locale(cx);
        let mut status = div().flex().flex_col().gap(kit::SPACE_1);
        if let Some((load, error)) = &self.error {
            let label = if matches!(load, Load::More | Load::Retry) {
                Key::SearchFailedMore
            } else {
                Key::LibrarySearchFailed
            };
            return status.child(self.failure(
                "search-failure",
                StatusKind::Failed,
                label,
                error.user_text_in(locale),
                cx,
            ));
        }
        if let Some(error) = &self.transcript_error {
            let label = if self.mode.is_some() {
                Key::SearchFailedMatches
            } else {
                Key::SearchFailedTranscripts
            };
            status = status.child(self.failure(
                "search-transcript-failure",
                StatusKind::Attention,
                label,
                error.user_text_in(locale),
                cx,
            ));
        }
        if self.incomplete {
            status = status.child(kit::notice_line(
                "search-incomplete",
                StatusKind::Attention,
                i18n::t_in(locale, Key::SearchIncomplete),
                "",
                None,
                cx,
            ));
        }
        if let Some(mode) = &self.mode {
            let (words, reason) = match mode {
                MatchMode::Hybrid => (Key::SearchModeHybrid, ""),
                MatchMode::Semantic => (Key::SearchModeSemantic, ""),
                MatchMode::KeywordsOnly => (Key::SearchModeKeyword, ""),
                MatchMode::Keyword(reason) => (Key::SearchModeKeyword, i18n::t_in(locale, *reason)),
            };
            status = status.child(
                kit::desk_card("search-mode-card", cx).child(kit::notice_line(
                    "search-mode",
                    StatusKind::Info,
                    i18n::t_in(locale, words),
                    reason,
                    None,
                    cx,
                )),
            );
        }
        if let Some(words) = match loading {
            Some(Load::First) => Some(Key::LibraryListSearching),
            Some(Load::More | Load::Retry) => Some(Key::SearchLoadingMore),
            Some(Load::Refresh) if self.rows.is_empty() => Some(Key::LibraryListSearching),
            Some(Load::Refresh) if self.mode.is_none() => Some(Key::SearchLoadingMore),
            _ => None,
        } {
            status = status.child(kit::notice_line(
                "search-loading",
                StatusKind::Pending,
                i18n::t_in(locale, words),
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
        label: Key,
        error: String,
        cx: &Context<Self>,
    ) -> Div {
        kit::notice_line(
            id,
            kind,
            i18n::t(label, cx),
            error,
            Some(
                kit::text_action(
                    SharedString::from(format!("{id}-retry")),
                    i18n::t(Key::CommonTryAgain, cx),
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
        let locale = i18n::locale(cx);
        match row {
            Row::Heading(section, count) => kit::card_header(
                section.id(),
                i18n::t_in(locale, section.title()),
                Some(*count),
                [],
                cx,
            )
            .when(index != 0, |header| {
                header.border_t_1().border_color(cx.theme().border)
            })
            .px(kit::SPACE_4)
            .pt(kit::SPACE_4)
            .pb(kit::SPACE_2)
            .into_any_element(),
            Row::MeetingGroup(label) => group_heading(
                ("search-meeting-group", *label as usize),
                i18n::t_in(locale, *label),
                None,
                cx,
            )
            .into_any_element(),
            Row::MomentGroup(index) => {
                let group = &self.results.groups[*index];
                group_heading(
                    SharedString::from(format!("search-moment-group-{}", group[0].meeting_id)),
                    title(&group[0].meeting_title, cx),
                    Some(&group[0].started_at),
                    cx,
                )
                .into_any_element()
            }
            Row::Result(key, source) => {
                let selected = active.as_ref() == Some(key);
                let focused = self.row_focus[key].is_focused(window);
                let result = match key {
                    ResultKey::Meeting(id) => self.meeting(
                        key,
                        source.map(|ix| &self.results.meetings[ix]),
                        self.results
                            .group_by_id
                            .get(id)
                            .map(|index| &self.results.groups[*index][0]),
                        selected,
                        focused,
                        cx,
                    ),
                    ResultKey::Person(id) => {
                        let person = &self.results.people[source.expect("projected person")];
                        let identity = if person.is_self {
                            AvatarIdentity::Me
                        } else {
                            AvatarIdentity::Person {
                                name: &person.name,
                                hue: person.hue,
                            }
                        };
                        let who = if person.is_self && person.name.trim().is_empty() {
                            i18n::t(Key::PeopleListMe, cx).to_owned()
                        } else if person.is_self {
                            i18n::fmt(Key::SearchYou, &[("name", &person.name)], cx)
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
                        let (_, count) = &self.results.tags[source.expect("projected tag")];
                        let details =
                            i18n::plural(PluralKey::LibraryListMeetingCount, u64::from(*count), cx);
                        self.action_row(
                            SharedString::from(format!("search-tag-{tag}")),
                            key,
                            i18n::fmt(
                                Key::SearchShowTag,
                                &[("tag", tag), ("details", &details)],
                                cx,
                            ),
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
                    ResultKey::Generated(_, _) => {
                        let hit = &self.results.generated[source.expect("projected text")];
                        self.generated(key, hit, selected, focused, cx)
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
        let locale = i18n::locale(cx);
        let (id, name, date) = match (hit, moment) {
            (Some(hit), _) => (&hit.meeting_id, title(&hit.title, cx), &hit.started_at),
            (None, Some(moment)) => (
                &moment.meeting_id,
                title(&moment.meeting_title, cx),
                &moment.started_at,
            ),
            (None, None) => unreachable!("projected meeting"),
        };
        let mut facts = vec![local_date_time_in(locale, date)];
        let mut spoken = vec![spoken_date_time_in(locale, date)];
        let mut people = Vec::new();
        if let Some(hit) = hit {
            facts.push(length_in(locale, hit.duration_s));
            spoken.push(spoken_length_in(locale, hit.duration_s));
            if let Some(reason) = hit.metadata_match {
                let key = match reason {
                    MetadataMatch::Title => Key::LibraryRowTitleMatch,
                    MetadataMatch::People => Key::SearchMatchPeople,
                    MetadataMatch::Tags => Key::SearchMatchTags,
                };
                let mut label = i18n::t_in(locale, key).to_owned();
                if reason == MetadataMatch::People
                    && let Some(name) = &hit.matched_person
                {
                    label.push_str(" · ");
                    label.push_str(name);
                }
                spoken.push(label.clone());
                facts.push(label);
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
            spoken.extend(
                people
                    .iter()
                    .map(|person| person.accessible_name(cx).to_string()),
            );
        } else if let Some(moment) = moment {
            let speaker = moment.speaker(locale);
            facts.push(snippet_position(&speaker, moment.start));
            if !speaker.is_empty() {
                spoken.push(speaker);
            }
            spoken.push(spoken_position_in(locale, moment.start));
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
        .aria_description(spoken.join(" · "))
        .debug_selector(|| "search-meeting-row".into())
        .when_some(moment.filter(|_| hit.is_none()), |row, moment| {
            row.child(
                div()
                    .text_role(TextRole::Reading)
                    .px(kit::SPACE_4)
                    .pb(kit::SPACE_3)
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
        let locale = i18n::locale(cx);
        let speaker = moment.speaker(locale);
        let name = spoken_snippet(locale, &speaker, moment.start, &moment.snippet);
        let id = SharedString::from(format!(
            "search-moment-{}-{}",
            moment.meeting_id, moment.segment_id
        ));
        self.action_row(id, key, name, selected, focused, cx)
            .aria_description(i18n::fmt(
                Key::SearchOpenLine,
                &[("title", title(&moment.meeting_title, cx))],
                cx,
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
                    .when(!speaker.is_empty(), |row| {
                        row.child(
                            div()
                                .min_w_0()
                                .whitespace_normal()
                                .text_role(TextRole::Caption)
                                .child(speaker),
                        )
                    }),
            )
            .child(
                div()
                    .min_w_0()
                    .whitespace_normal()
                    .text_role(TextRole::Reading)
                    .child(highlighted_snippet("", &moment.snippet, cx)),
            )
    }

    fn generated(
        &self,
        key: &ResultKey,
        hit: &GeneratedHit,
        selected: bool,
        focused: bool,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let locale = i18n::locale(cx);
        let kind = match (hit.kind, &hit.template_id, &hit.template_name) {
            (_, Some(id), Some(name)) => result_name_in(locale, id, name),
            (GeneratedKind::Note, ..) => i18n::t(Key::MeetingLineNote, cx),
            (GeneratedKind::Bookmark, ..) => i18n::t(Key::MeetingLineBookmark, cx),
            (GeneratedKind::SavedNote, ..) => i18n::t(Key::ExportSavedNotes, cx),
            _ => i18n::t(Key::MeetingAboutSummary, cx),
        };
        let meeting = title(&hit.meeting_title, cx);
        let stale = hit.stale.then(|| i18n::t(Key::TemplatesStale, cx));
        let mut spoken = vec![kind.to_owned(), meeting.to_owned()];
        spoken.push(spoken_local_date_in(locale, &hit.started_at));
        spoken.extend(hit.at_s.map(|at_s| spoken_position_in(locale, at_s)));
        spoken.extend(stale.map(str::to_owned));
        spoken.push(plain_snippet(&hit.snippet));
        let id = SharedString::from(format!("search-generated-{}-{}", hit.meeting_id, hit.key));
        self.action_row(id, key, spoken.join(", "), selected, focused, cx)
            .flex_col()
            .gap(kit::SPACE_1)
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(kit::SPACE_2)
                    .child(
                        div()
                            .min_w_0()
                            .whitespace_normal()
                            .text_role(TextRole::Label)
                            .child(format!("{kind} · {meeting}")),
                    )
                    .child(
                        div()
                            .text_role(TextRole::Caption)
                            .text_color(kit::row_metadata_colour(selected, cx))
                            .child(local_date_in(locale, &hit.started_at)),
                    )
                    .children(hit.at_s.map(|at_s| {
                        div()
                            .text_role(TextRole::Mono)
                            .text_color(kit::row_metadata_colour(selected, cx))
                            .child(format_clock(at_s))
                    }))
                    .children(stale.map(|text| kit::badge(kit::BadgeTone::Attention, text, cx))),
            )
            .child(
                div()
                    .min_w_0()
                    .whitespace_normal()
                    .text_role(TextRole::Reading)
                    .child(highlighted_snippet("", &hit.snippet, cx)),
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
            Self::Generated => "search-generated",
            Self::Moments => "search-moments",
        }
    }

    fn title(self) -> Key {
        match self {
            Self::Meetings => Key::NavMeetings,
            Self::People => Key::NavPeople,
            Self::Tags => Key::SearchTags,
            Self::Generated => Key::SearchGenerated,
            Self::Moments => Key::SearchMoments,
        }
    }
}

fn title<'a>(title: &'a Option<String>, cx: &App) -> &'a str {
    title
        .as_deref()
        .filter(|text| !text.trim().is_empty())
        .unwrap_or_else(|| i18n::t(Key::CommonUntitledMeeting, cx))
}

fn group_heading(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    date: Option<&chrono::DateTime<chrono::FixedOffset>>,
    cx: &App,
) -> Stateful<Div> {
    let label = label.into();
    let locale = i18n::locale(cx);
    let name = date.map_or_else(
        || label.clone(),
        |date| format!("{label}, {}", spoken_local_date_in(locale, date)).into(),
    );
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
        .when_some(date, |row, date| {
            row.child(
                div()
                    .text_role(TextRole::Caption)
                    .text_color(cx.theme().muted_foreground)
                    .child(local_date_in(locale, date)),
            )
        })
}
