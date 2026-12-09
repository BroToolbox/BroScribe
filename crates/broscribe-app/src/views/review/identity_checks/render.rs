use gpui::IntoElement as _;

use super::*;

impl ReviewView {
    pub(in crate::views::review) fn render_identity_checks(
        &self,
        window: &gpui::Window,
        cx: &Context<Self>,
    ) -> Option<Div> {
        let checks = match self.identity_checks.as_ref()? {
            Ok(checks) if !checks.groups.is_empty() || checks.unreadable_meetings > 0 => checks,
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
                    Some(checks.alerts.len()),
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
                            |this, ix, _, cx| {
                                let Some(Ok(checks)) = this.identity_checks.as_ref() else {
                                    return div().into_any_element();
                                };
                                this.render_identity_group(&checks.groups[ix], &checks.alerts, cx)
                                    .into_any_element()
                            },
                        ))
                })),
        )
    }

    fn render_identity_group(
        &self,
        group: &IdentityCheckGroup,
        alerts: &[IdentityAlert],
        cx: &Context<Self>,
    ) -> impl gpui::IntoElement {
        let person = group.person_id.clone();
        let open = self.open_identity_check.as_ref() == Some(&person);
        let action = if open { "Hide checks" } else { "Show checks" };
        let id = |part: &str| SharedString::from(format!("identity-check-{part}/{person}"));
        let meetings = count(
            group.meeting_count as u64,
            "meeting to double-check",
            "meetings to double-check",
        );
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
                        format!("{} · {meetings}", group.person_name),
                    ))
                    .child(
                        kit::disclosure(
                            id("toggle"),
                            action,
                            open,
                            cx,
                            move |this: &mut Self, _, cx| {
                                this.stop_identity_check_sample(cx);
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
                div().flex().flex_col().gap_2().children(
                    group
                        .alert_indices
                        .iter()
                        .map(|&index| self.render_identity_alert(&alerts[index], cx)),
                )
            }))
    }

    fn render_identity_alert(&self, check: &IdentityAlert, cx: &Context<Self>) -> Div {
        let enabled = self.saving.is_none() && !self.identity.saving;
        let decision = check.decision.clone();
        let meeting = decision.meeting_id.clone();
        let person = &decision.person_id;
        let key = format!("identity-check/{meeting}/{}", decision.speaker_id);
        let id = |part: &str| SharedString::from(format!("{key}/{part}"));
        let label = label_of(decision.speaker_id, check.meeting_title.as_deref());
        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(text_line(id("label"), Role::Label, label.clone()))
            .child(text_line(
                id("reason"),
                Role::Label,
                format!(
                    "Voice similarity was low against {} of {} reference recordings.",
                    check.recordings_below_floor, check.reference_recordings
                ),
            ))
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
                    .child(
                        button(
                            id("keep"),
                            "Keep identification",
                            enabled,
                            cx,
                            move |this: &mut Self, _, cx| {
                                this.keep_identification(decision.clone(), cx)
                            },
                        )
                        .outline()
                        .accessibility_label(format!("Keep identification for {label}")),
                    )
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
}
