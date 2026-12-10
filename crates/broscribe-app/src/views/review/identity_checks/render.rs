use gpui::IntoElement as _;

use super::*;

fn group_summary(group: &IdentityCheckGroup) -> String {
    let mut parts = Vec::new();
    if group.meeting_count > 0 {
        parts.push(count(group.meeting_count as u64, "meeting", "meetings"));
    }
    if !group.sample_outlier_indices.is_empty() {
        parts.push(count(
            group.sample_outlier_indices.len() as u64,
            "voice sample",
            "voice samples",
        ));
    }
    format!("{} to double-check", parts.join(" and "))
}

fn similarity_reason(below: usize, total: usize) -> String {
    format!(
        "Voice similarity was low against {below} of {}.",
        count(total as u64, "reference recording", "reference recordings")
    )
}

impl ReviewView {
    pub(in crate::views::review) fn render_identity_checks(
        &self,
        window: &gpui::Window,
        cx: &Context<Self>,
    ) -> Option<Div> {
        let checks = match self.identity_checks.as_ref()? {
            Ok(checks)
                if !checks.groups.is_empty()
                    || checks.unreadable_meetings > 0
                    || !checks.kept.is_empty() =>
            {
                checks
            }
            Ok(_) => return None,
            Err(error) => {
                return Some(div().px_3().child(kit::retry_line(
                    "identity-checks-error",
                    failure_text("Couldn't check confirmed identifications.", error, ""),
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
        let kept_count = checks.kept.len();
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
                    "To double-check",
                    (active_total > 0).then_some(active_total),
                    [],
                    cx,
                ))
                .children((checks.unreadable_meetings > 0).then(|| {
                    kit::status_line(
                        "identity-checks-incomplete",
                        StatusKind::Info,
                        count(
                            checks.unreadable_meetings as u64,
                            "meeting could not be checked",
                            "meetings could not be checked",
                        ),
                        cx,
                    )
                }))
                .children((!checks.groups.is_empty()).then(|| {
                    div()
                        .id("identity-check-groups")
                        .role(Role::List)
                        .aria_label("To double-check")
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
                                this.render_identity_group(
                                    &checks.groups[ix],
                                    &checks.alerts,
                                    &checks.sample_outliers,
                                    window,
                                    cx,
                                )
                                .into_any_element()
                            },
                        ))
                }))
                .children((kept_count > 0).then(|| {
                    let toggle_label = if kept_open {
                        "Hide kept identifications"
                    } else {
                        "Show kept identifications"
                    };
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(
                            kit::disclosure(
                                "identity-checks-kept-toggle",
                                format!("{toggle_label} ({kept_count})"),
                                kept_open,
                                cx,
                                |this: &mut Self, _, cx| {
                                    this.stop_identity_check_sample(cx);
                                    this.show_kept_identity_checks =
                                        !this.show_kept_identity_checks;
                                    cx.notify();
                                },
                            )
                            .accessibility_label(format!("{toggle_label} ({kept_count})")),
                        )
                        .children(kept_open.then(|| {
                            div()
                                .id("identity-check-kept-list")
                                .role(Role::List)
                                .aria_label("Kept identifications")
                                .flex()
                                .flex_col()
                                .gap_2()
                                .children(checks.kept.iter().map(|check| {
                                    self.render_identity_alert(check, true, window, cx)
                                }))
                        }))
                })),
        )
    }

    fn render_identity_group(
        &self,
        group: &IdentityCheckGroup,
        alerts: &[IdentityAlert],
        sample_outliers: &[SampleOutlier],
        window: &gpui::Window,
        cx: &Context<Self>,
    ) -> impl gpui::IntoElement {
        let person = group.person_id.clone();
        let open = self.open_identity_check.as_ref() == Some(&person);
        let action = if open { "Hide checks" } else { "Show checks" };
        let id = |part: &str| SharedString::from(format!("identity-check-{part}/{person}"));
        let summary = group_summary(group);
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
                        format!("{} · {summary}", group.person_name),
                    ))
                    .child(
                        kit::disclosure(
                            id("toggle"),
                            action,
                            open,
                            cx,
                            move |this: &mut Self, _, cx| {
                                this.stop_identity_check_sample(cx);
                                this.end_naming(cx);
                                this.open_identity_check = (this.open_identity_check.as_ref()
                                    != Some(&person))
                                .then(|| person.clone());
                                cx.notify();
                            },
                        )
                        .accessibility_label(format!("{action} for {}", group.person_name)),
                    ),
            )
            .children(open.then(|| {
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .children(group.alert_indices.iter().map(|&index| {
                        self.render_identity_alert(&alerts[index], false, window, cx)
                    }))
                    .children(
                        group
                            .sample_outlier_indices
                            .iter()
                            .map(|&index| self.render_sample_outlier(&sample_outliers[index], cx)),
                    )
            }))
    }

    fn render_identity_alert(
        &self,
        check: &IdentityAlert,
        kept: bool,
        window: &gpui::Window,
        cx: &Context<Self>,
    ) -> Div {
        let enabled = self.saving.is_none() && !self.identity.saving;
        let decision = check.decision.clone();
        let meeting = decision.meeting_id.clone();
        let person = &decision.person_id;
        let person_id = decision.person_id.clone();
        let person_name = check.person_name.clone();
        let namespace = check.speaker_namespace.clone();
        let prefix = if kept {
            "identity-check-kept"
        } else {
            "identity-check"
        };
        let key = format!("{prefix}/{meeting}/{}", decision.speaker_id);
        let id = |part: &str| SharedString::from(format!("{key}/{part}"));
        let label = label_of(decision.speaker_id, check.meeting_title.as_deref());
        let heading_label = if kept {
            format!("{} · {label}", check.person_name)
        } else {
            label.clone()
        };
        let name_check = check.clone();
        let name_trigger = button(
            id("name"),
            "Name…",
            enabled,
            cx,
            move |this: &mut Self, window, cx| {
                this.start_check_naming(name_check.clone(), window, cx);
            },
        )
        .outline()
        .accessibility_label(format!("Name… {label}"));

        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(text_line(id("label"), Role::Label, heading_label))
            .child(text_line(
                id("reason"),
                Role::Label,
                similarity_reason(check.recordings_below_floor, check.reference_recordings),
            ))
            .children(check.closer_person.as_ref().map(|closer| {
                text_line(
                    id("closer"),
                    Role::Label,
                    format!(
                        "Sounds closer to {} · voice {:.2}.",
                        closer.person_name, closer.score
                    ),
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
                                self.check_sample(id("occurrence"), "Play meeting voice", clip, cx)
                            }),
                    )
                    .children(clip_of(person, &check.reference_sample).map(|clip| {
                        self.check_sample(id("reference"), "Play comparison voice", clip, cx)
                    }))
                    .children(check.closer_person.as_ref().map(|closer| {
                        let decision = decision.clone();
                        let namespace = namespace.clone();
                        let label = label.clone();
                        let target_id = closer.person_id.as_str().to_owned();
                        let target_name = closer.person_name.clone();
                        let aria = format!("Change to {target_name}: {label}");
                        button(
                            id("change-closer"),
                            format!("Change to {target_name}"),
                            enabled,
                            cx,
                            move |this: &mut Self, _, cx| {
                                this.rename_identity_check(
                                    decision.clone(),
                                    namespace.clone(),
                                    label.clone(),
                                    target_id.clone(),
                                    target_name.clone(),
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
                        let namespace = namespace.clone();
                        let person_name = person_name.clone();
                        let label = label.clone();
                        let aria = format!("Not {person_name}: remove confirmation for {label}");
                        button(
                            id("not-person"),
                            format!("Not {person_name}"),
                            enabled,
                            cx,
                            move |this: &mut Self, _, cx| {
                                this.unconfirm_identity_check(
                                    decision.clone(),
                                    namespace.clone(),
                                    person_name.clone(),
                                    label.clone(),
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
                        let label_for_reopen = label.clone();
                        button(
                            id("reopen"),
                            "Reopen check",
                            enabled,
                            cx,
                            move |this: &mut Self, _, cx| {
                                this.reopen_identification(
                                    person_id.clone(),
                                    Some(meeting_id.clone()),
                                    Some(speaker_id),
                                    label_for_reopen.clone(),
                                    cx,
                                );
                            },
                        )
                        .outline()
                        .accessibility_label(format!("Reopen check for {label}"))
                    } else {
                        let decision = decision.clone();
                        let label_for_keep = label.clone();
                        button(
                            id("keep"),
                            "Keep identification",
                            enabled,
                            cx,
                            move |this: &mut Self, _, cx| {
                                this.keep_identification(
                                    decision.clone(),
                                    label_for_keep.clone(),
                                    cx,
                                );
                            },
                        )
                        .outline()
                        .accessibility_label(format!("Keep identification for {label}"))
                    })
                    .child(
                        button(
                            id("meeting"),
                            "Open meeting",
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
                        .accessibility_label(format!("Open meeting for {label}")),
                    ),
            )
    }

    fn render_sample_outlier(&self, outlier: &SampleOutlier, cx: &Context<Self>) -> Div {
        let enabled = self.saving.is_none() && !self.identity.saving;
        let person = &outlier.person_id;
        let person_id = outlier.person_id.clone();
        let person_name = outlier.person_name.clone();
        let sample_id = outlier.sample_id.clone();
        let key = format!("identity-check/sample/{person}/{sample_id}");
        let id = |part: &str| SharedString::from(format!("{key}/{part}"));
        let label = outlier_sample_label(outlier);
        let meeting = outlier.source.meeting_id.clone();
        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(text_line(id("label"), Role::Label, label.clone()))
            .child(text_line(
                id("reason"),
                Role::Label,
                similarity_reason(outlier.recordings_below_floor, outlier.reference_recordings),
            ))
            .children(outlier.closer_person.as_ref().map(|closer| {
                text_line(
                    id("closer"),
                    Role::Label,
                    format!(
                        "Sounds closer to {} · voice {:.2}.",
                        closer.person_name, closer.score
                    ),
                )
            }))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .children(
                        clip_of(person, &outlier.source)
                            .map(|clip| self.check_sample(id("sample"), "Play sample", clip, cx)),
                    )
                    .children(clip_of(person, &outlier.reference_sample).map(|clip| {
                        self.check_sample(id("reference"), "Play comparison voice", clip, cx)
                    }))
                    .child({
                        let person_id = person_id.clone();
                        let sample_id = sample_id.clone();
                        let person_name = person_name.clone();
                        let aria = format!("Remove voice sample for {person_name}");
                        button(
                            id("remove"),
                            "Remove sample",
                            enabled,
                            cx,
                            move |this: &mut Self, _, cx| {
                                this.remove_outlier_sample(
                                    person_id.clone(),
                                    sample_id.clone(),
                                    person_name.clone(),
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
                            "Open person",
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
                        .accessibility_label(format!("Open person: {person_name}")),
                    )
                    .children(meeting.map(|meeting_id| {
                        button(
                            id("meeting"),
                            "Open meeting",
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
                        .accessibility_label(format!("Open meeting for {label}"))
                    })),
            )
    }
}
