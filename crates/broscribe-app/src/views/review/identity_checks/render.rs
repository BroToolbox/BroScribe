use gpui::IntoElement as _;
use gpui::prelude::FluentBuilder as _;

use super::*;

use super::super::{count_text, profile_name_in, voice_score};
use crate::i18n::PluralKey;

fn group_summary(group: &IdentityCheckGroup, cx: &gpui::App) -> String {
    let count = group.sample_outlier_indices.len() as u64;
    let meetings = i18n::plural(PluralKey::ReviewMeetings, group.meeting_count as u64, cx);
    let samples = i18n::plural(PluralKey::ForgetSamples, count, cx);
    let parts = if count == 0 {
        meetings
    } else if group.meeting_count == 0 {
        samples
    } else {
        i18n::fmt(
            Key::ReviewPair,
            &[("first", &meetings), ("second", &samples)],
            cx,
        )
    };
    i18n::fmt(Key::ReviewChecks, &[("items", &parts)], cx)
}

fn similarity_reason(below: usize, total: usize, cx: &gpui::App) -> String {
    i18n::fmt_plural(
        PluralKey::ReviewLowSimilarity,
        total as u64,
        &[("below", &count_text(below, cx))],
        cx,
    )
}

fn closer_reason(name: &str, score: f32, cx: &gpui::App) -> String {
    i18n::fmt(
        Key::ReviewCloser,
        &[("name", name), ("score", &voice_score(score, cx))],
        cx,
    )
}

impl ReviewView {
    // The unnamed self and a saved profile can acquire the same display name
    // when the app language changes. Resolve both sides with the same peers.
    fn check_profiles(
        &self,
        person: &PersonId,
        name: &str,
        closer: Option<&CloserPerson>,
    ) -> (ChoiceLabel, Option<ChoiceLabel>) {
        let Some(closer) = closer else {
            return (ChoiceLabel::Person(self.names.label(person, name)), None);
        };
        let other = &closer.person_id;
        let peers = Arc::new(std::collections::BTreeMap::from([
            (
                person.clone(),
                self.names.candidate(person, name.to_owned(), None),
            ),
            (
                other.clone(),
                self.names
                    .candidate(other, closer.person_name.clone(), None),
            ),
        ]));
        let profile = |id: &PersonId| ChoiceLabel::Profile {
            id: id.clone(),
            peers: Arc::clone(&peers),
        };
        (profile(person), Some(profile(other)))
    }

    pub(in crate::views::review) fn render_identity_checks(
        &self,
        window: &gpui::Window,
        cx: &Context<Self>,
    ) -> Option<Div> {
        let checks = match self.identity_checks.as_ref()? {
            Ok(checks)
                if !checks.groups.is_empty()
                    || checks.unreadable_meetings > 0
                    || checks.unreadable_profiles > 0
                    || !checks.kept.is_empty()
                    || !checks.kept_sample_outliers.is_empty() =>
            {
                checks
            }
            Ok(_) => return None,
            Err(error) => {
                return Some(div().px_3().child(kit::retry_line(
                    "identity-checks-error",
                    review_failure_in(i18n::locale(cx), Key::ReviewCheckError, error),
                    cx,
                    |this: &mut Self, _, cx| this.reload(cx),
                )));
            }
        };
        let standalone_outliers: usize = checks
            .groups
            .iter()
            .map(|g| g.sample_outlier_indices.len())
            .sum();
        let active_total = checks.alerts.len() + standalone_outliers;
        let kept_count = checks.kept.len() + checks.kept_sample_outliers.len();
        let kept_open = self.show_kept_identity_checks;
        Some(
            div()
                .flex()
                .flex_col()
                .gap_2()
                .px_3()
                .py_2()
                .child(kit::card_header(
                    "identity-checks-heading",
                    i18n::t(Key::ReviewCheckTitle, cx),
                    (active_total > 0).then_some(active_total),
                    [],
                    cx,
                ))
                .children((checks.unreadable_meetings > 0).then(|| {
                    kit::status_line(
                        "identity-checks-incomplete",
                        StatusKind::Info,
                        i18n::plural(
                            PluralKey::ReviewChecksMeetings,
                            checks.unreadable_meetings as u64,
                            cx,
                        ),
                        cx,
                    )
                }))
                .children((checks.unreadable_profiles > 0).then(|| {
                    kit::status_line(
                        "identity-checks-incomplete-profiles",
                        StatusKind::Info,
                        i18n::plural(
                            PluralKey::ReviewChecksProfiles,
                            checks.unreadable_profiles as u64,
                            cx,
                        ),
                        cx,
                    )
                }))
                .children((!checks.groups.is_empty()).then(|| {
                    div()
                        .id("identity-check-groups")
                        .role(Role::List)
                        .aria_label(i18n::t(Key::ReviewCheckTitle, cx))
                        .flex()
                        .flex_col()
                        .gap_2()
                        .on_key_down(cx.listener(|this, event, _, cx| {
                            let list = this.check_list.clone();
                            this.secondary_list_keys(&list, event, cx);
                        }))
                        .children(self.list_rows(
                            &self.check_list,
                            (checks.groups.len(), super::super::render::RowStops::Every),
                            window,
                            cx,
                            |this, ix, window, cx| {
                                let Some(Ok(checks)) = this.identity_checks.as_ref() else {
                                    return div().into_any_element();
                                };
                                this.render_identity_group(&checks.groups[ix], checks, window, cx)
                                    .into_any_element()
                            },
                        ))
                }))
                .children((kept_count > 0).then(|| {
                    let toggle_label = if kept_open {
                        i18n::t(Key::ReviewHideKept, cx)
                    } else {
                        i18n::t(Key::ReviewShowKept, cx)
                    };
                    let kept_count = count_text(kept_count, cx);
                    let toggle_label = format!("{toggle_label} ({kept_count})");
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(
                            kit::disclosure(
                                "identity-checks-kept-toggle",
                                toggle_label.clone(),
                                kept_open,
                                cx,
                                |this: &mut Self, window, cx| {
                                    this.stop_identity_check_sample(cx);
                                    this.cancel_check_naming(window, cx);
                                    this.show_kept_identity_checks =
                                        !this.show_kept_identity_checks;
                                    cx.notify();
                                },
                            )
                            .accessibility_label(toggle_label),
                        )
                        .children(kept_open.then(|| {
                            div()
                                .id("identity-check-kept-list")
                                .role(Role::List)
                                .aria_label(i18n::t(Key::ReviewKept, cx))
                                .flex()
                                .flex_col()
                                .gap_2()
                                .children(checks.kept.iter().map(|check| {
                                    self.render_identity_alert(check, true, window, cx)
                                }))
                                .children(
                                    checks.kept_sample_outliers.iter().map(|outlier| {
                                        self.render_sample_outlier(outlier, true, cx)
                                    }),
                                )
                        }))
                })),
        )
    }

    fn render_identity_group(
        &self,
        group: &IdentityCheckGroup,
        checks: &IdentityChecks,
        window: &gpui::Window,
        cx: &Context<Self>,
    ) -> impl gpui::IntoElement {
        let person = group.person_id.clone();
        let locale = i18n::locale(cx);
        let name = self.names.display(&person, &group.person_name, locale);
        let person_name = if self.names.unnamed_self.is_some()
            && name == i18n::t_in(locale, Key::PeopleListMe)
            && checks.groups.iter().any(|other| {
                other.person_id != person
                    && self
                        .names
                        .display(&other.person_id, &other.person_name, locale)
                        == name
            }) {
            profile_name_in(locale, &person, name)
        } else {
            name.to_owned()
        };
        let open = self.open_identity_check.as_ref() == Some(&person);
        let action = if open {
            i18n::t(Key::ReviewHideChecks, cx)
        } else {
            i18n::t(Key::ReviewShowChecks, cx)
        };
        let id = |part: &str| group_id(&person, part);
        let summary = group_summary(group, cx);
        div()
            .id(id("group"))
            .role(Role::ListItem)
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(subheading(
                        id("person"),
                        format!("{person_name} · {summary}"),
                    ))
                    .child(
                        kit::disclosure(
                            id("toggle"),
                            action,
                            open,
                            cx,
                            move |this: &mut Self, window, cx| {
                                this.stop_identity_check_sample(cx);
                                this.cancel_naming(window, cx);
                                this.open_identity_check = (this.open_identity_check.as_ref()
                                    != Some(&person))
                                .then(|| person.clone());
                                cx.notify();
                            },
                        )
                        .accessibility_label(i18n::fmt(
                            Key::ReviewChecksAction,
                            &[("action", action), ("person", &person_name)],
                            cx,
                        )),
                    ),
            )
            .children(open.then(|| {
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .children(group.alert_indices.iter().map(|&index| {
                        self.render_identity_alert(&checks.alerts[index], false, window, cx)
                    }))
                    .children(group.sample_outlier_indices.iter().map(|&index| {
                        self.render_sample_outlier(&checks.sample_outliers[index], false, cx)
                    }))
            }))
    }

    fn render_identity_alert(
        &self,
        check: &IdentityAlert,
        kept: bool,
        window: &gpui::Window,
        cx: &Context<Self>,
    ) -> impl gpui::IntoElement {
        let enabled = self.saving.is_none() && !self.identity.saving;
        let decision = check.decision.clone();
        let meeting = decision.meeting_id.clone();
        let person = &decision.person_id;
        let person_id = decision.person_id.clone();
        let locale = i18n::locale(cx);
        let (profile, closer_profile) =
            self.check_profiles(person, &check.person_name, check.closer_person.as_ref());
        let person_name = profile.text_in(locale);
        let person_name = person_name.as_str();
        let closer = check.closer_person.as_ref().zip(closer_profile.as_ref());
        let fence = check.speaker_fence.clone();
        let prefix = check_prefix(kept, false);
        let key = format!("{prefix}/{meeting}/{}", decision.speaker_id);
        let id = |part: &str| SharedString::from(format!("{key}/{part}"));
        let voice = CheckLabel::Voice(decision.speaker_id, check.meeting_title.clone());
        let label = voice.text_in(locale);
        let heading_label = if kept {
            format!("{person_name} · {label}")
        } else {
            label.clone()
        };
        let name_check = check.clone();
        let name_trigger = button(
            id("name"),
            i18n::t(Key::ReviewName, cx),
            enabled,
            cx,
            move |this: &mut Self, window, cx| {
                this.start_check_naming(name_check.clone(), window, cx);
            },
        )
        .outline()
        .accessibility_label(format!("{} {label}", i18n::t(Key::ReviewName, cx)));

        div()
            .id(id("row"))
            .when(kept, |el| el.role(Role::ListItem))
            .flex()
            .flex_col()
            .gap_1()
            .child(text_line(id("label"), Role::Label, heading_label))
            .child(text_line(
                id("reason"),
                Role::Label,
                similarity_reason(check.recordings_below_floor, check.reference_recordings, cx),
            ))
            .children(closer.map(|(closer, profile)| {
                text_line(
                    id("closer"),
                    Role::Label,
                    closer_reason(&profile.text_in(locale), closer.score, cx),
                )
            }))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .children(
                        check
                            .occurrence_sample
                            .as_ref()
                            .and_then(|src| clip_of(person, src))
                            .map(|clip| {
                                self.check_sample(
                                    id("occurrence"),
                                    i18n::t(Key::ReviewCheckPlay, cx),
                                    clip,
                                    cx,
                                )
                            }),
                    )
                    .children(
                        check
                            .reference_clip
                            .clone()
                            .or_else(|| clip_of(person, &check.reference_sample))
                            .map(|clip| {
                                self.check_sample(
                                    id("reference"),
                                    i18n::t(Key::ReviewCheckCompare, cx),
                                    clip,
                                    cx,
                                )
                            }),
                    )
                    .children(closer.map(|(closer, target)| {
                        let decision = decision.clone();
                        let fence = fence.clone();
                        let meeting_title = check.meeting_title.clone();
                        let target_id = closer.person_id.as_str().to_owned();
                        let picked_name = target.clone();
                        let target_name = target.text_in(locale);
                        let aria = i18n::fmt(
                            Key::ReviewChangeVoice,
                            &[("target_name", &target_name), ("label", &label)],
                            cx,
                        );
                        button(
                            id("change-closer"),
                            i18n::fmt(Key::ReviewChangeTo, &[("target_name", &target_name)], cx),
                            enabled,
                            cx,
                            move |this: &mut Self, window, cx| {
                                this.rename_identity_check(
                                    decision.clone(),
                                    fence.clone(),
                                    meeting_title.clone(),
                                    target_id.clone(),
                                    picked_name.clone(),
                                    window,
                                    cx,
                                );
                            },
                        )
                        .outline()
                        .accessibility_label(aria)
                    }))
                    .child(self.check_naming_trigger(&decision, name_trigger, window, cx))
                    .child({
                        let decision = decision.clone();
                        let fence = fence.clone();
                        let profile = profile.clone();
                        let voice = voice.clone();
                        let aria = i18n::fmt(
                            Key::ReviewRemoveConfirmation,
                            &[("person_name", person_name), ("label", &label)],
                            cx,
                        );
                        button(
                            id("not-person"),
                            i18n::fmt(Key::ReviewNotPerson, &[("person_name", person_name)], cx),
                            enabled,
                            cx,
                            move |this: &mut Self, window, cx| {
                                this.unconfirm_identity_check(
                                    decision.clone(),
                                    fence.clone(),
                                    profile.clone(),
                                    voice.clone(),
                                    window,
                                    cx,
                                );
                            },
                        )
                        .outline()
                        .accessibility_label(aria)
                    })
                    .child(if kept {
                        let meeting_id = decision.meeting_id.clone();
                        let speaker_id = decision.speaker_id;
                        let label_for_reopen = voice.clone();
                        button(
                            id("reopen"),
                            i18n::t(Key::ReviewReopen, cx),
                            enabled,
                            cx,
                            move |this: &mut Self, window, cx| {
                                this.reopen_identification(
                                    person_id.clone(),
                                    Some(meeting_id.clone()),
                                    Some(speaker_id),
                                    label_for_reopen.clone(),
                                    window,
                                    cx,
                                );
                            },
                        )
                        .outline()
                        .accessibility_label(i18n::fmt(
                            Key::ReviewReopenFor,
                            &[("label", &label)],
                            cx,
                        ))
                    } else {
                        let decision = decision.clone();
                        let label_for_keep = voice.clone();
                        button(
                            id("keep"),
                            i18n::t(Key::ReviewKeepId, cx),
                            enabled,
                            cx,
                            move |this: &mut Self, window, cx| {
                                this.keep_identification(
                                    decision.clone(),
                                    label_for_keep.clone(),
                                    window,
                                    cx,
                                );
                            },
                        )
                        .outline()
                        .accessibility_label(i18n::fmt(
                            Key::ReviewKeepFor,
                            &[("label", &label)],
                            cx,
                        ))
                    })
                    .child(
                        button(
                            id("meeting"),
                            i18n::t(Key::ReviewOpenMeeting, cx),
                            enabled,
                            cx,
                            move |this: &mut Self, _, cx| {
                                this.playback.stop(&this.state, cx);
                                this.state.update(cx, |state, cx| {
                                    state.navigate(Route::meeting(meeting.clone()), cx)
                                });
                            },
                        )
                        .link()
                        .accessibility_label(i18n::fmt(
                            Key::ReviewOpenFor,
                            &[("label", &label)],
                            cx,
                        )),
                    ),
            )
    }

    fn render_sample_outlier(
        &self,
        outlier: &SampleOutlier,
        kept: bool,
        cx: &Context<Self>,
    ) -> impl gpui::IntoElement {
        let enabled = self.saving.is_none() && !self.identity.saving;
        let person = &outlier.person_id;
        let person_id = outlier.person_id.clone();
        let locale = i18n::locale(cx);
        let (profile, closer_profile) =
            self.check_profiles(person, &outlier.person_name, outlier.closer_person.as_ref());
        let person_name = profile.text_in(locale);
        let person_name = person_name.as_str();
        let closer = outlier.closer_person.as_ref().zip(closer_profile.as_ref());
        let sample_id = outlier.sample_id.clone();
        let prefix = check_prefix(kept, true);
        let key = format!("{prefix}/{person}/{sample_id}");
        let id = |part: &str| SharedString::from(format!("{key}/{part}"));
        let sample = CheckLabel::Sample {
            kind: outlier.source.kind,
            title: outlier.meeting_title.clone(),
            has_meeting: outlier.source.meeting_id.is_some(),
        };
        let label = sample.text_in(locale);
        let heading_label = if kept {
            format!("{person_name} · {label}")
        } else {
            label.clone()
        };
        let meeting = outlier.source.meeting_id.clone();
        let decision = outlier.decision();
        div()
            .id(id("row"))
            .when(kept, |el| el.role(Role::ListItem))
            .flex()
            .flex_col()
            .gap_1()
            .child(text_line(id("label"), Role::Label, heading_label))
            .child(text_line(
                id("reason"),
                Role::Label,
                similarity_reason(
                    outlier.recordings_below_floor,
                    outlier.reference_recordings,
                    cx,
                ),
            ))
            .children(closer.map(|(closer, profile)| {
                text_line(
                    id("closer"),
                    Role::Label,
                    closer_reason(&profile.text_in(locale), closer.score, cx),
                )
            }))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .children(
                        outlier
                            .source_clip
                            .clone()
                            .or_else(|| clip_of(person, &outlier.source))
                            .map(|clip| {
                                self.check_sample(
                                    id("sample"),
                                    i18n::t(Key::ReviewPlay, cx),
                                    clip,
                                    cx,
                                )
                            }),
                    )
                    .children(
                        outlier
                            .reference_clip
                            .clone()
                            .or_else(|| clip_of(person, &outlier.reference_sample))
                            .map(|clip| {
                                self.check_sample(
                                    id("reference"),
                                    i18n::t(Key::ReviewCheckCompare, cx),
                                    clip,
                                    cx,
                                )
                            }),
                    )
                    .child(if kept {
                        let reopen_person = person_id.clone();
                        let reopen_sample = sample_id.clone();
                        let reopen_label = sample.clone();
                        let aria = i18n::fmt(
                            Key::ReviewReopenSample,
                            &[("label", &label), ("person_name", person_name)],
                            cx,
                        );
                        button(
                            id("reopen"),
                            i18n::t(Key::ReviewReopen, cx),
                            enabled,
                            cx,
                            move |this: &mut Self, window, cx| {
                                this.reopen_sample_outlier(
                                    reopen_person.clone(),
                                    reopen_sample.clone(),
                                    reopen_label.clone(),
                                    window,
                                    cx,
                                );
                            },
                        )
                        .outline()
                        .accessibility_label(aria)
                    } else {
                        let keep_label = sample.clone();
                        let aria = i18n::fmt(
                            Key::ReviewKeepSampleFor,
                            &[("label", &label), ("person_name", person_name)],
                            cx,
                        );
                        button(
                            id("keep"),
                            i18n::t(Key::ReviewKeepSample, cx),
                            enabled,
                            cx,
                            move |this: &mut Self, window, cx| {
                                this.keep_outlier_sample(
                                    decision.clone(),
                                    keep_label.clone(),
                                    window,
                                    cx,
                                );
                            },
                        )
                        .outline()
                        .accessibility_label(aria)
                    })
                    .child({
                        let person_id = person_id.clone();
                        let sample_id = sample_id.clone();
                        let profile = profile.clone();
                        let aria = i18n::fmt(
                            Key::ReviewRemoveSampleFor,
                            &[("label", &label), ("person_name", person_name)],
                            cx,
                        );
                        button(
                            id("remove"),
                            i18n::t(Key::ReviewRemoveSample, cx),
                            enabled,
                            cx,
                            move |this: &mut Self, window, cx| {
                                this.remove_outlier_sample(
                                    person_id.clone(),
                                    sample_id.clone(),
                                    profile.clone(),
                                    window,
                                    cx,
                                );
                            },
                        )
                        .outline()
                        .accessibility_label(aria)
                    })
                    .child(
                        button(
                            id("person"),
                            i18n::t(Key::ReviewOpenPerson, cx),
                            enabled,
                            cx,
                            move |this: &mut Self, _, cx| {
                                this.playback.stop(&this.state, cx);
                                this.state.update(cx, |state, cx| {
                                    state.navigate(
                                        Route::People {
                                            person: Some(person_id.clone()),
                                        },
                                        cx,
                                    )
                                });
                            },
                        )
                        .link()
                        .accessibility_label(i18n::fmt(
                            Key::ReviewOpenPersonFor,
                            &[("person_name", person_name)],
                            cx,
                        )),
                    )
                    .children(meeting.map(|meeting_id| {
                        button(
                            id("meeting"),
                            i18n::t(Key::ReviewOpenMeeting, cx),
                            enabled,
                            cx,
                            move |this: &mut Self, _, cx| {
                                this.playback.stop(&this.state, cx);
                                this.state.update(cx, |state, cx| {
                                    state.navigate(Route::meeting(meeting_id.clone()), cx)
                                });
                            },
                        )
                        .link()
                        .accessibility_label(i18n::fmt(
                            Key::ReviewOpenFor,
                            &[("label", &label)],
                            cx,
                        ))
                    })),
            )
    }
}
