//! Meeting page composition and review notices.

use gpui::assets::IconName;

use super::*;
use crate::views::speaker_review::{
    SampleButtons, SampleControls, playback_status_line, reference_voice_button,
};

impl MeetingView {
    // ---- rendering ----

    pub(super) fn chip(&self, text: impl Into<SharedString>, cx: &Context<Self>) -> Div {
        crate::ui::kit::badge(crate::ui::kit::BadgeTone::Neutral, text, cx)
    }

    /// "Play {name}'s voice": `person`'s known voice
    /// ([`MeetingData::reference_voices`]), to compare with this meeting's
    /// speaker. `None` when there is no replayable sample of them.
    pub(super) fn reference_voice_button(
        &self,
        id: impl Into<ElementId>,
        data: &MeetingData,
        person: &PersonId,
        name: &str,
        origin: ReferenceVoiceOrigin,
        cx: &Context<Self>,
    ) -> Option<kit::Button> {
        data.reference_voices.get(person)?;
        let key = reference_voice_key(person);
        let target = person.clone();
        Some(reference_voice_button(
            id,
            &key,
            name,
            kit::ActionVariant::Ghost,
            &self.samples,
            cx,
            move |this, _, cx| this.toggle_reference_voice_at(&target, origin, cx),
        ))
    }

    pub(super) fn reference_voice_status<'a>(
        &self,
        id: impl Into<ElementId>,
        origin: ReferenceVoiceOrigin,
        people: impl IntoIterator<Item = &'a PersonId>,
        cx: &Context<Self>,
    ) -> Option<Stateful<Div>> {
        if self.reference_voice_origin != Some(origin) {
            return None;
        }
        let key = self.samples.active()?;
        if !people
            .into_iter()
            .any(|person| reference_voice_key(person) == *key)
        {
            return None;
        }
        self.comparison_status(id, key, cx)
    }

    fn comparison_status(
        &self,
        id: impl Into<ElementId>,
        key: &str,
        cx: &Context<Self>,
    ) -> Option<Stateful<Div>> {
        playback_status_line(id, key, &self.samples, cx)
    }

    /// The names given during the recording that were not applied: each
    /// with who and where, why, Play (that stretch of the recording), Show
    /// in the transcript, and the user's explicit decision: name the lines
    /// it touches as said (a line correction, `set_utterance_people`), or
    /// leave them as transcribed (`dismiss_live_review`, fenced by the item
    /// as shown, no line changed). Either settles it; nothing is applied
    /// without one.
    fn live_review_panel(&self, data: &MeetingData, cx: &Context<Self>) -> Option<Stateful<Div>> {
        if data.live_review.is_empty() {
            return None;
        }
        let playable = matches!(data.audio, AudioSource::Available { .. });
        let mut panel = div()
            .id("live-review")
            .role(Role::List)
            .aria_label("Line names to check")
            .flex()
            .flex_col()
            .gap_2()
            .child(crate::ui::heading(
                "live-review-title",
                "Line names to check",
            ))
            .child(
                text_line(
                    "live-review-caption",
                    Role::Label,
                    "Check these names from the recording and choose how to label each line.",
                )
                .text_role(TextRole::Caption),
            );
        for (ix, item) in data.live_review.iter().enumerate() {
            let name = item
                .person_id
                .as_ref()
                .and_then(|p| data.people.display_name(p));
            let (text, aria) = live_review_text(item, name);
            let decision = item.decision;
            let key = live_review_key(decision);
            let mut actions = div().flex().flex_wrap().gap_2();
            if playable {
                let playing = self.samples.is_playing(&key);
                actions = actions.child(
                    button(
                        ("live-review-play", ix),
                        if playing { "Stop" } else { "Play" },
                        true,
                        cx,
                        move |this, _, cx| this.toggle_live_review_audio(decision, cx),
                    )
                    .track_focus(&self.live_first_focus[&decision])
                    .accessibility_label(if playing {
                        "Stop this stretch of the recording".to_owned()
                    } else {
                        format!(
                            "Play from {} to {} of the recording",
                            spoken_position(item.from_s),
                            spoken_position(item.to_s)
                        )
                    }),
                );
            }
            if !item.lines.is_empty() {
                actions = actions.child(
                    button(
                        ("live-review-show", ix),
                        "Show lines",
                        true,
                        cx,
                        move |this, window, cx| this.show_live_review(decision, window, cx),
                    )
                    .when(!playable, |button| {
                        button.track_focus(&self.live_first_focus[&decision])
                    }),
                );
            }
            if let (false, Some(name)) = (item.lines.is_empty(), name) {
                actions = actions.child(
                    button(
                        ("live-review-apply", ix),
                        format!("Name as {name}"),
                        true,
                        cx,
                        move |this, window, cx| this.apply_live_review(decision, window, cx),
                    )
                    .tooltip(format!(
                        "Attribute the {} it touches to {name}",
                        crate::ui::format::plural(item.lines.len() as u64, "line", "lines")
                    )),
                );
            }
            // Settles the decision without touching any line (also one with
            // no final line to correct).
            actions = actions.child(
                button(
                    ("live-review-keep", ix),
                    "Leave as transcribed",
                    true,
                    cx,
                    move |this, window, cx| this.leave_live_review(decision, window, cx),
                )
                .when(!playable && item.lines.is_empty(), |button| {
                    button.track_focus(&self.live_first_focus[&decision])
                }),
            );
            panel = panel.child(
                div()
                    .id(("live-review-item", ix))
                    .role(Role::ListItem)
                    .track_focus(&self.live_row_focus[&decision].clone().tab_index(-1))
                    .aria_label(text)
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        text_line(("live-review-reason", ix), Role::Note, aria)
                            .text_role(TextRole::Caption),
                    )
                    .child(actions)
                    .children(self.edit_line(
                        &EditTarget::LiveReview(decision),
                        ("live-review-status", ix),
                        cx,
                    )),
            );
        }
        Some(panel)
    }

    fn voice_review_panel(
        &self,
        data: &MeetingData,
        window: &Window,
        cx: &Context<Self>,
    ) -> Option<Stateful<Div>> {
        let mut rows = voice_review_rows(data).peekable();
        rows.peek()?;
        Some(
            div()
                .id("voice-review-section")
                .flex()
                .flex_col()
                .gap_2()
                .child(crate::ui::heading("voice-review-title", "Voices to check"))
                .child(
                    div()
                        .id("voice-review")
                        .role(Role::List)
                        .aria_label("Voices to check")
                        .flex()
                        .flex_col()
                        .gap_2()
                        .children(rows.map(|(row, conflict)| {
                            self.voice_review_card(data, row, conflict, window, cx)
                        })),
                ),
        )
    }

    fn voice_review_card(
        &self,
        data: &MeetingData,
        row: &SpeakerRow,
        conflict: &ops::IdentityConflict,
        window: &Window,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let speaker = row.id;
        let id = speaker.number() as usize;
        let voice = voice_label(speaker);
        let focus = &self.voice_review_focus[&speaker];
        let has_audio = matches!(data.audio, AudioSource::Available { .. });
        let playable = has_audio && !row.samples.is_empty();
        let key = sample_key(speaker);
        let samples = SampleControls {
            key: &key,
            speaker: &voice,
            clips: &row.samples,
            playable,
            tab_stop: true,
            keyboard: None,
        };
        let mut listen = Vec::new();
        if playable {
            let SampleButtons { play, navigation } = samples.sample_buttons(
                &self.sample_cursor,
                &self.samples,
                None,
                cx,
                (
                    move |this: &mut Self, _, cx| this.toggle_sample(speaker, cx),
                    move |this: &mut Self, forward, _, cx| this.step_sample(speaker, forward, cx),
                ),
            );
            listen.push(play.accessibility_label(if self.sample_playing(speaker) {
                format!("Stop: {voice} sample from this meeting")
            } else {
                format!("Play sample: listen to {voice} from this meeting")
            }));
            listen.extend(navigation);
        }
        let names = identity_conflict_names(conflict, &data.people);
        let play_lines = disputed_voice_play_lines(conflict);
        if has_audio {
            let multiple = play_lines.len() > 1;
            for (ix, (segment_id, person_id, span)) in play_lines.iter().enumerate() {
                let segment_id = *segment_id;
                let line_key = voice_review_line_key(speaker, segment_id);
                let active =
                    self.samples.is_playing(&line_key) || self.samples.is_pending(&line_key);
                let time = broscribe_core::render::format_hms(span.start);
                let (label, accessible) = if active {
                    ("Stop".to_owned(), format!("Stop the line at {time}"))
                } else {
                    let label = format!("Play the line at {time}");
                    (label.clone(), label)
                };
                let button_id: ElementId = if ix == 0 {
                    ("voice-review-play-line", id).into()
                } else {
                    format!("voice-review-play-line-{id}-{ix}").into()
                };
                let aria = if multiple {
                    format!(
                        "{accessible}: {}, {voice} from this meeting",
                        names[*person_id]
                    )
                } else {
                    format!("{accessible}: {voice} from this meeting")
                };
                listen.push(
                    button(button_id, label, true, cx, move |this, _, cx| {
                        this.toggle_voice_review_line(speaker, segment_id, cx)
                    })
                    .small()
                    .ghost()
                    .accessibility_label(aria),
                );
            }
        }
        let line = play_lines
            .first()
            .map(|(segment_id, _, span)| (*segment_id, span.start))
            .or_else(|| {
                disputed_voice_lines(conflict)
                    .next()
                    .map(|(segment, span)| (segment, span.start))
            })
            .or_else(|| {
                let line = conflict.lines.first()?;
                Some((line.segment_id, line.start))
            })
            .or_else(|| {
                let segment = row.transcript_segment?;
                let line = data
                    .meeting
                    .segments
                    .iter()
                    .find(|line| line.id == segment)?;
                Some((segment, line.start))
            });
        if let Some((segment, start)) = line {
            listen.push(
                button(
                    ("voice-review-show", id),
                    "Show in transcript",
                    true,
                    cx,
                    move |this, window, cx| this.show_review_segment(segment, window, cx),
                )
                .small()
                .ghost()
                .accessibility_label(format!(
                    "Show in transcript: {voice} at {}",
                    spoken_position(start)
                )),
            );
        }
        let listen = (!listen.is_empty()).then(|| {
            div()
                .flex()
                .flex_wrap()
                .gap_2()
                .items_center()
                .children(listen)
        });
        let origin = ReferenceVoiceOrigin::Card(speaker);
        let (mut compare, mut no_reference) = (Vec::new(), Vec::new());
        for (ix, person) in conflict.people().enumerate() {
            let name = &names[person];
            match self.reference_voice_button(
                ("voice-review-reference", ix),
                data,
                person,
                name,
                origin,
                cx,
            ) {
                Some(play) => compare.push(play),
                None => no_reference.push(
                    text_line(
                        ("voice-review-no-reference", ix),
                        Role::Label,
                        format!("No saved voice of {name} from other meetings."),
                    )
                    .text_role(TextRole::Caption)
                    .text_color(cx.theme().muted_foreground),
                ),
            }
        }
        let compare =
            (!compare.is_empty()).then(|| div().flex().flex_wrap().gap_2().children(compare));
        let mut decisions =
            div()
                .flex()
                .flex_wrap()
                .gap_2()
                .children(conflict.people().enumerate().filter_map(|(ix, person)| {
                    if conflict.rejected && conflict.candidate.as_ref() == Some(person) {
                        return None;
                    }
                    let name = &names[person];
                    let person = person.clone();
                    Some(
                        kit::design_button(
                            ("voice-review-name", ix),
                            format!("Name as {name}"),
                            kit::ActionStyle {
                                size: kit::ActionSize::Small,
                                ..Default::default()
                            },
                            cx,
                            move |this, window, cx| {
                                this.name_voice_review_speaker(speaker, person.clone(), window, cx);
                            },
                        )
                        .accessibility_label(format!("Name as {name}: name {voice} as {name}")),
                    )
                }));
        let anchor = voice_review_naming_id(speaker);
        let trigger = button(
            anchor,
            "Someone else…",
            true,
            cx,
            move |this, window, cx| this.start_voice_review_naming(speaker, window, cx),
        )
        .small()
        .ghost()
        .track_focus(&focus.naming)
        .accessibility_label(format!("Someone else…: name {voice} as someone else"));
        decisions = decisions
            .child(self.speaker_naming_trigger(speaker, Some(anchor.into()), trigger, window, cx))
            .child(
                button(
                    ("voice-review-dismiss", id),
                    "Can't tell",
                    true,
                    cx,
                    move |this, window, cx| this.dismiss_voice_review(speaker, window, cx),
                )
                .small()
                .ghost()
                .accessibility_label(format!(
                    "Can't tell: dismiss {voice} from review without naming it"
                )),
            );
        let message = row.identity_conflict.as_deref().expect("conflict message");
        let playback_status = samples.status(("voice-review-play-status", id), &self.samples, cx);
        let line_status = play_lines.iter().find_map(|(segment_id, _, _)| {
            self.comparison_status(
                ("voice-review-line-status", id),
                &voice_review_line_key(speaker, *segment_id),
                cx,
            )
        });
        let sample_line = samples.line(("voice-review-sample-line", id), &self.sample_cursor, cx);
        div()
            .id(("voice-review-card", id))
            .role(Role::ListItem)
            .aria_label(voice)
            .track_focus(&focus.row.clone().tab_index(-1))
            .flex()
            .flex_col()
            .gap_1()
            .child(text_line(("voice-review-message", id), Role::Note, message).whitespace_normal())
            .children(listen)
            .children(audio_unavailable(&data.audio).map(|text| {
                text_line(("voice-review-no-audio", id), Role::Label, text)
                    .text_role(TextRole::Caption)
                    .text_color(cx.theme().muted_foreground)
            }))
            .children(playback_status)
            .children(line_status)
            .children(sample_line)
            .children(compare)
            .children(no_reference)
            .children(self.reference_voice_status(
                ("voice-review-reference-status", id),
                origin,
                conflict.people(),
                cx,
            ))
            .child(decisions)
            .when(self.voice_review_owns_status(speaker), |card| {
                card.children(self.edit_line(
                    &EditTarget::Speaker(speaker),
                    ("voice-review-status", id),
                    cx,
                ))
            })
    }

    pub(super) fn overview_review(
        &self,
        data: &MeetingData,
        window: &Window,
        cx: &Context<Self>,
    ) -> Option<Stateful<Div>> {
        let notes = banner_notes(&data.meeting, &data.live_review);
        let voices = self.voice_review_panel(data, window, cx);
        let settled_voice = self
            .voice_review_edit
            .filter(|id| !self.voice_review_focus.contains_key(id));
        let settled = self
            .edit_status
            .keys()
            .filter_map(|target| match target {
                EditTarget::LiveReview(decision)
                    if !data
                        .live_review
                        .iter()
                        .any(|item| &item.decision == decision) =>
                {
                    Some((*decision, target))
                }
                _ => None,
            })
            .collect::<BTreeMap<_, _>>();
        if notes.is_empty()
            && data.live_review.is_empty()
            && settled.is_empty()
            && voices.is_none()
            && settled_voice.is_none()
        {
            return None;
        }
        Some(
            div()
                .id("overview-review")
                .flex()
                .flex_col()
                .gap_2()
                .child(
                    crate::ui::heading("meeting-needs-review", "Needs review")
                        .track_focus(&self.review_focus.clone().tab_index(-1)),
                )
                .when(self.new_review_notes > 0, |section| {
                    section.child(kit::status_line(
                        ("overview-new-review-notes", self.review_announcement),
                        StatusKind::Info,
                        crate::ui::format::count(
                            self.new_review_notes as u64,
                            "new review note",
                            "new review notes",
                        ),
                        cx,
                    ))
                })
                .children(notes.into_iter().filter_map(|note| {
                    let index = data
                        .meeting
                        .review_notes
                        .iter()
                        .position(|n| std::ptr::eq(n, note))?;
                    let revision = ops::review_note_revision(note);
                    let target = EditTarget::ReviewNote(revision.clone());
                    Some(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .items_start()
                                    .gap_2()
                                    .child(
                                        div()
                                            .flex()
                                            .flex_1()
                                            .flex_basis(gpui::rems(12.))
                                            .min_w_0()
                                            .items_start()
                                            .gap(kit::SPACE_2)
                                            .child(kit::glyph(
                                                kit::StatusKind::Attention.glyph_path(),
                                                cx.theme().warning,
                                            ))
                                            .child(
                                                text_line(
                                                    ("overview-review-note", index),
                                                    Role::Note,
                                                    note.text.clone(),
                                                )
                                                .min_w_0()
                                                .whitespace_normal(),
                                            ),
                                    )
                                    .child(
                                        button(
                                            ("check-review-note", index),
                                            "Mark as checked",
                                            self.busy.is_none(),
                                            cx,
                                            move |this, window, cx| {
                                                this.check_review_note(
                                                    index + 1,
                                                    revision.clone(),
                                                    window,
                                                    cx,
                                                )
                                            },
                                        )
                                        .ghost()
                                        .small(),
                                    ),
                            )
                            .children(self.edit_line(
                                &target,
                                ("check-review-note-status", index),
                                cx,
                            )),
                    )
                }))
                .children(voices)
                .children(settled_voice.and_then(|speaker| {
                    self.naming_edit_line(EditTarget::Speaker(speaker), "settled-voice-review", cx)
                }))
                .children(
                    self.undo
                        .as_ref()
                        .filter(|undo| settled_voice == Some(undo.speaker))
                        .map(|undo| {
                            button("voice-review-undo", "Undo", true, cx, |this, window, cx| {
                                this.review_focus.focus(window, cx);
                                this.undo_dismiss(window, cx);
                            })
                            .small()
                            .ghost()
                            .accessibility_label(format!(
                                "Undo: return {} to the review queue",
                                undo.label
                            ))
                        }),
                )
                .children(self.live_review_panel(data, cx))
                .children(settled.into_iter().filter_map(|(id, target)| {
                    self.edit_line(target, ("settled-live-review", id), cx)
                })),
        )
    }

    fn voice_notice(&self, data: &MeetingData, window: &Window, cx: &Context<Self>) -> Option<Div> {
        let voices = match &data.voice_review {
            Ok(review) => &review.needs_names,
            Err(cause) => {
                return Some(
                    kit::banner(
                        "meeting-voices-read-failed",
                        StatusKind::Failed,
                        Role::Alert,
                        failure_text("Couldn't check which voices need names.", cause, ""),
                        cx,
                    )
                    .child(
                        button(
                            "meeting-voices-retry",
                            "Try again",
                            true,
                            cx,
                            |this, window, cx| {
                                this.reload(window, cx);
                            },
                        )
                        .small()
                        .track_focus(&self.voices_notice_focus),
                    ),
                );
            }
        };
        let first = *voices.first()?;
        let count = voices.len();
        let anchor = ElementId::from("meeting-name-voices");
        let trigger = button(
            "meeting-name-voices",
            crate::i18n::t_menu_in(
                crate::i18n::Locale::EnUs,
                crate::i18n::MenuKey::MenuMeetingNameVoices,
                false,
            ),
            true,
            cx,
            move |this, window, cx| {
                if count > 1 {
                    let meeting = this.meeting_id.clone();
                    this.state
                        .update(cx, |state, cx| state.open_identify(Some(meeting), cx));
                } else {
                    this.start_naming_at(
                        first,
                        Some((
                            "meeting-name-voices".into(),
                            this.voices_notice_focus.clone(),
                        )),
                        window,
                        cx,
                    );
                }
            },
        )
        .small()
        .track_focus(&self.voices_notice_focus);
        let action = self.speaker_naming_trigger(first, Some(anchor), trigger, window, cx);
        Some(
            kit::banner(
                "meeting-voices-to-name",
                StatusKind::Attention,
                Role::Note,
                if count == 1 {
                    "1 voice needs a name.".to_owned()
                } else {
                    format!("{count} voices need names.")
                },
                cx,
            )
            .child(action),
        )
    }

    fn page_start(&self, data: &MeetingData, window: &Window, cx: &Context<Self>) -> Stateful<Div> {
        div()
            .id("meeting-page-start")
            .track_focus(&self.page_start_focus)
            .flex()
            .flex_col()
            .flex_none()
            .when(self.setup_tips[0] == Some(true), |root| {
                root.child(self.setup_tip(0, cx))
            })
            .when(self.setup_tips[1] == Some(true), |root| {
                root.child(self.setup_tip(1, cx))
            })
            .child(self.header(data, window, cx))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(kit::SPACE_2)
                    .mx(if self.stacked {
                        kit::SPACE_4
                    } else {
                        kit::DESK_PADDING
                    })
                    .children(self.recording_notice(data, cx))
                    .children(self.processing_notice(data, cx))
                    .children(self.voice_notice(data, window, cx))
                    .when(
                        data.speakers
                            .iter()
                            .any(|row| row.identity_conflict.is_some()),
                        |notices| {
                            notices.child(kit::notice_line(
                                "meeting-identity-conflicts",
                                StatusKind::Attention,
                                "Some speaker names conflict.",
                                "Check the affected voices under Who spoke.",
                                Some(
                                    button(
                                        "meeting-show-who-spoke",
                                        "Check voices",
                                        true,
                                        cx,
                                        |this, window, cx| {
                                            this.set_tab(MeetingTab::Speakers, cx);
                                            this.focus_about(
                                                super::about::Section::Speakers,
                                                window,
                                                cx,
                                            );
                                        },
                                    )
                                    .small()
                                    .into_any_element(),
                                ),
                                cx,
                            ))
                        },
                    )
                    .when(data.enrichment_stale, |notices| {
                        notices.child(kit::notice_line(
                            "meeting-ai-stale",
                            StatusKind::Attention,
                            "AI results are out of date.",
                            "",
                            None,
                            cx,
                        ))
                    }),
            )
    }

    fn transcript_start(&self, data: &MeetingData, cx: &Context<Self>) -> Div {
        div()
            .flex()
            .flex_col()
            .flex_none()
            .min_w_0()
            .key_context("MeetingControls")
            .children(self.playback_bar(data, cx))
            .when_some(audio_unavailable(&data.audio), |body, text| {
                body.child(
                    div()
                        .flex()
                        .items_start()
                        .gap(kit::SPACE_2)
                        .px(kit::SPACE_3)
                        .py(kit::SPACE_2)
                        .border_b_1()
                        .border_color(cx.theme().border)
                        .child(
                            crate::ui::icons::icon(IconName::VolumeX)
                                .text_color(cx.theme().muted_foreground),
                        )
                        .child(
                            text_line("transcript-no-audio", Role::Note, text)
                                .min_w_0()
                                .text_role(TextRole::Body)
                                .text_color(cx.theme().muted_foreground),
                        ),
                )
            })
            .child(self.transcript_tools(cx))
            .when_some(self.vector_refresh_failed.clone(), |tools, detail| {
                tools.child(
                    div()
                        .id("transcript-vector-refresh-banner")
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(kit::SPACE_2)
                        .px(kit::SPACE_3)
                        .py(kit::SPACE_1)
                        .child(kit::status_line(
                            "transcript-vector-refresh-status",
                            StatusKind::Failed,
                            format!("Search index refresh wasn't queued: {detail}"),
                            cx,
                        ))
                        .child(
                            button(
                                "retry-vector-refresh",
                                if self.vector_refresh_retrying {
                                    "Retrying…"
                                } else {
                                    "Retry search refresh"
                                },
                                !self.vector_refresh_retrying,
                                cx,
                                |this, window, cx| this.retry_vector_refresh(window, cx),
                            )
                            .ghost()
                            .small(),
                        ),
                )
            })
            .when(
                self.transcript_copy_status == Some(saved_transcript::CopyStatus::Line),
                |tools| {
                    tools.child(kit::status_line(
                        "transcript-copy-status",
                        StatusKind::Done,
                        "Line copied.",
                        cx,
                    ))
                },
            )
            .children(self.empty_transcript(data))
    }

    pub(super) fn stacked_page_start(&self, window: &Window, cx: &Context<Self>) -> AnyElement {
        let Some(data) = &self.data else {
            return div().into_any_element();
        };
        self.page_start(data, window, cx)
            .child(
                kit::desk_card("stacked-transcript-start", cx)
                    .mx(kit::SPACE_4)
                    .mt(kit::SPACE_3)
                    .child(self.transcript_start(data, cx)),
            )
            .into_any_element()
    }

    fn setup_tip(&self, index: usize, cx: &Context<Self>) -> Div {
        use crate::state::{AppEvent, SettingsPage};
        let (id, text, label, page) = if index == 0 {
            (
                "setup-words-tip",
                "Names or terms transcribed wrong? Add them so the speech model listens for them.",
                "Add words…",
                SettingsPage::SpeechAndVoices,
            )
        } else {
            (
                "setup-calendars-tip",
                "Fill participants from your calendar",
                "Connect calendars…",
                SettingsPage::Calendars,
            )
        };
        kit::banner(id, kit::StatusKind::Pending, Role::Note, text, cx).child(
            crate::views::settings::row()
                .child(
                    Button::new((id, 0usize))
                        .label(label)
                        .outline()
                        .tab_stop(true)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.state.update(cx, |_, cx| {
                                cx.emit(if index == 0 {
                                    AppEvent::OpenWordList
                                } else {
                                    AppEvent::OpenSettings(Some(page))
                                })
                            })
                        })),
                )
                .child(
                    Button::new((id, 1usize))
                        .label("Dismiss")
                        .accessibility_label(if index == 0 {
                            "Dismiss word list tip"
                        } else {
                            "Dismiss calendar tip"
                        })
                        .ghost()
                        .tab_stop(true)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.setup_tips[index] = Some(false);
                            cx.notify();
                        })),
                ),
        )
    }
}

impl Render for MeetingView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        // The landmark says which meeting it is (MTG-53).
        let landmark = match &self.data {
            Some(data) if self.embedded => shown_title(&data.meeting),
            Some(data) => format!("Meeting: {}", shown_title(&data.meeting)),
            None => "Untitled meeting".to_owned(),
        };
        let root =
            div()
                .id("meeting-view")
                .role(if self.embedded {
                    Role::Region
                } else {
                    Role::Main
                })
                .track_focus(&self.detail_focus)
                .aria_label(landmark)
                .key_context("MeetingView")
                .on_action(cx.listener(|this, _: &NextMeetingTab, window, cx| {
                    this.cycle_tab(true, window, cx)
                }))
                .on_action(cx.listener(|this, _: &PreviousMeetingTab, window, cx| {
                    this.cycle_tab(false, window, cx)
                }))
                .on_action(
                    cx.listener(|this, _: &gpui::component::input::Undo, window, cx| {
                        this.replay_edit(false, window, cx);
                    }),
                )
                .on_action(
                    cx.listener(|this, _: &gpui::component::input::Redo, window, cx| {
                        this.replay_edit(true, window, cx);
                    }),
                )
                .on_action(cx.listener(
                    |this, _: &crate::menu::ToggleMeetingPlaybackShortcut, window, cx| {
                        this.toggle_playback(window, cx);
                    },
                ))
                .on_action(cx.listener(
                    |this, _: &crate::menu::BackFifteenSecondsShortcut, window, cx| {
                        this.seek_relative(-15., window, cx);
                    },
                ))
                .on_action(cx.listener(
                    |this, _: &crate::menu::ForwardFifteenSecondsShortcut, window, cx| {
                        this.seek_relative(15., window, cx);
                    },
                ))
                .capture_action(cx.listener(
                    |this, _: &crate::ui::keymap::CancelTransient, window, cx| {
                        this.cancel_transient(window, cx);
                    },
                ))
                .capture_action(cx.listener(
                    |this, _: &gpui::component::input::Escape, window, cx| {
                        this.cancel_transient(window, cx);
                    },
                ))
                .on_action(
                    cx.listener(|this, _: &gpui::base::actions::Cancel, window, cx| {
                        this.cancel_transient(window, cx);
                    }),
                )
                .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                    if event.keystroke.key == "escape" && !event.keystroke.modifiers.modified() {
                        this.cancel_transient(window, cx);
                    }
                }))
                .flex()
                .flex_col()
                .flex_1()
                .size_full()
                .bg(theme.background)
                .text_color(theme.foreground);
        self.prepare_render(window, cx);
        let theme = cx.theme();
        let Some(data) = self.data.as_ref() else {
            return root.child(self.load_status(cx));
        };
        if self.stacked {
            return root.child(self.transcript(cx));
        }
        root.child(self.page_start(data, window, cx)).child(
            div()
                .id("meeting-card")
                .debug_selector(|| "meeting-card".into())
                .flex()
                .flex_1()
                .min_h_0()
                .gap(kit::SPACE_3)
                .px(kit::DESK_PADDING)
                .pt(kit::SPACE_2)
                .pb(kit::SPACE_3)
                .child(self.about_card(window, cx))
                .child(
                    kit::desk_card("meeting-transcript-card", cx)
                        .role(Role::Region)
                        .aria_label("Transcript")
                        .debug_selector(|| "meeting-transcript-card".into())
                        .min_w_0()
                        .min_h_0()
                        .flex_1()
                        .child(self.transcript_start(data, cx))
                        .child(self.transcript(cx))
                        .when(!data.lines.is_empty(), |card| {
                            let menu = if NativePlatform::host_platform() == broscribe_platform::HostPlatform::MacOs {
                                "Control-click"
                            } else {
                                "Shift+F10"
                            };
                            let edits = if data.meeting.import_kind.is_meeting() {
                                "N names · E edits · S splits"
                            } else {
                                "E edits"
                            };
                            let hint = if matches!(self.playable(), Playable::Nothing) {
                                format!("↑↓ move · {edits} · {menu} opens the line menu")
                            } else {
                                format!("Click a line to play it · ↑↓ move · Enter plays · {edits} · {menu} opens the line menu")
                            };
                            card.child(
                                text_line("transcript-navigation-hint", Role::Note, hint)
                                    .border_t_1()
                                    .border_color(theme.border)
                                    .px(kit::SPACE_3)
                                    .py(kit::SPACE_1)
                                    .text_role(TextRole::Caption)
                                    .text_color(theme.muted_foreground),
                            )
                        }),
                ),
        )
    }
}

/// Why this meeting's recording can't play, in words; `None` when it can.
fn audio_unavailable(audio: &AudioSource) -> Option<&'static str> {
    match audio {
        AudioSource::NoRecording => Some("No recording to play."),
        AudioSource::Deleted => Some("The recording was deleted."),
        AudioSource::Missing { .. } => Some("The recording is missing."),
        AudioSource::Available { .. } => None,
    }
}
