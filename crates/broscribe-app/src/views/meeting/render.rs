//! Meeting page composition and review notices.

use gpui::assets::IconName;

use super::*;
use crate::views::speaker_review::{
    SampleButtons, SampleControls, playback_status_line, reference_voice_button,
};
use gpui::base::ElementExt as _;

impl MeetingView {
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
            .aria_label(i18n::t(Key::MeetingLiveHeading, cx))
            .flex()
            .flex_col()
            .gap_2()
            .child(crate::ui::heading(
                "live-review-title",
                i18n::t(Key::MeetingLiveHeading, cx),
            ))
            .child(
                text_line(
                    "live-review-caption",
                    Role::Label,
                    i18n::t(Key::MeetingLiveHelp, cx),
                )
                .text_role(TextRole::Caption),
            );
        for (ix, item) in data.live_review.iter().enumerate() {
            let name = item
                .person_id
                .as_ref()
                .and_then(|p| person_name_in(i18n::locale(cx), &data.people, p));
            let (text, aria) = live_review_text_in(item, name, i18n::locale(cx));
            let decision = item.decision;
            let key = live_review_key(decision);
            let mut actions = div().flex().flex_wrap().gap_2();
            if playable {
                let playing = self.samples.is_playing(&key) || self.samples.is_pending(&key);
                actions = actions.child(
                    button(
                        ("live-review-play", ix),
                        i18n::t(
                            if playing {
                                Key::ReviewStop
                            } else {
                                Key::PeopleSectionPlay
                            },
                            cx,
                        ),
                        true,
                        cx,
                        move |this, _, cx| this.toggle_live_review_audio(decision, cx),
                    )
                    .track_focus(&self.live_first_focus[&decision])
                    .accessibility_label(if playing {
                        i18n::t(Key::MeetingLiveStop, cx).to_owned()
                    } else {
                        i18n::fmt(
                            Key::MeetingLivePlay,
                            &[
                                ("start", &spoken_position_in(i18n::locale(cx), item.from_s)),
                                ("end", &spoken_position_in(i18n::locale(cx), item.to_s)),
                            ],
                            cx,
                        )
                    }),
                );
            }
            if !item.lines.is_empty() {
                actions = actions.child(
                    button(
                        ("live-review-show", ix),
                        i18n::t(Key::MeetingLiveShow, cx),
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
                        i18n::fmt(Key::MeetingVoiceNameAs, &[("name", name)], cx),
                        true,
                        cx,
                        move |this, window, cx| this.apply_live_review(decision, window, cx),
                    )
                    .tooltip(i18n::fmt_plural(
                        i18n::PluralKey::MeetingLiveApply,
                        item.lines.len() as u64,
                        &[("name", name)],
                        cx,
                    )),
                );
            }
            // Settles the decision without touching any line (also one with
            // no final line to correct).
            actions = actions.child(
                button(
                    ("live-review-keep", ix),
                    i18n::t(Key::MeetingLineLeave, cx),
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
                .child(crate::ui::heading(
                    "voice-review-title",
                    i18n::t(Key::MeetingVoiceCheck, cx),
                ))
                .child(
                    div()
                        .id("voice-review")
                        .role(Role::List)
                        .aria_label(i18n::t(Key::MeetingVoiceCheck, cx))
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
        let voice = voice_label_in(i18n::locale(cx), speaker);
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
                i18n::fmt(Key::MeetingVoiceStop, &[("voice", &voice)], cx)
            } else {
                i18n::fmt(Key::MeetingVoicePlay, &[("voice", &voice)], cx)
            }));
            listen.extend(navigation);
        }
        let names = identity_conflict_names(i18n::locale(cx), conflict, &data.people);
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
                    (
                        i18n::t(Key::ReviewStop, cx).to_owned(),
                        i18n::fmt(Key::MeetingVoiceStopLine, &[("time", &time)], cx),
                    )
                } else {
                    let label = i18n::fmt(Key::MeetingVoicePlayLine, &[("time", &time)], cx);
                    (label.clone(), label)
                };
                let button_id: ElementId = if ix == 0 {
                    ("voice-review-play-line", id).into()
                } else {
                    format!("voice-review-play-line-{id}-{ix}").into()
                };
                let aria = if multiple {
                    i18n::fmt(
                        Key::MeetingVoiceHearNamed,
                        &[
                            ("action", &accessible),
                            ("voice", &voice),
                            ("name", &names[*person_id]),
                        ],
                        cx,
                    )
                } else {
                    i18n::fmt(
                        Key::MeetingVoiceHear,
                        &[("action", &accessible), ("voice", &voice)],
                        cx,
                    )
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
                    i18n::t(Key::MeetingVoiceShowTranscript, cx),
                    true,
                    cx,
                    move |this, window, cx| this.show_review_segment(segment, window, cx),
                )
                .small()
                .ghost()
                .accessibility_label(i18n::fmt(
                    Key::MeetingVoiceShow,
                    &[
                        ("voice", &voice),
                        ("time", &spoken_position_in(i18n::locale(cx), start)),
                    ],
                    cx,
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
                        i18n::fmt(Key::MeetingVoiceNoReference, &[("name", name)], cx),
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
                            i18n::fmt(Key::MeetingVoiceNameAs, &[("name", name)], cx),
                            kit::ActionStyle {
                                size: kit::ActionSize::Small,
                                ..Default::default()
                            },
                            cx,
                            move |this, window, cx| {
                                this.name_voice_review_speaker(speaker, person.clone(), window, cx);
                            },
                        )
                        .accessibility_label(i18n::fmt(
                            Key::MeetingVoiceNameAsHelp,
                            &[("name", name), ("voice", &voice)],
                            cx,
                        )),
                    )
                }));
        let anchor = voice_review_naming_id(speaker);
        let trigger = button(
            anchor,
            i18n::t(Key::MeetingVoiceSomeoneElse, cx),
            true,
            cx,
            move |this, window, cx| this.start_voice_review_naming(speaker, window, cx),
        )
        .small()
        .ghost()
        .track_focus(&focus.naming)
        .accessibility_label(i18n::fmt(
            Key::MeetingVoiceSomeoneElseHelp,
            &[("voice", &voice)],
            cx,
        ));
        decisions = decisions
            .child(self.speaker_naming_trigger(speaker, Some(anchor.into()), trigger, window, cx))
            .child(
                button(
                    ("voice-review-dismiss", id),
                    i18n::t(Key::ReviewCantTell, cx),
                    true,
                    cx,
                    move |this, window, cx| this.dismiss_voice_review(speaker, window, cx),
                )
                .small()
                .ghost()
                .accessibility_label(i18n::fmt(
                    Key::MeetingVoiceDismiss,
                    &[("voice", &voice)],
                    cx,
                )),
            );
        let message =
            crate::views::review::conflict_message(speaker, conflict, |id| names[id].clone(), cx);
        let playback_status = samples.status(("voice-review-play-status", id), &self.samples, cx);
        let line_status = play_lines.iter().find_map(|(segment_id, _, _)| {
            playback_status_line(
                ("voice-review-line-status", id),
                &voice_review_line_key(speaker, *segment_id),
                &self.samples,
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
            .children(audio_unavailable(&data.audio, cx).map(|text| {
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
                    crate::ui::heading(
                        "meeting-needs-review",
                        i18n::t(Key::MeetingReviewHeading, cx),
                    )
                    .track_focus(&self.review_focus.clone().tab_index(-1)),
                )
                .when(self.new_review_notes > 0, |section| {
                    section.child(kit::status_line(
                        ("overview-new-review-notes", self.review_announcement),
                        StatusKind::Info,
                        i18n::plural(
                            i18n::PluralKey::MeetingReviewNewNotes,
                            self.new_review_notes as u64,
                            cx,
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
                                            i18n::t(Key::MeetingReviewCheck, cx),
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
                            button(
                                "voice-review-undo",
                                i18n::t(Key::MenuEditUndo, cx),
                                true,
                                cx,
                                |this, window, cx| {
                                    this.review_focus.focus(window, cx);
                                    this.undo_dismiss(window, cx);
                                },
                            )
                            .small()
                            .ghost()
                            .accessibility_label(i18n::fmt(
                                Key::ReviewUndoReturn,
                                &[("voice", &self.speaker_label(undo.speaker, cx))],
                                cx,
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
                        failure_text(
                            i18n::t(Key::MeetingFailureCheckVoices, cx),
                            &core_user_text_in(i18n::locale(cx), cause),
                            "",
                        ),
                        cx,
                    )
                    .child(
                        button(
                            "meeting-voices-retry",
                            i18n::t(Key::CommonTryAgain, cx),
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
            i18n::t_menu(i18n::MenuKey::MenuMeetingNameVoices, false, cx),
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
                i18n::plural(
                    i18n::PluralKey::LibraryListSpeakersToCheck,
                    count as u64,
                    cx,
                ),
                cx,
            )
            .child(action),
        )
    }

    pub(super) fn page_start(
        &self,
        data: &MeetingData,
        window: &Window,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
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
                    .when(voice_review_rows(data).next().is_some(), |notices| {
                        notices.child(kit::notice_line(
                            "meeting-identity-conflicts",
                            StatusKind::Attention,
                            i18n::t(Key::MeetingIdentityConflict, cx),
                            i18n::t(Key::MeetingIdentityConflictHelp, cx),
                            Some(
                                button(
                                    "meeting-show-who-spoke",
                                    i18n::t(Key::MeetingIdentityCheck, cx),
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
                    })
                    .when(data.enrichment_stale, |notices| {
                        notices.child(kit::notice_line(
                            "meeting-ai-stale",
                            StatusKind::Attention,
                            i18n::t(Key::MeetingAiStale, cx),
                            "",
                            None,
                            cx,
                        ))
                    }),
            )
            .child(self.document_tabs(cx))
    }

    fn transcript_hint(&self, data: &MeetingData, cx: &Context<Self>) -> Div {
        let (id, text) = if self.translation.active()
            && let Some(saved) = data.meeting.translations.get(self.translation.language())
        {
            let provider = saved.model.as_ref().map_or_else(
                || saved.provider.clone(),
                |model| format!("{} · {model}", saved.provider),
            );
            (
                "translation-credit",
                i18n::fmt(
                    Key::MeetingTranslationCredit,
                    &[("provider", &provider)],
                    cx,
                ),
            )
        } else {
            let menu = if NativePlatform::host_platform() == broscribe_platform::HostPlatform::MacOs
            {
                i18n::t(Key::MeetingLineControlClick, cx)
            } else {
                i18n::t(Key::MeetingLineMenuShortcut, cx)
            };
            let edits = if data.meeting.import_kind.is_meeting() {
                i18n::t(Key::MeetingLineEditKeys, cx)
            } else {
                i18n::t(Key::MeetingLineEditKey, cx)
            };
            (
                "transcript-navigation-hint",
                i18n::fmt(
                    if matches!(self.playable(), Playable::Nothing) {
                        Key::MeetingLineNavigation
                    } else {
                        Key::MeetingLineNavigationAudio
                    },
                    &[("edits", edits), ("menu", menu)],
                    cx,
                ),
            )
        };
        div()
            .flex()
            .items_center()
            .min_w_0()
            .flex_none()
            .child(
                text_line(id, Role::Note, text.clone())
                    .debug_selector(move || id.into())
                    .flex_1()
                    .min_w_0()
                    .px(kit::SPACE_3)
                    .py(kit::SPACE_1)
                    .text_role(TextRole::Caption)
                    .text_color(cx.theme().muted_foreground)
                    .truncate()
                    .tooltip(kit::title_tooltip(text)),
            )
            .when(
                !data.meeting.translations.is_empty()
                    && data.meeting.processing.status == ProcessingStatus::Done,
                |row| row.pr(kit::SPACE_3).child(self.comparison_button(cx)),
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
            .when_some(audio_unavailable(&data.audio, cx), |body, text| {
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
            .when(!data.lines.is_empty(), |row| {
                row.child(self.transcript_hint(data, cx))
            })
            .children(self.translation_status(cx))
            .children(self.line_draft_rows(cx))
            .children(self.edit_line(&EditTarget::Merge, "meeting-merge-status", cx))
            .when(!self.stacked, |body| body.children(self.spelling_panel(cx)))
            .children(self.replace_status(cx))
            .children(self.line_clip_panel(cx))
            .when_some(self.vector_refresh_failed.as_ref(), |tools, error| {
                let detail = error.message_in(i18n::locale(cx), None);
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
                            i18n::fmt(Key::MeetingFailureRefreshRetry, &[("detail", &detail)], cx),
                            cx,
                        ))
                        .child(
                            button(
                                "retry-vector-refresh",
                                if self.vector_refresh_retrying {
                                    i18n::t(Key::RecordSavingRetryingEllipsis, cx)
                                } else {
                                    i18n::t(Key::MeetingLineRetryRefresh, cx)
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
            .when_some(
                match self.transcript_copy_status {
                    Some(saved_transcript::CopyStatus::Line) => Some(Key::MeetingLineCopied),
                    Some(saved_transcript::CopyStatus::Visible) => {
                        Some(Key::MeetingTranscriptVisibleCopied)
                    }
                    _ => None,
                },
                |tools, key| {
                    tools.child(kit::status_line(
                        "transcript-copy-status",
                        StatusKind::Done,
                        i18n::t(key, cx),
                        cx,
                    ))
                },
            )
            .children(self.empty_transcript(data, cx))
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
        let (id, text, label, dismiss, open) = if index == 0 {
            (
                "setup-words-tip",
                Key::MeetingTipWords,
                Key::SetupFrameOpenWords,
                Key::MeetingTipDismissWords,
                AppEvent::OpenWordList,
            )
        } else {
            (
                "setup-calendars-tip",
                Key::MeetingTipCalendar,
                Key::MeetingTipConnect,
                Key::MeetingTipDismissCalendar,
                AppEvent::OpenSettings(Some(SettingsPage::Calendars)),
            )
        };
        kit::banner(
            id,
            kit::StatusKind::Pending,
            Role::Note,
            i18n::t(text, cx),
            cx,
        )
        .child(
            crate::views::settings::row()
                .max_w_full()
                .child(
                    Button::new((id, 0usize))
                        .label(i18n::t(label, cx))
                        .outline()
                        .tab_stop(true)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.state.update(cx, |_, cx| cx.emit(open.clone()))
                        })),
                )
                .child(
                    Button::new((id, 1usize))
                        .label(i18n::t(Key::CommonDismiss, cx))
                        .accessibility_label(i18n::t(dismiss, cx))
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
        let title = self.window_title(cx);
        let landmark = if self.embedded || self.data.is_none() {
            title
        } else {
            i18n::fmt(Key::MeetingIdentityLandmark, &[("title", &title)], cx)
        };
        let root =
            div()
                .id("meeting-view")
                .on_prepaint({
                    let size = self.content_size;
                    let view = cx.weak_entity();
                    move |bounds, window, cx| {
                        if Some(bounds.size) != size {
                            window.defer(cx, move |_, cx| {
                                let _ = view.update(cx, |this, cx| {
                                    if this.content_size != Some(bounds.size) {
                                        this.content_size = Some(bounds.size);
                                        cx.notify();
                                    }
                                });
                            });
                        }
                    }
                })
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
        let Some(data) = self.data.as_ref() else {
            let root = root
                .child(self.load_status(cx))
                .children(self.line_draft_rows(cx));
            return if self.notes.dirty(cx) {
                root.child(self.notes_card(cx))
            } else if matches!(
                self.edit_status.get(&EditTarget::Notes),
                Some(Notice::Attention(Key::MeetingNotesInterrupted))
            ) {
                root.children(self.edit_line(&EditTarget::Notes, "meeting-notes-status", cx))
            } else {
                root
            };
        };
        let rail_only = self.stacked && self.tab == MeetingTab::Speakers;
        if self.stacked && !rail_only && self.primary_tab == MeetingTab::Transcript {
            // Keep selection controls visible as the transcript scrolls to the match.
            return root
                .children(self.spelling_panel(cx))
                .child(self.transcript(cx));
        }
        if self.stacked && !rail_only && self.primary_tab == MeetingTab::Notes {
            return root.child(
                kit::scroll_y("notes-scroll")
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .gap(kit::SPACE_2)
                    .child(self.page_start(data, window, cx))
                    .child(self.notes_card(cx)),
            );
        }
        if self.stacked && (rail_only || self.primary_tab == MeetingTab::Overview) {
            return root.child(self.section_card(rail_only, window, cx));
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
                .when(
                    window.viewport_size().height >= window.rem_size() * 35.,
                    |row| row.pt(kit::SPACE_2).pb(kit::SPACE_3),
                )
                .when(self.primary_tab == MeetingTab::Overview, |row| {
                    row.child(self.about_card(window, cx))
                })
                .when(self.primary_tab == MeetingTab::Notes, |row| {
                    row.child(self.notes_card(cx))
                })
                .when(self.primary_tab == MeetingTab::Transcript, |row| {
                    row.child(
                        kit::desk_card("meeting-transcript-card", cx)
                            .role(Role::Region)
                            .aria_label(i18n::t(Key::ShortcutsGroupTranscript, cx))
                            .debug_selector(|| "meeting-transcript-card".into())
                            .min_w_0()
                            .min_h_0()
                            .flex_1()
                            .child(self.transcript_start(data, cx))
                            .child(self.transcript(cx)),
                    )
                })
                .child(self.section_card(true, window, cx)),
        )
    }
}

/// Why this meeting's recording can't play, in words; `None` when it can.
fn audio_unavailable(audio: &AudioSource, cx: &App) -> Option<&'static str> {
    match audio {
        AudioSource::NoRecording => Some(i18n::t(Key::MeetingVoiceNoAudio, cx)),
        AudioSource::Deleted => Some(i18n::t(Key::PeopleStateRecordingDeleted, cx)),
        AudioSource::Missing { .. } => Some(i18n::t(Key::MeetingVoiceAudioMissing, cx)),
        AudioSource::Available { .. } => None,
    }
}
