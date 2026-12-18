//! The saved meeting's About sections and their disclosure state.

use super::*;
use crate::i18n::PluralKey;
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
}

impl Section {
    const ALL: [Self; 8] = [
        Self::Summary,
        Self::Decisions,
        Self::Actions,
        Self::Topics,
        Self::Templates,
        Self::Speakers,
        Self::Timeline,
        Self::Details,
    ];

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

const ABOUT_MEASURE: Rems = rems(26.);

impl Expansion {
    fn is_open(&self, section: Section, has_summary: bool) -> bool {
        self.0[section as usize].unwrap_or(match section {
            Section::Summary | Section::Speakers => true,
            Section::Decisions | Section::Actions => has_summary,
            Section::Timeline => !has_summary,
            Section::Topics | Section::Templates | Section::Details => false,
        })
    }

    pub(super) fn open(&mut self, section: Section) {
        self.0[section as usize] = Some(true);
    }
}

impl MeetingView {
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

    pub(super) fn sync_about_visibility(&self, cx: &mut Context<Self>) {
        let Some(data) = &self.data else { return };
        let has_summary = data.meeting.enrichment.is_some();
        let summary = self.about_expansion.is_open(Section::Summary, has_summary);
        self.generate.update(cx, |panel, cx| {
            panel.set_visible(summary, cx);
            if summary {
                panel.ensure_loaded(cx);
            }
        });
        let templates = self
            .about_expansion
            .is_open(Section::Templates, has_summary);
        self.templates
            .update(cx, |panel, cx| panel.set_visible(templates, cx));
    }

    fn toggle_about(&mut self, section: Section, window: &mut Window, cx: &mut Context<Self>) {
        let has_summary = self
            .data
            .as_ref()
            .is_some_and(|data| data.meeting.enrichment.is_some());
        let expanded = self.about_expansion.is_open(section, has_summary);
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

    pub(super) fn focus_about(
        &mut self,
        section: Section,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.about_section_focus[section as usize].focus(window, cx);
        self.reveal_about(section);
        cx.notify();
    }

    pub(super) fn reveal_about(&mut self, section: Section) {
        if self.stacked {
            self.narrow_section_target = Some(section);
            self.place_transcript().scroll_to(gpui::ListOffset {
                item_ix: self.transcript_item(self.transcript_entries.len()),
                offset_in_item: gpui::Pixels::ZERO,
            });
        } else {
            self.enrichment_scroll
                .scroll_to_top_of_item(section as usize);
        }
    }

    pub(super) fn about_card(&self, window: &Window, cx: &Context<Self>) -> Stateful<Div> {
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
        let sections = Section::ALL.into_iter().map(|section| {
            let (id, key) = section.labels();
            let title = i18n::t(key, cx);
            let label: SharedString = if section == Section::Timeline && !self.timeline.is_empty() {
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
            let expanded = self.about_expansion.is_open(section, has_summary);
            let inline_generation =
                section == Section::Summary && has_summary && expanded && !self.stacked;
            let count = match section {
                Section::Decisions => result.map(|result| result.decisions.len()),
                Section::Actions => result.map(|result| result.actions.len()),
                Section::Topics => result.map(|result| result.topics.len()),
                _ => None,
            }
            .filter(|count| *count > 0);
            let content = expanded.then(|| {
                let content = match section {
                    Section::Summary => Some(self.summary_section(!inline_generation, cx)),
                    Section::Decisions => result
                        .and_then(|result| self.overview_decisions(data, result, cx))
                        .map(IntoElement::into_any_element),
                    Section::Actions => self
                        .overview_actions(data, width_for_layout >= window.rem_size() * 42., cx)
                        .map(IntoElement::into_any_element),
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
            let disclosure =
                kit::section_disclosure(id, label, count, expanded, cx, move |this, window, cx| {
                    this.toggle_about(section, window, cx);
                })
                .track_focus(&self.about_section_focus[section as usize]);
            let target = self.narrow_section_target == Some(section);
            let entity = cx.weak_entity();
            let actions = inline_generation.then(|| self.generate.clone().into_any_element());
            kit::collapsible_section(
                disclosure,
                actions,
                content.map(|element| kit::focus_target(element).into_any_element()),
            )
            .id((id, 0usize))
            .when(!matches!(section, Section::Summary), |section| {
                section
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .pt(kit::SPACE_3)
            })
            .debug_selector(move || id.into())
            .when(target, |element| {
                element.on_prepaint(move |bounds, window, cx| {
                    let entity = entity.clone();
                    window.defer(cx, move |_, cx| {
                        let _ = entity.update(cx, |this, cx| {
                            if this.narrow_section_target == Some(section) {
                                this.narrow_section_target = None;
                                this.place_transcript().scroll_by(
                                    bounds.top() - this.transcript_list.viewport_bounds().top(),
                                );
                                cx.notify();
                            }
                        });
                    });
                })
            })
        });
        kit::desk_card("meeting-about", cx)
            .on_prepaint(move |bounds, window, cx| {
                if bounds.size.width != width {
                    let view = view.clone();
                    window.defer(cx, move |_, cx| {
                        let _ = view.update(cx, |this, cx| {
                            if this.about_width != bounds.size.width {
                                this.about_width = bounds.size.width;
                                this.generate.update(cx, |panel, cx| {
                                    panel.set_options_width(bounds.size.width, cx)
                                });
                                cx.notify();
                            }
                        });
                    });
                }
            })
            .track_focus(&self.about_focus)
            .when(self.stacked, |card| card.w_full())
            .role(Role::Region)
            .aria_label(self.about_label(cx))
            .debug_selector(|| "meeting-about".into())
            .min_w_0()
            .when(!self.stacked, |card| {
                let card = card.min_h_0().flex_none();
                if window.viewport_size().width >= window.rem_size() * 120. {
                    // A very wide window still has room for the sortable action table.
                    card.w(relative(0.41)).max_w(rems(44.))
                } else {
                    card.w(ABOUT_MEASURE).max_w(relative(0.42))
                }
            })
            .child(if self.stacked {
                // Stacked, the card is an item of the transcript list, which
                // scrolls it; a section opened from the header owns the scroll.
                let content = div()
                    .id("enrichment-content")
                    .flex()
                    .flex_col()
                    .min_w_0()
                    .gap(kit::SPACE_3)
                    .p(kit::SPACE_4)
                    .children(sections);
                kit::focus_list_item("meeting-about-focus-item", &self.transcript_list, content)
                    .suspend_reveal(self.narrow_section_target.is_some())
                    .into_any_element()
            } else {
                kit::scroll_y("enrichment-content")
                    .track_scroll(&self.enrichment_scroll)
                    .flex()
                    .flex_col()
                    .min_w_0()
                    .gap(kit::SPACE_3)
                    .p(kit::SPACE_4)
                    .flex_1()
                    .min_h_0()
                    .children(sections)
                    .into_any_element()
            })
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
