//! The saved meeting's About sections and their disclosure state.

use super::*;
use crate::i18n::PluralKey;
use broscribe_core::ledger::visual::{self, ScreenCopies, ScreenDestination};
use gpui::{Rems, SharedString, base::ElementExt as _, relative};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Section {
    Summary,
    Decisions,
    Actions,
    Topics,
    Templates,
    Speakers,
    Timeline,
    Details,
    Screen,
}

impl Section {
    pub(super) const ALL: [Self; 9] = [
        Self::Summary,
        Self::Decisions,
        Self::Actions,
        Self::Topics,
        Self::Templates,
        Self::Speakers,
        Self::Timeline,
        Self::Details,
        Self::Screen,
    ];

    fn rail(self) -> bool {
        matches!(self, Self::Speakers | Self::Timeline)
    }

    fn labels(self) -> (&'static str, Key) {
        match self {
            Self::Summary => ("about-summary", Key::MeetingAboutSummary),
            Self::Decisions => ("about-decisions", Key::ActionsDecisions),
            Self::Actions => ("about-actions", Key::MeetingAboutActions),
            Self::Topics => ("about-topics", Key::MeetingAboutTopics),
            Self::Templates => ("about-templates", Key::SettingsTemplatesHeading),
            Self::Speakers => ("about-speakers", Key::MeetingAboutSpeakers),
            Self::Timeline => ("about-timeline", Key::MeetingAboutTimeline),
            Self::Details => ("about-details", Key::FeedbackImportDetails),
            Self::Screen => ("about-screen", Key::ScreenCopies),
        }
    }
}

#[derive(Default)]
pub(super) struct Expansion([Option<bool>; Section::ALL.len()]);

#[cfg(test)]
impl Expansion {
    pub(super) fn expand_all(&mut self) {
        self.0.fill(Some(true));
    }
}

/// Only an explicit disclosure reads these copies. They never enter the
/// shared meeting snapshot, the notes editor or the generation panels.
pub(super) struct Copies {
    _load: Task<()>,
    result: Option<Result<ScreenCopies>>,
    page: usize,
}

const ABOUT_MEASURE: Rems = rems(26.);

impl Expansion {
    fn is_open(&self, section: Section, has_summary: bool) -> bool {
        self.0[section as usize].unwrap_or(match section {
            Section::Summary | Section::Speakers => true,
            Section::Decisions | Section::Actions => has_summary,
            Section::Timeline => !has_summary,
            Section::Topics | Section::Templates | Section::Details | Section::Screen => false,
        })
    }

    pub(super) fn open(&mut self, section: Section) {
        self.0[section as usize] = Some(true);
    }
}

impl MeetingView {
    #[cfg(test)]
    pub(crate) fn open_about_topics_for_test(&mut self, cx: &mut Context<Self>) {
        self.about_expansion.open(Section::Topics);
        cx.notify();
    }

    pub(super) fn about_label(&self, cx: &App) -> &'static str {
        if self
            .data
            .as_ref()
            .is_some_and(|data| !data.meeting.import_kind.is_meeting())
        {
            i18n::t(Key::MeetingAboutAudio, cx)
        } else {
            i18n::t(Key::MeetingAboutMeeting, cx)
        }
    }

    pub(super) fn sync_about_visibility(&mut self, cx: &mut Context<Self>) {
        let Some(data) = &self.data else { return };
        let has_summary = data.meeting.enrichment.is_some();
        let visible = self.primary_tab == MeetingTab::Overview
            && (!self.stacked || self.tab != MeetingTab::Speakers);
        // Using the speakers rail can change the active tab while the
        // summary and its local copies remain visible beside it.
        if !visible {
            self.screen_copies = None;
        }
        let summary = visible && self.about_expansion.is_open(Section::Summary, has_summary);
        self.generate.update(cx, |panel, cx| {
            panel.set_visible(summary, cx);
            if summary {
                panel.ensure_loaded(cx);
            }
        });
        let templates = visible
            && self
                .about_expansion
                .is_open(Section::Templates, has_summary);
        self.templates
            .update(cx, |panel, cx| panel.set_visible(templates, cx));
    }

    /// Without a summary, linked manual actions still open their section.
    fn section_open(&self, section: Section, data: &MeetingData) -> bool {
        if section == Section::Screen {
            return self.screen_copies.is_some();
        }
        let filled = data.meeting.enrichment.is_some()
            || (section == Section::Actions && data.linked_actions != Some(0));
        self.about_expansion.is_open(section, filled)
    }

    fn toggle_about(&mut self, section: Section, window: &mut Window, cx: &mut Context<Self>) {
        let Some(data) = &self.data else { return };
        let expanded = self.section_open(section, data);
        if section == Section::Screen {
            if self.screen_copies.take().is_none() {
                self.load_screen_copies(cx);
            }
            cx.notify();
            return;
        }
        self.about_expansion.0[section as usize] = Some(!expanded);
        if expanded && matches!(section, Section::Speakers) {
            if self
                .naming
                .as_ref()
                .is_some_and(|session| matches!(session.target, NamingTarget::Speaker(_)))
            {
                self.end_naming(cx);
            }
            if let Some((_, details)) = self.speaker_details.take() {
                details.dismiss_to(
                    &self.about_section_focus[Section::Speakers as usize],
                    window,
                    cx,
                );
            }
            self.speaker_menu = None;
            self.samples.stop(&self.state, cx);
        }
        if expanded && matches!(section, Section::Actions) {
            self.close_action_editor(window, cx);
        }
        self.sync_about_visibility(cx);
        cx.notify();
    }

    /// Actions added by hand are listed and edited in Actions.
    fn linked_actions(&self, data: &MeetingData, cx: &Context<Self>) -> Option<Div> {
        let count = match data.linked_actions {
            Some(0) => return None,
            Some(n) => text_line(
                "meeting-linked-actions",
                Role::Label,
                i18n::plural(PluralKey::ActionsSourceManual, n as u64, cx),
            ),
            None => kit::status_line(
                "meeting-linked-actions",
                kit::StatusKind::Attention,
                i18n::t(Key::ActionsTodayFailed, cx),
                cx,
            ),
        };
        let id = data.meeting.id.clone();
        Some(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(kit::SPACE_2)
                .child(count)
                .child(kit::text_action(
                    "meeting-open-actions",
                    i18n::t(Key::PeopleListAllActions, cx),
                    cx,
                    move |this, _, cx| {
                        let meeting = Some(id.clone());
                        this.state.update(cx, |_, cx| {
                            cx.emit(crate::state::AppEvent::OpenLinkedActions {
                                meeting,
                                owner: None,
                            })
                        });
                    },
                )),
        )
    }

    pub(super) fn focus_about(
        &mut self,
        section: Section,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if section.rail() {
            if self.stacked {
                self.set_tab(MeetingTab::Speakers, cx);
            }
        } else if self.primary_tab != MeetingTab::Overview || self.tab == MeetingTab::Speakers {
            self.set_tab(MeetingTab::Overview, cx);
        }
        self.about_section_focus[section as usize].focus(window, cx);
        self.reveal_about(section);
        cx.notify();
    }

    pub(super) fn reveal_about(&mut self, section: Section) {
        let scroll = if section.rail() {
            &self.rail_scroll
        } else {
            &self.enrichment_scroll
        };
        let index = Section::ALL
            .iter()
            .filter(|s| s.rail() == section.rail())
            .position(|s| *s == section)
            .unwrap_or_default();
        scroll.scroll_to_top_of_item(index + usize::from(self.stacked));
    }

    pub(super) fn about_card(&self, window: &Window, cx: &Context<Self>) -> Stateful<Div> {
        self.section_card(false, window, cx)
    }

    pub(super) fn section_card(
        &self,
        rail: bool,
        window: &Window,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let Some(data) = self.data.as_ref() else {
            return kit::desk_card("meeting-about", cx);
        };
        let result = data.meeting.enrichment.as_ref();
        let has_summary = result.is_some();
        let width = self.about_width;
        let width_for_layout = if width > gpui::Pixels::ZERO {
            width
        } else {
            ABOUT_MEASURE.to_pixels(window.rem_size())
        };
        let view = cx.weak_entity();
        let sections = Section::ALL
            .into_iter()
            .filter(move |s| s.rail() == rail)
            .filter(|s| {
                *s != Section::Screen
                    || (data.meeting.ledger_tracked
                        && data.meeting.processing.status == ProcessingStatus::Done
                        && broscribe_core::cleanup::recording_session(&data.meeting).is_some())
            })
            .enumerate()
            .map(|(index, section)| {
                let (id, key) = section.labels();
                let title = i18n::t(key, cx);
                let label: SharedString =
                    if section == Section::Timeline && !self.timeline.is_empty() {
                        let notes = self
                            .timeline
                            .iter()
                            .filter(|marker| marker.is_note())
                            .count();
                        let bookmarks = self.timeline.len() - notes;
                        let counts = [
                            (bookmarks, PluralKey::MeetingAboutBookmarks),
                            (notes, PluralKey::MeetingAboutNotes),
                        ]
                        .into_iter()
                        .filter(|(total, _)| *total > 0)
                        .map(|(total, key)| i18n::plural(key, total as u64, cx))
                        .collect::<Vec<_>>()
                        .join(" · ");
                        format!("{title} · {counts}").into()
                    } else {
                        title.into()
                    };
                let expanded = self.section_open(section, data);
                let inline_generation =
                    section == Section::Summary && has_summary && expanded && !self.stacked;
                let count = match section {
                    Section::Decisions => result.map(|result| result.decisions.len()),
                    Section::Actions => Some(
                        result.map_or(0, |result| result.actions.len())
                            + data.linked_actions.unwrap_or(0),
                    ),
                    Section::Topics => {
                        result.map(|result| overview::visible_topics(result).count())
                    }
                    _ => None,
                }
                .filter(|count| *count > 0);
                let content = expanded.then(|| {
                    let content = match section {
                        Section::Summary => Some(self.summary_section(!inline_generation, cx)),
                        Section::Decisions => result
                            .and_then(|result| self.overview_decisions(data, result, cx))
                            .map(IntoElement::into_any_element),
                        Section::Actions => {
                            let rows = self.overview_actions(
                                data,
                                !self.stacked && width_for_layout >= window.rem_size() * 42.,
                                cx,
                            );
                            let linked = self.linked_actions(data, cx);
                            (rows.is_some() || linked.is_some()).then(|| {
                                kit::stack()
                                    .w_full()
                                    .min_w_0()
                                    .children(rows)
                                    .children(linked)
                                    .into_any_element()
                            })
                        }
                        Section::Topics => result
                            .and_then(|result| overview::topics(result, cx))
                            .map(IntoElement::into_any_element),
                        Section::Templates => Some(self.templates.clone().into_any_element()),
                        Section::Speakers => Some(
                            kit::stack()
                                .items_stretch()
                                .children(self.overview_review(data, window, cx))
                                .child(self.speakers(data, window, cx))
                                .into_any_element(),
                        ),
                        Section::Timeline => self
                            .overview_timeline(cx)
                            .map(IntoElement::into_any_element),
                        Section::Details => Some(self.meeting_details(data, cx).into_any_element()),
                        Section::Screen => Some(self.screen_items(cx).into_any_element()),
                    };
                    content.unwrap_or_else(|| {
                        text_line(
                            format!("{id}-empty"),
                            Role::Label,
                            match section {
                                Section::Decisions => i18n::t(Key::MeetingAboutNoDecisions, cx),
                                Section::Actions => i18n::t(Key::MeetingAboutNoActions, cx),
                                Section::Topics => i18n::t(Key::MeetingAboutNoTopics, cx),
                                Section::Timeline => i18n::t(Key::MeetingAboutNoMarkers, cx),
                                _ => "",
                            },
                        )
                        .text_role(TextRole::Caption)
                        .into_any_element()
                    })
                });
                let disclosure = kit::section_disclosure(
                    id,
                    label,
                    count,
                    expanded,
                    cx,
                    move |this, window, cx| {
                        this.toggle_about(section, window, cx);
                    },
                )
                .track_focus(&self.about_section_focus[section as usize]);
                let actions = inline_generation.then(|| self.generate.clone().into_any_element());
                kit::collapsible_section(
                    disclosure,
                    actions,
                    content.map(|element| kit::focus_target(element).into_any_element()),
                )
                .id((id, 0usize))
                .when(self.stacked, |section| {
                    kit::as_card(section, cx)
                        .w(gpui::auto())
                        .mx(kit::SPACE_4)
                        .px(kit::SPACE_4)
                        .py(kit::SPACE_2)
                })
                .when(!self.stacked && index > 0, |section| {
                    section
                        .border_t_1()
                        .border_color(cx.theme().border)
                        .pt(kit::SPACE_3)
                })
                .debug_selector(move || id.into())
            });
        // Keep sections as direct scroll children: keyboard navigation
        // reveals them by index. The stacked header stays on the desk.
        div()
            .id(if rail {
                "meeting-rail"
            } else {
                "meeting-about"
            })
            .flex()
            .flex_col()
            .when(!self.stacked, |card| kit::as_card(card, cx))
            .when(!rail, |card| {
                card.on_prepaint(move |bounds, window, cx| {
                    if bounds.size.width != width {
                        let view = view.clone();
                        window.defer(cx, move |window, cx| {
                            let _ = view.update(cx, |this, cx| {
                                if this.about_width != bounds.size.width {
                                    let resized = this.about_width > gpui::Pixels::ZERO;
                                    this.about_width = bounds.size.width;
                                    if resized
                                        && this.stacked
                                        && (this.action_sort_focus.contains_focused(window, cx)
                                            || this.about_section_focus[Section::Actions as usize]
                                                .is_focused(window))
                                    {
                                        this.reveal_about(Section::Actions);
                                    }
                                    this.generate.update(cx, |panel, cx| {
                                        panel.set_options_width(bounds.size.width, cx)
                                    });
                                    cx.notify();
                                }
                            });
                        });
                    }
                })
            })
            .track_focus(if rail {
                &self.rail_focus
            } else {
                &self.about_focus
            })
            .role(Role::Region)
            .aria_label(if rail {
                i18n::t(Key::MeetingRailTitle, cx)
            } else {
                self.about_label(cx)
            })
            .debug_selector(move || {
                if rail {
                    "meeting-rail".into()
                } else {
                    "meeting-about".into()
                }
            })
            .min_w_0()
            .min_h_0()
            .when(rail && !self.stacked, |card| {
                card.flex_none().w(ABOUT_MEASURE).max_w(relative(0.35))
            })
            .when(!rail || self.stacked, |card| card.flex_1())
            .child(
                kit::scroll_y(if rail {
                    "meeting-rail-content"
                } else {
                    "enrichment-content"
                })
                .track_scroll(if rail {
                    &self.rail_scroll
                } else {
                    &self.enrichment_scroll
                })
                .flex()
                .flex_col()
                .min_w_0()
                .gap(kit::SPACE_3)
                .when(!self.stacked, |scroll| scroll.p(kit::SPACE_4))
                .flex_1()
                .min_h_0()
                .when(self.stacked, |card| {
                    card.child(self.page_start(data, window, cx))
                })
                .children(sections),
            )
            // Outside the scrolled content: a layer whose own place is
            // scrolled above the window is measured, and so placed, wrongly.
            .children(
                self.speaker_menu
                    .as_ref()
                    .filter(|_| rail)
                    .map(|open| open.popup.render()),
            )
    }

    fn load_screen_copies(&mut self, cx: &mut Context<Self>) {
        let lib = self.state.read(cx).library().clone();
        let id = self.meeting_id.clone();
        let work =
            cx.background_spawn(async move { lib.write(|tx| visual::screen_copies(tx, &id)) });
        let load = cx.spawn(async move |view, cx| {
            let result = work.await;
            let _ = view.update(cx, |view, cx| {
                if let Some(copies) = &mut view.screen_copies {
                    copies.result = Some(result);
                    cx.notify();
                }
            });
        });
        self.screen_copies = Some(Copies {
            _load: load,
            result: None,
            page: 0,
        });
    }

    fn screen_items(&self, cx: &Context<Self>) -> Div {
        const PER_PAGE: usize = 5;
        let mut rows = kit::stack().w_full().min_w_0();
        let status = |key| {
            text_line("screen-copies-status", Role::Status, i18n::t(key, cx)).whitespace_normal()
        };
        let Some(copies) = &self.screen_copies else {
            return rows;
        };
        let saved = match &copies.result {
            None => return rows.child(status(Key::CommonLoading)),
            Some(Err(_)) => return rows.child(status(Key::ScreenReadFailed)),
            Some(Ok(saved)) => saved,
        };
        if saved.unavailable > 0 {
            rows = rows.child(
                text_line(
                    "screen-copies-missing",
                    Role::Status,
                    i18n::fmt(
                        Key::ScreenMissing,
                        &[("count", &saved.unavailable.to_string())],
                        cx,
                    ),
                )
                .whitespace_normal(),
            );
        } else if saved.items.is_empty() {
            return rows.child(status(Key::ScreenEmpty));
        }
        let pages = saved.items.len().div_ceil(PER_PAGE);
        if pages > 1 {
            let mut controls = div().flex().flex_wrap().gap(kit::SPACE_2).child(text_line(
                "screen-copies-page",
                Role::Status,
                format!("{} / {pages}", copies.page + 1),
            ));
            for (id, label, step) in [
                ("screen-copies-prev", Key::MeetingTranscriptPrevious, -1),
                ("screen-copies-next", Key::MeetingTranscriptNext, 1),
            ] {
                let page = copies.page;
                let target = page.checked_add_signed(step).filter(|n| *n < pages);
                controls = controls.child(
                    button(
                        id,
                        i18n::t(label, cx),
                        target.is_some(),
                        cx,
                        move |this, window, cx| {
                            if let (Some(next), Some(copies)) = (target, &mut this.screen_copies)
                                && copies.page == page
                            {
                                copies.page = next;
                                this.about_section_focus[Section::Screen as usize]
                                    .focus(window, cx);
                                this.reveal_about(Section::Screen);
                                cx.notify();
                            }
                        },
                    )
                    .small(),
                );
            }
            rows = rows.child(controls);
        }
        rows.children(
            saved
                .items
                .iter()
                .enumerate()
                .skip(copies.page * PER_PAGE)
                .take(PER_PAGE)
                .map(|(index, item)| {
                    let label = i18n::t(
                        match item.destination {
                            ScreenDestination::Note => Key::ScreenNote,
                            ScreenDestination::Task => Key::ScreenTask,
                        },
                        cx,
                    );
                    text_line(
                        ("screen-copy", index),
                        Role::Label,
                        format!("{label} · {}", item.text),
                    )
                    .w_full()
                    .whitespace_normal()
                }),
        )
    }

    fn meeting_details(&self, data: &MeetingData, cx: &Context<Self>) -> Div {
        use crate::i18n::{self, Key};
        let locale = i18n::locale(cx);
        let meeting = &data.meeting;
        let mut details = kit::stack().child(kit::fact_row(
            "meeting-source",
            i18n::t_in(locale, Key::MeetingSource),
            match meeting.source {
                broscribe_core::schema::Source::Recording => {
                    i18n::t_in(locale, Key::MeetingRecorded)
                }
                broscribe_core::schema::Source::Import => i18n::t_in(locale, Key::MeetingImported),
            },
            cx,
        ));
        let mut languages = Vec::new();
        for span in &meeting.languages {
            let name = crate::ui::format::language_name_in(locale, &span.lang);
            if !languages.contains(&name) {
                languages.push(name);
            }
        }
        if !languages.is_empty() {
            details = details.child(kit::fact_row(
                "meeting-detail-languages",
                i18n::t_in(locale, Key::MeetingLanguages),
                languages.join(", "),
                cx,
            ));
        }
        if let Some(language) = meeting.language_effective.as_deref() {
            details = details.child(kit::fact_row(
                "meeting-detail-language",
                i18n::t_in(locale, Key::MeetingDetected),
                crate::ui::format::language_name_in(locale, language),
                cx,
            ));
        }
        if let Some(recording) = &meeting.recording {
            let mut files = vec![&recording.path];
            for source in &recording.sources {
                if !files.contains(&&source.path) {
                    files.push(&source.path);
                }
            }
            details = details.children(files.into_iter().enumerate().map(|(index, path)| {
                kit::fact_row_mono(
                    ("meeting-recording-file", index),
                    if index == 0 {
                        i18n::t_in(locale, Key::ImportStorage)
                    } else {
                        i18n::t_in(locale, Key::MeetingRecordingSource)
                    },
                    path.display().to_string(),
                    cx,
                )
            }));
        }
        details.child(kit::focus_target(self.retention_choices(data, cx)))
    }
}
