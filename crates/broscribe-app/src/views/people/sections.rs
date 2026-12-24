use super::*;
use crate::i18n::{self, Key, PluralKey};
use crate::ui::format;
use crate::ui::kit::{InSet as _, SetSize as _};
use gpui::{Div, Stateful};

pub(super) fn voice_label(id: broscribe_core::SpeakerId, cx: &App) -> String {
    format::voice_label_in(i18n::locale(cx), id)
}

fn sample_kind(kind: VoiceprintKind, cx: &App) -> &'static str {
    let key = match kind {
        VoiceprintKind::Enrollment => Key::PeopleSectionEnrollment,
        VoiceprintKind::Confirmation => Key::PeopleSectionConfirmation,
        VoiceprintKind::LiveConfirmation => Key::PeopleSectionLive,
        VoiceprintKind::Hint => Key::PeopleSectionImport,
        VoiceprintKind::Auto => Key::PeopleSectionAuto,
        VoiceprintKind::Captions => Key::PeopleSectionCaptions,
        VoiceprintKind::UiActivity => Key::PeopleSectionMeetingApp,
    };
    i18n::t(key, cx)
}

fn similarity_reason(below: usize, total: usize, cx: &App) -> String {
    let below = format::integer_in(i18n::locale(cx), below);
    i18n::fmt_plural(
        PluralKey::PeopleSectionSimilarity,
        total as u64,
        &[("below", &below)],
        cx,
    )
}

pub(super) fn is_unchecked(voice: &ops::SavedVoice) -> bool {
    voice.doubt == ops::SavedVoiceDoubt::Unchecked
}

/// Whether the user still has to decide on it.
pub(super) fn is_open(voice: &ops::SavedVoice) -> bool {
    !voice.kept && !is_unchecked(voice)
}

/// The outcome of a check of saved voices, for the list or one person.
pub(super) fn voices_checked(result: &Result<ops::SavedVoices>, cx: &App) -> (StatusKind, String) {
    match result {
        Ok(found) => {
            let open = found.samples.iter().filter(|s| is_open(s)).count();
            let unchecked = found.samples.iter().filter(|s| is_unchecked(s)).count();
            let words = |key, n: usize| i18n::plural(key, n as u64, cx);
            let mut all = vec![words(PluralKey::PeopleStateVoicesChecked, found.checked)];
            if found.checked > 0 {
                all.push(words(PluralKey::PeopleStateVoicesOpen, open));
            }
            if unchecked > 0 {
                all.push(words(PluralKey::PeopleStateVoicesUnchecked, unchecked));
            }
            let (meetings, profiles) = (found.unreadable_meetings, found.unreadable_profiles);
            for (key, n) in [
                (PluralKey::PeopleSectionSkippedMeetings, meetings),
                (PluralKey::PeopleSectionSkippedProfiles, profiles),
            ] {
                if n > 0 {
                    all.push(crate::jobs::sentence(&words(key, n)));
                }
            }
            // One of unknown origin is nothing to act on.
            let kind = match open + meetings + profiles {
                0 => StatusKind::Done,
                _ => StatusKind::Attention,
            };
            (kind, all.join(" "))
        }
        Err(error) => {
            let key = Key::PeopleStateCheckVoicesFailed;
            (StatusKind::Failed, people_failure(key, error, cx))
        }
    }
}

/// Why a saved sample needs a listen, or that it could not be checked.
fn doubt_reason(voice: &ops::SavedVoice, spoken: bool, cx: &App) -> String {
    let Some([from, to]) = voice.stretch else {
        return i18n::t(Key::PeopleSectionUncheckedReason, cx).into();
    };
    let at = |seconds| match spoken {
        true => format::spoken_position_in(i18n::locale(cx), seconds),
        false => format::format_clock(seconds),
    };
    let key = match voice.doubt {
        ops::SavedVoiceDoubt::OtherVoice => Key::PeopleSectionOtherVoice,
        _ => Key::PeopleSectionPause,
    };
    i18n::fmt(key, &[("from", &at(from)), ("to", &at(to.ceil()))], cx)
}

impl PeopleView {
    pub(super) fn person_voice(
        &self,
        detail: &PersonDetail,
        name: &str,
        cx: &Context<Self>,
    ) -> Div {
        let empty = detail.samples.is_empty();
        let outlier_count = detail
            .samples
            .iter()
            .filter(|sample| sample.outlier.is_some())
            .count();
        // Show flagged samples first, preserving the existing order within each group.
        let ordered_samples = detail
            .samples
            .iter()
            .filter(|sample| sample.outlier.is_some())
            .chain(
                detail
                    .samples
                    .iter()
                    .filter(|sample| sample.outlier.is_none()),
            );
        // The check of saved voices ends after the rows are shown: a sample to
        // listen to joins them at the end, so that none moves under the focus.
        let mut rows: Vec<_> = ordered_samples.enumerate().collect();
        let always = |ix: usize, sample: &VoiceSample| {
            ix < PERSON_SAMPLES_SHOWN || detail.doubt(&sample.id).is_some_and(is_open)
        };
        let some_hide = rows.iter().any(|(ix, sample)| !always(*ix, sample));
        rows.retain(|(ix, sample)| self.samples_expanded || always(*ix, sample));
        let shown = rows.len();
        let section = kit::stack()
            .w_full()
            .gap(kit::SPACE_2)
            .child(kit::card_header(
                "person-samples-heading",
                i18n::t(Key::PeopleSectionVoice, cx),
                (!empty).then_some(detail.samples.len()),
                [],
                cx,
            ));
        let section = if empty {
            let words = if detail.person.is_self {
                i18n::t(Key::PeopleSectionNoVoiceSelf, cx).into()
            } else {
                i18n::fmt(Key::PeopleSectionNoVoice, &[("name", name)], cx)
            };
            section.child(
                text_line("person-samples-none", Role::Label, words)
                    .text_role(TextRole::Body)
                    .whitespace_normal()
                    .debug_selector(|| "person-voice-status".into()),
            )
        } else {
            let confirmed = detail
                .samples
                .iter()
                .any(|sample| sample.strength == Strength::Confirmed);
            section
                .child(
                    text_line(
                        "person-voice-status",
                        Role::Label,
                        if confirmed {
                            i18n::t(Key::PeopleSectionConfirmed, cx)
                        } else {
                            i18n::t(Key::PeopleSectionUnconfirmedVoice, cx)
                        },
                    )
                    .text_role(TextRole::Label)
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .whitespace_normal()
                    .debug_selector(|| "person-voice-status".into()),
                )
                .when(outlier_count > 0, |section| {
                    section.child(
                        kit::status_line(
                            "person-voice-outliers",
                            StatusKind::Attention,
                            i18n::plural(
                                PluralKey::PeopleSectionOutliers,
                                outlier_count as u64,
                                cx,
                            ),
                            cx,
                        )
                        .w_full(),
                    )
                })
                .children(detail.saved_voices.as_ref().and_then(|result| {
                    let (kind, words) = voices_checked(result, cx);
                    let line = kit::status_line("person-voices-checked", kind, words, cx);
                    (kind != StatusKind::Done).then(|| line.w_full())
                }))
        };
        section
            .when(detail.person.is_self, |section| {
                section.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(kit::SPACE_2)
                        .when(!self.record_after_forget, |actions| {
                            actions.child(kit::focus_target(
                                self.record_voice_button("person-record-voice", cx),
                            ))
                        })
                        .child(kit::focus_target(
                            kit::design_button(
                                "person-use-own-voice",
                                i18n::t(Key::PeopleSectionUseVoice, cx),
                                Default::default(),
                                cx,
                                Self::open_own_voice,
                            )
                            .track_focus(&self.own_voice_focus),
                        )),
                )
            })
            .when(!empty, |section| {
                section
                    .child(
                        div()
                            .id("voice-samples")
                            .set_size(shown)
                            .w_full()
                            .border_t_1()
                            .border_color(cx.theme().border)
                            .role(Role::List)
                            .aria_label(i18n::t(Key::PeopleSectionSamples, cx))
                            .flex()
                            .flex_col()
                            .children(rows.into_iter().enumerate().map(
                                |(position, (ix, sample))| {
                                    kit::focus_target(
                                        self.sample_row(
                                            ix,
                                            &detail.person.id,
                                            sample,
                                            detail.doubt(&sample.id),
                                            cx,
                                        )
                                        .in_set(position, shown),
                                    )
                                },
                            )),
                    )
                    .when(some_hide, |pane| {
                        let words = if self.samples_expanded {
                            i18n::t(Key::PeopleSectionFewer, cx).into()
                        } else {
                            i18n::fmt(
                                Key::PeopleSectionAllSamples,
                                &[(
                                    "count",
                                    &format::integer_in(i18n::locale(cx), detail.samples.len()),
                                )],
                                cx,
                            )
                        };
                        pane.child(kit::focus_target(kit::text_action(
                            "person-more-samples",
                            words,
                            cx,
                            |this: &mut Self, _, cx| {
                                if this.samples_expanded {
                                    this.playback.stop(&this.state, cx);
                                }
                                this.samples_expanded = !this.samples_expanded;
                                cx.notify();
                            },
                        )))
                    })
            })
    }

    pub(super) fn person_meetings(&self, detail: &PersonDetail, cx: &Context<Self>) -> Div {
        let section = kit::stack()
            .w_full()
            .gap(kit::SPACE_2)
            .child(kit::card_header(
                "person-meetings-heading",
                i18n::t(Key::PeopleSectionMeetings, cx),
                (!detail.meetings.is_empty()).then_some(detail.meetings.len()),
                [],
                cx,
            ));
        if detail.meetings.is_empty() {
            section.child(muted(
                "person-meetings-none",
                i18n::t(Key::PeopleSectionNoMeetings, cx),
                cx,
            ))
        } else {
            let id = detail.person.id.clone();
            let shown = detail.meetings.len().min(PERSON_MEETINGS_SHOWN);
            section
                .child(
                    div()
                        .id("person-meetings")
                        .set_size(shown)
                        .role(Role::List)
                        .aria_label(i18n::t(Key::PeopleSectionMeetings, cx))
                        .w_full()
                        .border_t_1()
                        .border_color(cx.theme().border)
                        .flex()
                        .flex_col()
                        .children(detail.meetings.iter().take(shown).enumerate().map(
                            |(ix, meeting)| {
                                kit::focus_target(
                                    self.person_meeting_row(ix, meeting, cx).in_set(ix, shown),
                                )
                            },
                        )),
                )
                .when(detail.meetings.len() > PERSON_MEETINGS_SHOWN, |pane| {
                    pane.child(kit::focus_target(
                        button(
                            "person-meetings-all",
                            i18n::fmt(
                                Key::PeopleSectionAllMeetings,
                                &[(
                                    "count",
                                    &format::integer_in(i18n::locale(cx), detail.meetings.len()),
                                )],
                                cx,
                            ),
                            true,
                            cx,
                            move |this: &mut Self, _, cx| {
                                this.state.update(cx, |state, cx| {
                                    state.navigate(Route::LibraryPerson { person: id.clone() }, cx)
                                });
                            },
                        )
                        .link()
                        .debug_selector(|| "person-meetings-all".into()),
                    ))
                })
        }
    }

    fn person_meeting_row(
        &self,
        ix: usize,
        meeting: &MeetingHit,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let title = meeting
            .title
            .as_deref()
            .unwrap_or(i18n::t(Key::CommonUntitledMeeting, cx));
        let locale = i18n::locale(cx);
        let date = format::local_date_time_in(locale, &meeting.started_at);
        let duration = format::length_in(locale, meeting.duration_s);
        let id = meeting.meeting_id.clone();
        let row = kit::MeetingRow {
            title,
            facts: &[&date, &duration],
            flag: None,
            people: &[],
            selected: false,
            list_focused: false,
        };
        let theme = cx.theme();
        let (hover, active) = (theme.list_hover, theme.list_active);
        div()
            .id(("person-meeting", ix))
            .role(Role::ListItem)
            .when(ix > 0, |row| row.border_t_1().border_color(theme.border))
            .child(kit::focus_target(
                kit::focus_ring(
                    &self.meeting_focus[ix],
                    gpui::base::Button::new(("person-meeting-open", ix))
                        .accessibility_label(i18n::fmt(
                            Key::PeopleSectionOpenMeetingDetails,
                            &[
                                ("title", title),
                                (
                                    "date",
                                    &format::spoken_date_time_in(locale, &meeting.started_at),
                                ),
                                (
                                    "length",
                                    &format::spoken_length_in(locale, meeting.duration_s),
                                ),
                            ],
                            cx,
                        ))
                        .track_focus(&self.meeting_focus[ix])
                        .w_full()
                        .min_w_0()
                        .rounded(kit::RADIUS_CONTROL)
                        .hover(move |style| style.bg(hover))
                        .active(move |style| style.bg(active))
                        // GPUI translates plain Enter and Space into clicks.
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.state
                                .update(cx, |state, cx| state.open_meeting(id.clone(), cx));
                            cx.stop_propagation();
                        }))
                        .child(kit::meeting_row_content(
                            &row,
                            kit::MeetingRowLayout::Flexible,
                            cx,
                        )),
                )
                .rounded(kit::RADIUS_CONTROL),
            ))
    }

    pub(super) fn render_identity_checks(
        &self,
        detail: &PersonDetail,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let checks = detail.identity_checks.as_ref();
        let ok_checks = checks.and_then(|result| result.as_ref().ok());
        let standalone_outliers: usize = ok_checks
            .map(|checks| {
                checks
                    .groups
                    .iter()
                    .map(|group| group.sample_outlier_indices.len())
                    .sum()
            })
            .unwrap_or(0);
        let has_actionable =
            ok_checks.is_some_and(|checks| !checks.alerts.is_empty() || standalone_outliers > 0);
        let kept_list = ok_checks
            .map(|checks| checks.kept.as_slice())
            .unwrap_or(&[]);
        let kept_samples = ok_checks
            .map(|checks| checks.kept_sample_outliers.as_slice())
            .unwrap_or(&[]);
        let kept_count = kept_list.len() + kept_samples.len();
        let message = match checks {
            _ if self.detail_loading => i18n::t(Key::PeopleSectionChecking, cx).into(),
            Some(Ok(checks)) if !checks.alerts.is_empty() && standalone_outliers > 0 => i18n::fmt(
                Key::PeopleSectionCheckBoth,
                &[
                    (
                        "names",
                        &i18n::plural(
                            PluralKey::PeopleSectionNames,
                            checks.alerts.len() as u64,
                            cx,
                        ),
                    ),
                    (
                        "samples",
                        &i18n::plural(
                            PluralKey::PeopleSectionCheckSamples,
                            standalone_outliers as u64,
                            cx,
                        ),
                    ),
                ],
                cx,
            ),
            Some(Ok(checks)) if !checks.alerts.is_empty() => i18n::plural(
                PluralKey::PeopleSectionCheckNames,
                checks.alerts.len() as u64,
                cx,
            ),
            Some(Ok(_)) if standalone_outliers > 0 => i18n::plural(
                PluralKey::PeopleSectionCheckSamples,
                standalone_outliers as u64,
                cx,
            ),
            Some(Ok(checks)) if checks.compared > 0 => {
                i18n::t(Key::PeopleSectionChecked, cx).into()
            }
            Some(Ok(_)) => i18n::t(Key::PeopleSectionNotEnough, cx).into(),
            Some(Err(error)) => people_failure(Key::PeopleSectionChecksFailed, error, cx),
            None => String::new(),
        };
        let can_mutate =
            !self.identity_busy() && !self.forgetting_selected() && !self.merge_blocks_selected();
        let person_id = detail.person.id.clone();
        kit::stack()
            .w_full()
            .min_w_0()
            .gap(kit::SPACE_2)
            .child(kit::card_header(
                "person-identification-heading",
                i18n::t(Key::PeopleSectionIdentifications, cx),
                None,
                [],
                cx,
            ))
            .children((!message.is_empty()).then(|| {
                kit::status_line(
                    "person-identity-checks-status",
                    if self.detail_loading {
                        StatusKind::Pending
                    } else if checks.is_some_and(|checks| checks.is_err()) {
                        StatusKind::Failed
                    } else if has_actionable {
                        StatusKind::Attention
                    } else {
                        StatusKind::Info
                    },
                    message,
                    cx,
                )
                .w_full()
                .debug_selector(|| "person-identity-checks-status".into())
            }))
            .children(
                ok_checks
                    .filter(|checks| checks.unreadable_meetings > 0)
                    .map(|checks| {
                        muted(
                            "person-identity-checks-incomplete",
                            i18n::plural(
                                PluralKey::PeopleSectionSkippedMeetings,
                                checks.unreadable_meetings as u64,
                                cx,
                            ),
                            cx,
                        )
                    }),
            )
            .children(
                ok_checks
                    .filter(|checks| checks.unreadable_profiles > 0)
                    .map(|checks| {
                        muted(
                            "person-identity-checks-incomplete-profiles",
                            i18n::plural(
                                PluralKey::PeopleSectionSkippedProfiles,
                                checks.unreadable_profiles as u64,
                                cx,
                            ),
                            cx,
                        )
                    }),
            )
            .child(
                muted(
                    "person-identification-help",
                    i18n::t(Key::PeopleSectionCheckNote, cx),
                    cx,
                )
                .whitespace_normal(),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(kit::design_button(
                        "person-recheck-identifications",
                        i18n::t(Key::PeopleSectionRecheck, cx),
                        kit::ActionStyle {
                            disabled_reason: self
                                .detail_loading
                                .then(|| i18n::t(Key::PeopleSectionChecking, cx).into()),
                            ..Default::default()
                        },
                        cx,
                        |this: &mut Self, _, cx| this.load_detail(cx),
                    ))
                    .when(has_actionable, |el| {
                        el.child(
                            button(
                                "person-open-identification-review",
                                i18n::t(Key::PeopleSectionReview, cx),
                                true,
                                cx,
                                |this: &mut Self, _, cx| {
                                    this.playback.stop(&this.state, cx);
                                    this.state.update(cx, |state, cx| state.open_review(cx));
                                },
                            )
                            .link(),
                        )
                    }),
            )
            .when(kept_count > 0, |section| {
                let open = self.show_kept_checks;
                let toggle_label = i18n::fmt(
                    if open {
                        Key::PeopleSectionHideKept
                    } else {
                        Key::PeopleSectionShowKept
                    },
                    &[("count", &format::integer_in(i18n::locale(cx), kept_count))],
                    cx,
                );
                let reopen_all_person = person_id.clone();
                section
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap_2()
                            .child(
                                kit::disclosure(
                                    "person-kept-identifications-toggle",
                                    toggle_label.clone(),
                                    open,
                                    cx,
                                    |this: &mut Self, _, cx| {
                                        this.playback.stop(&this.state, cx);
                                        this.show_kept_checks = !this.show_kept_checks;
                                        cx.notify();
                                    },
                                )
                                .accessibility_label(toggle_label),
                            )
                            .when(kept_count > 1, |row| {
                                row.child(
                                    button(
                                        "person-kept-identifications-reopen-all",
                                        i18n::t(Key::PeopleSectionReopenAll, cx),
                                        can_mutate,
                                        cx,
                                        move |this: &mut Self, window, cx| {
                                            this.reopen_kept_check(
                                                reopen_all_person.clone(),
                                                None,
                                                None,
                                                window,
                                                cx,
                                            );
                                        },
                                    )
                                    .ghost()
                                    .small(),
                                )
                            }),
                    )
                    .when(open, |section| {
                        let base_offset = kept_list.len();
                        section.child(
                            div()
                                .id("person-kept-identifications-list")
                                .set_size(kept_count)
                                .w_full()
                                .border_t_1()
                                .border_color(cx.theme().border)
                                .role(Role::List)
                                .aria_label(i18n::t(Key::PeopleSectionKept, cx))
                                .flex()
                                .flex_col()
                                .children(kept_list.iter().enumerate().map(|(ix, kept)| {
                                    self.kept_identification_row(ix, kept, can_mutate, cx)
                                        .in_set(ix, kept_count)
                                }))
                                .children(kept_samples.iter().enumerate().map(|(ix, kept)| {
                                    let index = base_offset + ix;
                                    self.kept_sample_row(index, kept, can_mutate, cx)
                                        .in_set(index, kept_count)
                                })),
                        )
                    })
            })
    }

    #[allow(clippy::too_many_arguments)]
    fn kept_clip_button(
        &self,
        key: SharedString,
        btn_id: SharedString,
        status_id: SharedString,
        action_label: &'static str,
        row_label: &str,
        clip: Clip,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        use gpui::assets::IconName;
        let status = self.playback.status_of(&key);
        let pending = self.playback.is_pending(&key);
        let playing = self.playback.is_playing(&key) || pending;
        let (btn_label, icon) = if playing {
            (i18n::t(Key::PeopleSectionStop, cx), IconName::Square)
        } else {
            (action_label, IconName::Play)
        };
        let aria = i18n::fmt(
            Key::PeopleSectionClipAction,
            &[("action", btn_label), ("label", row_label)],
            cx,
        );
        div()
            .flex()
            .flex_wrap()
            .max_w_full()
            .items_center()
            .gap_1()
            .child(
                button(
                    btn_id,
                    btn_label,
                    true,
                    cx,
                    move |this: &mut Self, _, cx| {
                        let state = this.state.clone();
                        this.playback
                            .toggle(key.clone(), clip.clone(), &state, cx, playback_of);
                    },
                )
                .icon(icon)
                .ghost()
                .small()
                .accessibility_label(aria),
            )
            .children(status.map(|words| {
                kit::status_line(
                    status_id,
                    if pending {
                        StatusKind::Pending
                    } else {
                        StatusKind::Failed
                    },
                    words.text(cx),
                    cx,
                )
            }))
    }

    fn kept_identification_row(
        &self,
        ix: usize,
        kept: &ops::IdentityAlert,
        can_mutate: bool,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let decision = &kept.decision;
        let meeting_title = kept
            .meeting_title
            .as_deref()
            .unwrap_or(i18n::t(Key::CommonUntitledMeeting, cx));
        let speaker_label = voice_label(decision.speaker_id, cx);
        let label = format!("{speaker_label} · {meeting_title}");
        let reason = similarity_reason(kept.recordings_below_floor, kept.reference_recordings, cx);
        let closer_line = kept.closer_person.as_ref().map(|closer| {
            crate::ui::format::closer_person_reason_in(&closer.person_name, closer.score, cx)
        });
        let play_clip = |suffix: &'static str, action_label: &'static str, clip: Clip| {
            self.kept_clip_button(
                format!(
                    "kept-{}-{}-{}-{}",
                    decision.meeting_id, decision.speaker_id, suffix, ix
                )
                .into(),
                format!("person-kept-{suffix}-{ix}").into(),
                format!("person-kept-{suffix}-status-{ix}").into(),
                action_label,
                &label,
                clip,
                cx,
            )
        };
        let person_id = decision.person_id.clone();
        let meeting_id = decision.meeting_id.clone();
        let open_meeting_id = decision.meeting_id.clone();
        let speaker_id = decision.speaker_id;
        div()
            .id(("person-kept-row", ix))
            .role(Role::ListItem)
            .when(ix > 0, |row| {
                row.border_t_1().border_color(cx.theme().border)
            })
            .p(kit::SPACE_2)
            .flex()
            .flex_col()
            .gap_1()
            .child(text_line(
                ("person-kept-label", ix),
                Role::Label,
                label.clone(),
            ))
            .child(muted(("person-kept-reason", ix), reason, cx))
            .children(closer_line.map(|line| muted(("person-kept-closer", ix), line, cx)))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .children(
                        kept.occurrence_sample
                            .as_ref()
                            .and_then(|src| clip_of(&decision.person_id, src))
                            .map(|clip| {
                                play_clip(
                                    "occurrence",
                                    i18n::t(Key::PeopleSectionPlayMeeting, cx),
                                    clip,
                                )
                            }),
                    )
                    .children(
                        kept.reference_clip
                            .clone()
                            .or_else(|| clip_of(&decision.person_id, &kept.reference_sample))
                            .map(|clip| {
                                play_clip(
                                    "reference",
                                    i18n::t(Key::PeopleSectionPlayReference, cx),
                                    clip,
                                )
                            }),
                    )
                    .child(
                        button(
                            ("person-kept-reopen", ix),
                            i18n::t(Key::PeopleSectionReopen, cx),
                            can_mutate,
                            cx,
                            move |this: &mut Self, window, cx| {
                                this.reopen_kept_check(
                                    person_id.clone(),
                                    Some(meeting_id.clone()),
                                    Some(speaker_id),
                                    window,
                                    cx,
                                );
                            },
                        )
                        .outline()
                        .small()
                        .accessibility_label(i18n::fmt(
                            Key::PeopleSectionReopenLabel,
                            &[("label", &label)],
                            cx,
                        )),
                    )
                    .child(
                        button(
                            ("person-kept-meeting", ix),
                            i18n::t(Key::PeopleSectionOpenMeeting, cx),
                            true,
                            cx,
                            move |this: &mut Self, _, cx| {
                                this.playback.stop(&this.state, cx);
                                this.state.update(cx, |state, cx| {
                                    state.open_meeting(open_meeting_id.clone(), cx)
                                });
                            },
                        )
                        .link()
                        .small()
                        .accessibility_label(i18n::fmt(
                            Key::PeopleSectionOpenLabel,
                            &[("label", &label)],
                            cx,
                        )),
                    ),
            )
    }

    fn kept_sample_row(
        &self,
        ix: usize,
        kept: &ops::SampleOutlier,
        can_mutate: bool,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let kind = sample_kind(kept.source.kind, cx);
        let label = match kept
            .meeting_title
            .as_deref()
            .filter(|title| !title.trim().is_empty())
        {
            Some(title) => i18n::fmt(
                Key::PeopleSectionSourceTitle,
                &[("kind", kind), ("title", title)],
                cx,
            ),
            None if kept.source.meeting_id.is_some() => {
                format!("{kind} · {}", i18n::t(Key::CommonUntitledMeeting, cx))
            }
            None => kind.to_owned(),
        };
        let reason = similarity_reason(kept.recordings_below_floor, kept.reference_recordings, cx);
        let closer_line = kept.closer_person.as_ref().map(|closer| {
            crate::ui::format::closer_person_reason_in(&closer.person_name, closer.score, cx)
        });
        let play_clip = |suffix: &'static str, action_label: &'static str, clip: Clip| {
            self.kept_clip_button(
                format!("kept-sample-{}-{suffix}-{ix}", kept.sample_id).into(),
                format!("person-kept-sample-{suffix}-{ix}").into(),
                format!("person-kept-sample-{suffix}-status-{ix}").into(),
                action_label,
                &label,
                clip,
                cx,
            )
        };
        let person_id = kept.person_id.clone();
        let sample_id = kept.sample_id.clone();
        let open_meeting_id = kept.source.meeting_id.clone();
        div()
            .id(("person-kept-row", ix))
            .role(Role::ListItem)
            .when(ix > 0, |row| {
                row.border_t_1().border_color(cx.theme().border)
            })
            .p(kit::SPACE_2)
            .flex()
            .flex_col()
            .gap_1()
            .child(text_line(
                ("person-kept-label", ix),
                Role::Label,
                label.clone(),
            ))
            .child(muted(("person-kept-reason", ix), reason, cx))
            .children(closer_line.map(|line| muted(("person-kept-closer", ix), line, cx)))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .children(
                        kept.source_clip
                            .clone()
                            .or_else(|| clip_of(&kept.person_id, &kept.source))
                            .map(|clip| {
                                play_clip("sample", i18n::t(Key::PeopleSectionPlaySample, cx), clip)
                            }),
                    )
                    .children(
                        kept.reference_clip
                            .clone()
                            .or_else(|| clip_of(&kept.person_id, &kept.reference_sample))
                            .map(|clip| {
                                play_clip(
                                    "reference",
                                    i18n::t(Key::PeopleSectionPlayReference, cx),
                                    clip,
                                )
                            }),
                    )
                    .child(
                        button(
                            ("person-kept-reopen", ix),
                            i18n::t(Key::PeopleSectionReopen, cx),
                            can_mutate,
                            cx,
                            move |this: &mut Self, window, cx| {
                                this.reopen_sample_outlier(
                                    person_id.clone(),
                                    sample_id.clone(),
                                    window,
                                    cx,
                                );
                            },
                        )
                        .outline()
                        .small()
                        .accessibility_label(i18n::fmt(
                            Key::PeopleSectionReopenLabel,
                            &[("label", &label)],
                            cx,
                        )),
                    )
                    .children(open_meeting_id.map(|meeting_id| {
                        button(
                            ("person-kept-meeting", ix),
                            i18n::t(Key::PeopleSectionOpenMeeting, cx),
                            true,
                            cx,
                            move |this: &mut Self, _, cx| {
                                this.playback.stop(&this.state, cx);
                                this.state.update(cx, |state, cx| {
                                    state.open_meeting(meeting_id.clone(), cx)
                                });
                            },
                        )
                        .link()
                        .small()
                        .accessibility_label(i18n::fmt(
                            Key::PeopleSectionOpenLabel,
                            &[("label", &label)],
                            cx,
                        ))
                    })),
            )
    }

    pub(super) fn recheck_panel(&self, cx: &Context<Self>) -> Option<impl IntoElement> {
        use crate::learning::{self, RecheckText};
        let request = self.forget_recheck.as_ref()?;
        let locale = i18n::locale(cx);
        let state = self.state.read(cx);
        let recheck = state.recheck();
        let current = recheck
            .status
            .as_ref()
            .filter(|status| status.job_id == request.job_id);
        let since = Some(request.generation);
        let failure = state
            .recheck_error_in(locale)
            .as_deref()
            .map(|error| learning::recheck_failure_in(locale, error, current.is_some()));
        let text = if let Some(status) = current {
            RecheckText {
                outcome: learning::recheck_outcome(status, request),
                lines: learning::recheck_lines_in(
                    locale,
                    status,
                    None,
                    since,
                    state
                        .jobs()
                        .active
                        .iter()
                        .find(|job| job.job_id == request.job_id.as_str())
                        .and_then(|job| job.message.as_deref()),
                ),
                links: learning::affected_links_in(locale, recheck, since),
            }
        } else {
            RecheckText {
                lines: vec![i18n::t(Key::PeopleSectionCheckingOthers, cx).into()],
                ..RecheckText::default()
            }
        };
        Some(learning::render_recheck(
            "people-recheck",
            text,
            failure,
            learning::recheck_phase(current, since),
            &self.state,
            |this, _, cx| {
                this.forget_recheck = None;
                cx.notify();
            },
            cx,
        ))
    }

    pub(super) fn record_voice_button(&self, id: &'static str, cx: &Context<Self>) -> Button {
        button(
            id,
            i18n::t(Key::PeopleSectionRecord, cx),
            self.setup_deps.is_some(),
            cx,
            |this: &mut Self, _, cx| {
                if let Some(deps) = &this.setup_deps {
                    match crate::ui::show_setup_window(&this.state, deps, cx) {
                        Ok(()) => crate::ui::setup_window::request_step(
                            crate::views::setup::Step::Voice,
                            cx,
                        ),
                        Err(_) => {
                            this.message = Some(Key::PeopleSectionOpenFailed.into());
                            this.message_kind = StatusKind::Failed;
                            cx.notify();
                        }
                    }
                }
            },
        )
        .icon(gpui::assets::IconName::Mic)
        .outline()
    }

    pub(super) fn forget_section(&self, name: &str, cx: &Context<Self>) -> impl IntoElement {
        let notes = [
            (
                ForgetKind::Voice,
                "person-forget-voice",
                "person-forget-voice-note",
                i18n::t(Key::PeopleSectionForgetVoice, cx),
                i18n::fmt(Key::PeopleSectionForgetVoiceNote, &[("name", name)], cx),
                &self.forget_voice_focus,
            ),
            (
                ForgetKind::Person,
                "person-forget",
                "person-forget-person-note",
                i18n::t(Key::PeopleSectionForgetPerson, cx),
                i18n::fmt(Key::PeopleSectionForgetPersonNote, &[("name", name)], cx),
                &self.forget_person_focus,
            ),
        ];
        kit::stack()
            .id("person-forget-section")
            .w_full()
            .min_w_0()
            .role(Role::Group)
            .aria_label(i18n::t(Key::PeopleSectionForget, cx))
            .gap_2()
            .child(kit::card_header(
                "person-forget-heading",
                i18n::t(Key::PeopleSectionForget, cx),
                None,
                [],
                cx,
            ))
            .children(
                notes
                    .into_iter()
                    .map(|(kind, id, note, label, words, focus)| {
                        div()
                            .w_full()
                            .min_w_0()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(kit::SPACE_2)
                            .when(kind == ForgetKind::Person, |row| {
                                row.border_t_1()
                                    .border_color(cx.theme().border)
                                    .pt(kit::SPACE_2)
                            })
                            .child(
                                button(
                                    id,
                                    label,
                                    !self.forgetting_selected() && !self.merge_blocks_selected(),
                                    cx,
                                    move |this: &mut Self, window, cx| {
                                        this.ask_forget(kind, window, cx);
                                    },
                                )
                                .track_focus(focus)
                                .danger()
                                .outline(),
                            )
                            .child(
                                muted(note, words, cx)
                                    .min_w_0()
                                    .flex_grow(1.)
                                    .flex_basis(gpui::rems(15.))
                                    .whitespace_normal(),
                            )
                    }),
            )
    }

    pub(super) fn sample_row(
        &self,
        ix: usize,
        person_id: &PersonId,
        sample: &VoiceSample,
        doubt: Option<&ops::SavedVoice>,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        use gpui::assets::IconName;
        let part = doubt.and_then(|doubt| doubt.stretch);
        // Only the part in doubt plays, when there is one.
        let clip = sample.clip.clone().map(|clip| match part {
            Some([start_s, end_s]) => Clip {
                start_s,
                end_s,
                ..clip
            },
            None => clip,
        });
        let kind = sample_kind(sample.kind, cx);
        let locale = i18n::locale(cx);
        let title = sample.meeting_title.as_deref().unwrap_or(
            if sample.kind == VoiceprintKind::Enrollment {
                i18n::t(Key::PeopleSectionEnrollment, cx)
            } else {
                i18n::t(Key::CommonUntitledMeeting, cx)
            },
        );
        let weak = sample.strength == Strength::Weak;
        let mut facts = Vec::new();
        let mut spoken_facts = Vec::new();
        if title != kind {
            facts.push(kind.to_owned());
            spoken_facts.push(kind.to_owned());
        }
        if let Some(date) = &sample.meeting_date {
            facts.push(format::local_date_in(locale, date));
            spoken_facts.push(format::spoken_local_date_in(locale, date));
        }
        if let Some(clip) = &clip {
            let duration = clip.end_s - clip.start_s;
            facts.push(format::length_in(locale, duration));
            spoken_facts.push(format::spoken_length_in(locale, duration));
        } else {
            facts.push(i18n::t(Key::PeopleSectionMissingAudio, cx).into());
            spoken_facts.push(i18n::t(Key::PeopleSectionMissingAudio, cx).into());
        }
        if weak {
            spoken_facts.push(i18n::t(Key::PeopleSectionUnconfirmed, cx).into());
        }
        if sample.outlier.is_some() {
            spoken_facts.push(i18n::t(Key::PeopleSectionDifferent, cx).into());
        }
        spoken_facts.extend(doubt.map(|doubt| doubt_reason(doubt, true, cx)));
        let spoken = std::iter::once(title.to_owned())
            .chain(spoken_facts)
            .collect::<Vec<_>>()
            .join(", ");
        let outlier_detail = sample.outlier.as_ref().map(|outlier| {
            let mut line = similarity_reason(
                outlier.recordings_below_floor,
                outlier.reference_recordings,
                cx,
            );
            if let Some(closer) = &outlier.closer_person {
                line.push(' ');
                line.push_str(&crate::ui::format::closer_person_reason_in(
                    &closer.person_name,
                    closer.score,
                    cx,
                ));
            }
            line
        });
        let key: SharedString = format!("sample-{}", sample.id).into();
        let status = self.playback.status_of(&key);
        let pending = self.playback.is_pending(&key);
        let playing = self.playback.is_playing(&key) || pending;
        let play = clip.clone().map(|clip| {
            let (label, icon) = if playing {
                (i18n::t(Key::PeopleSectionStop, cx), IconName::Square)
            } else if part.is_some() {
                (i18n::t(Key::PeopleSectionPlayPart, cx), IconName::Play)
            } else {
                (i18n::t(Key::PeopleSectionPlay, cx), IconName::Play)
            };
            button(
                ("sample-play", ix),
                label,
                true,
                cx,
                move |this: &mut Self, _, cx| {
                    let state = this.state.clone();
                    this.playback
                        .toggle(key.clone(), clip.clone(), &state, cx, playback_of);
                },
            )
            .icon(icon)
            .ghost()
            .small()
            .accessibility_label(if part.is_some() {
                i18n::fmt(
                    Key::PeopleSectionClipAction,
                    &[("action", label), ("label", &spoken)],
                    cx,
                )
            } else {
                i18n::fmt(
                    Key::PeopleSectionSampleAction,
                    &[("action", label), ("description", &spoken)],
                    cx,
                )
            })
            .debug_selector(move || format!("person-sample-play-{ix}"))
        });
        let can_mutate =
            !self.identity_busy() && !self.forgetting_selected() && !self.merge_blocks_selected();
        let saved = doubt.and_then(|doubt| {
            Some(ops::SampleOutlierDecision {
                person_id: person_id.clone(),
                sample_id: sample.id.clone(),
                revision: doubt.revision.clone()?,
            })
        });
        let outlier = sample.outlier.iter().map(|outlier| outlier.decision());
        let decisions: Vec<_> = outlier.chain(saved).collect();
        let shown = decisions.clone();
        let keep_outlier = (!decisions.is_empty()).then(|| {
            let person_id = person_id.clone();
            button(
                ("sample-keep", ix),
                i18n::t(Key::PeopleSectionKeepSample, cx),
                can_mutate,
                cx,
                move |this: &mut Self, window, cx| {
                    this.keep_sample(person_id.clone(), decisions.clone(), window, cx);
                },
            )
            .ghost()
            .small()
            .accessibility_label(i18n::fmt(
                Key::PeopleSectionClipAction,
                &[
                    ("action", i18n::t(Key::PeopleSectionKeepSample, cx)),
                    ("label", &spoken),
                ],
                cx,
            ))
            .debug_selector(move || format!("person-sample-keep-{ix}"))
        });
        let remove = sample.removable.then(|| {
            let remove_person = person_id.clone();
            let remove_sample_id = sample.id.clone();
            let in_meeting = sample.meeting_id.is_some();
            button(
                ("sample-remove", ix),
                i18n::t(Key::PeopleSectionRemoveSample, cx),
                can_mutate,
                cx,
                move |this: &mut Self, window, cx| {
                    this.remove_sample(
                        remove_person.clone(),
                        remove_sample_id.clone(),
                        shown.clone(),
                        in_meeting,
                        window,
                        cx,
                    );
                },
            )
            .ghost()
            .small()
            .accessibility_label(i18n::fmt(
                Key::PeopleSectionClipAction,
                &[
                    ("action", i18n::t(Key::PeopleSectionRemoveSample, cx)),
                    ("label", &spoken),
                ],
                cx,
            ))
            .debug_selector(move || format!("person-sample-remove-{ix}"))
        });
        let title = if let Some(meeting) = &sample.meeting_id {
            let meeting = meeting.clone();
            button(
                ("sample-meeting", ix),
                title.to_owned(),
                true,
                cx,
                move |this: &mut Self, _, cx| {
                    this.state
                        .update(cx, |state, cx| state.open_meeting(meeting.clone(), cx));
                },
            )
            .link()
            .small()
            .max_w_full()
            .tooltip(title.to_owned())
            .into_any_element()
        } else {
            div()
                .min_w_0()
                .whitespace_normal()
                .text_role(TextRole::Label)
                .child(title.to_owned())
                .into_any_element()
        };
        kit::list_row(("sample-row", ix), false, false, cx)
            .debug_selector(move || format!("person-sample-row-{ix}"))
            .role(Role::ListItem)
            .aria_label(spoken)
            .flex_wrap()
            .items_center()
            .gap(kit::SPACE_2)
            .when(ix > 0, |row| {
                row.border_t_1().border_color(cx.theme().border)
            })
            .py(kit::SPACE_2)
            .when_some(sample.device.clone(), |row, device| {
                row.tooltip(kit::title_tooltip(device))
            })
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_start()
                    .gap(kit::SPACE_2)
                    .min_w_0()
                    .flex_grow(1.)
                    .flex_basis(gpui::rems(15.))
                    .children(play)
                    .child(
                        kit::stack()
                            .gap(kit::SPACE_HALF)
                            .flex_grow(1.)
                            .flex_basis(gpui::rems(12.))
                            .min_w_0()
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .items_center()
                                    .gap_2()
                                    .child(title)
                                    .when(weak, |row| {
                                        row.child(kit::badge(
                                            kit::BadgeTone::Outline,
                                            i18n::t(Key::PeopleSectionUnconfirmed, cx),
                                            cx,
                                        ))
                                    })
                                    .when(sample.outlier.is_some(), |row| {
                                        row.child(kit::badge(
                                            kit::BadgeTone::Attention,
                                            i18n::t(Key::PeopleSectionDifferent, cx),
                                            cx,
                                        ))
                                    })
                                    .children(doubt.map(|doubt| {
                                        let (tone, words) = if is_open(doubt) {
                                            (kit::BadgeTone::Attention, Key::PeopleSectionToCheck)
                                        } else {
                                            (kit::BadgeTone::Outline, Key::PeopleSectionUnchecked)
                                        };
                                        kit::badge(tone, i18n::t(words, cx), cx)
                                    })),
                            )
                            .child(
                                muted(("sample-facts", ix), facts.join(" · "), cx)
                                    .whitespace_normal(),
                            )
                            .children(
                                outlier_detail
                                    .map(|line| muted(("sample-outlier-detail", ix), line, cx)),
                            )
                            .children(doubt.map(|doubt| {
                                let why = doubt_reason(doubt, false, cx);
                                muted(("sample-doubt", ix), why, cx)
                                    .whitespace_normal()
                                    .debug_selector(move || format!("person-sample-doubt-{ix}"))
                            }))
                            .children(status.map(|words| {
                                if pending {
                                    kit::status_line(
                                        ("sample-status", ix),
                                        StatusKind::Pending,
                                        words.text(cx),
                                        cx,
                                    )
                                    .w_full()
                                    .into_any_element()
                                } else {
                                    let clip = clip.clone();
                                    let key: SharedString = format!("sample-{}", sample.id).into();
                                    kit::retry_line_with_id(
                                        ("sample-status", ix),
                                        ("sample-retry", ix),
                                        words.text(cx),
                                        cx,
                                        move |this: &mut Self, _, cx| {
                                            if let Some(clip) = &clip {
                                                this.playback.play(
                                                    key.clone(),
                                                    clip.clone(),
                                                    &this.state,
                                                    cx,
                                                    playback_of,
                                                );
                                            }
                                        },
                                    )
                                    .into_any_element()
                                }
                            })),
                    ),
            )
            .when(keep_outlier.is_some() || remove.is_some(), |row| {
                row.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .max_w_full()
                        .items_center()
                        .gap(kit::SPACE_1)
                        .children(keep_outlier)
                        .children(remove),
                )
            })
    }

    pub(super) fn directory_popover(&self, name: &str, cx: &Context<Self>) -> impl IntoElement {
        let person_name = name.to_owned();
        let name = name.to_owned();
        let view = cx.weak_entity();
        Popover::new("person-directory-popover")
            .anchor(gpui::Anchor::TopLeft)
            .trigger(
                Button::new("person-directory")
                    .label(i18n::t(Key::PeopleSectionFindDirectory, cx))
                    .ghost()
                    .small()
                    .track_focus(&self.directory_focus)
                    .debug_selector(|| "person-directory".to_owned()),
            )
            .open(self.directory.open)
            .when(
                !self.directory.searching
                    && !self.directory.busy()
                    && self
                        .photo_accounts
                        .choices
                        .iter()
                        .any(|choice| choice.available),
                |popover| popover.track_focus(&self.directory_input.focus_handle(cx)),
            )
            .on_open_change(cx.listener(move |this, open, window, cx| {
                this.directory.open = *open;
                if *open {
                    this.directory_input.update(cx, |input, cx| {
                        input.set_value(person_name.clone(), window, cx);
                    });
                    this.load_photo_accounts(cx);
                } else {
                    this.directory_focus.focus(window, cx);
                }
                cx.notify();
            }))
            .content(kit::layered(
                "person-directory-layer",
                i18n::t(Key::PeopleSectionDirectoryTitle, cx),
                move |_, window, cx| {
                    view.update(cx, |this, cx| {
                        this.render_directory(&name, window, cx).into_any_element()
                    })
                    .unwrap_or_else(|_| div().into_any_element())
                },
            ))
    }

    /// Directory calls remain bound to the person and the signed-in account.
    fn render_directory(
        &self,
        name: &str,
        window: &Window,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let locale = i18n::locale(cx);
        let dir = &self.directory;
        let accounts = &self.photo_accounts;
        let enabled = !dir.searching && !dir.busy();
        let options = accounts
            .choices
            .iter()
            .map(|choice| {
                let mut label = choice.label_in(locale);
                if !choice.available {
                    label = i18n::fmt(Key::PeopleSectionUnavailable, &[("account", &label)], cx);
                }
                let mut item =
                    crate::ui::select::OptionItem::new(choice.source.selection_key(), label);
                item.disabled = !choice.available;
                item
            })
            .collect();
        let selected = accounts
            .selected
            .as_ref()
            .map(|choice| choice.source.selection_key())
            .unwrap_or_default();
        let has_choice = !selected.is_empty();
        let picker = crate::ui::select::Picker::new(
            "person-photo-account",
            i18n::t(Key::PeopleSectionPhotoSource, cx),
            options,
            selected,
            cx,
            |this: &mut Self, value, _, cx| {
                if value.is_empty() {
                    this.photo_accounts.selected = None;
                    cx.notify();
                } else if let Some(index) = this
                    .photo_accounts
                    .choices
                    .iter()
                    .position(|choice| choice.source.selection_key() == value)
                {
                    this.choose_photo_account(index, cx);
                }
            },
        )
        .clearable(i18n::t(Key::PeopleSectionChooseAccount, cx))
        .disabled(accounts.loading || dir.busy());
        let no_accounts = !accounts.loading
            && accounts.error.is_none()
            && !accounts.choices.iter().any(|choice| choice.available);
        kit::scroll_y("person-directory-content")
            .role(Role::Group)
            .aria_label(i18n::t(Key::PeopleSectionWorkDirectory, cx))
            .w((window.rem_size() * 25.).min(window.viewport_size().width - gpui::px(48.)))
            .max_h((window.rem_size() * 27.5).min(window.viewport_size().height - gpui::px(48.)))
            .flex()
            .flex_col()
            .gap_2()
            .p_2()
            .child(heading(
                "person-directory-heading",
                i18n::t(Key::PeopleSectionWorkDirectory, cx),
            ))
            .when(no_accounts, |section| {
                section
                    .child(text_line(
                        "person-directory-none",
                        Role::Label,
                        i18n::t(Key::PeopleSectionConnectNote, cx),
                    ))
                    .child(
                        button(
                            "person-directory-integrations",
                            i18n::t(Key::PeopleSectionConnect, cx),
                            true,
                            cx,
                            |this: &mut Self, _, cx| {
                                this.state.update(cx, |_, cx| {
                                    cx.emit(crate::state::AppEvent::OpenSettings(Some(
                                        crate::state::SettingsPage::Calendars,
                                    )))
                                });
                            },
                        )
                        .link(),
                    )
            })
            .when(!no_accounts, |section| {
                section.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div().flex_1().min_w_0().child(
                                Input::new(&self.directory_input)
                                    .aria_label(i18n::t(Key::PeopleSectionSearchDirectory, cx))
                                    .disabled(!enabled),
                            ),
                        )
                        .child(
                            button(
                                "person-directory-search",
                                if dir.searching {
                                    i18n::t(Key::PeopleSectionSearching, cx)
                                } else {
                                    i18n::t(Key::PeopleSectionSearch, cx)
                                },
                                enabled,
                                cx,
                                |this: &mut Self, _, cx| this.search_directory(cx),
                            )
                            .small(),
                        ),
                )
            })
            .children(
                dir.search
                    .as_ref()
                    .map(|search| self.directory_results(search, name, cx)),
            )
            .children(dir.message.as_ref().map(|message| {
                kit::status_line(
                    "person-directory-status",
                    StatusKind::Info,
                    message.text_in(locale),
                    cx,
                )
            }))
            .children(accounts.error.as_ref().map(|error| {
                kit::status_line(
                    "photo-account-error",
                    StatusKind::Failed,
                    failure_text(
                        i18n::t(Key::PeopleStateCheckAccountsFailed, cx),
                        &error.user_text_in(locale),
                        "",
                    ),
                    cx,
                )
            }))
            .child(text_line(
                "person-photo-label",
                Role::Label,
                i18n::t(Key::PeopleSectionPhotoSource, cx),
            ))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().min_w_0().flex_1().child(picker))
                    .child(
                        button(
                            "person-photo-accounts",
                            i18n::t(Key::PeopleSectionRefresh, cx),
                            !accounts.loading && !dir.busy(),
                            cx,
                            |this: &mut Self, _, cx| this.load_photo_accounts(cx),
                        )
                        .icon(gpui::assets::IconName::RefreshCw)
                        .ghost()
                        .small(),
                    ),
            )
            .child(
                button(
                    "person-photo",
                    if dir.photo_busy {
                        i18n::t(Key::PeopleSectionGettingPhoto, cx)
                    } else {
                        i18n::t(Key::PeopleSectionGetPhoto, cx)
                    },
                    has_choice && enabled && !accounts.loading,
                    cx,
                    |this: &mut Self, _, cx| this.request_photo(cx),
                )
                .tooltip(i18n::fmt(Key::PeopleSectionPhotoFor, &[("name", name)], cx))
                .debug_selector(|| "person-photo".to_owned())
                .outline(),
            )
            .when(!has_choice, |section| {
                section.child(muted(
                    "person-photo-reason",
                    i18n::t(Key::PeopleSectionChooseFirst, cx),
                    cx,
                ))
            })
    }

    fn directory_results(
        &self,
        search: &DirectorySearch,
        name: &str,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        div()
            .id("person-directory-results")
            .set_size(search.results.len())
            .role(Role::List)
            .aria_label(i18n::t(Key::PeopleSectionResults, cx))
            .flex()
            .flex_col()
            .gap_1()
            .children(search.results.iter().enumerate().map(|(ix, found)| {
                let who = found
                    .name
                    .as_deref()
                    .or(found.email.as_deref())
                    .unwrap_or(i18n::t(Key::PeopleSectionUnnamed, cx));
                let source = found.source.as_ref().map_or(PhotoSource::Google, |source| {
                    PhotoSource::Microsoft(source.account.clone())
                });
                let origin = self
                    .photo_accounts
                    .choices
                    .iter()
                    .find(|choice| choice.source == source)
                    .map_or_else(
                        || {
                            match found.integration {
                                IntegrationId::MicrosoftGraph => "Microsoft",
                                IntegrationId::Google => "Google",
                                IntegrationId::SystemCalendar => {
                                    i18n::t(Key::PeopleSectionSystemCalendar, cx)
                                }
                            }
                            .to_owned()
                        },
                        |choice| choice.label_in(i18n::locale(cx)),
                    );
                let text = match &found.email {
                    Some(email) if found.name.is_some() => format!("{who} · {email} · {origin}"),
                    _ => format!("{who} · {origin}"),
                };
                div()
                    .id(("person-directory-result", ix))
                    .in_set(ix, search.results.len())
                    .role(Role::ListItem)
                    .aria_label(text.clone())
                    .min_w_0()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .py(kit::SPACE_2)
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_grow(1.)
                            .flex_basis(gpui::rems(13.))
                            .min_w_0()
                            .whitespace_normal()
                            .text_role(TextRole::Body)
                            .child(text),
                    )
                    .map(|row| match &found.email {
                        Some(email) => row.child(
                            button(
                                ("person-directory-link", ix),
                                if self.directory.linking == Some(ix) {
                                    i18n::t(Key::PeopleSectionAdding, cx)
                                } else {
                                    i18n::t(Key::PeopleSectionAddEmail, cx)
                                },
                                !self.directory.busy(),
                                cx,
                                move |this: &mut Self, _, cx| this.link_directory_match(ix, cx),
                            )
                            .outline()
                            .small()
                            .tooltip(i18n::fmt(
                                Key::PeopleSectionAddEmailNote,
                                &[("email", email), ("name", name)],
                                cx,
                            )),
                        ),
                        None => row.child(muted(
                            ("person-directory-no-email", ix),
                            i18n::t(Key::PeopleSectionNoEmail, cx),
                            cx,
                        )),
                    })
            }))
            .when(
                search.results.is_empty() && search.errors.is_empty(),
                |rows| {
                    rows.child(text_line(
                        "person-directory-no-results",
                        Role::Label,
                        i18n::t(Key::PeopleSectionNoMatches, cx),
                    ))
                },
            )
            .children(search.errors.iter().enumerate().map(|(ix, error)| {
                kit::status_line(
                    ("person-directory-error", ix),
                    StatusKind::Failed,
                    error.text_in(i18n::locale(cx)),
                    cx,
                )
            }))
    }
}
