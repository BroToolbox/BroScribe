use super::*;

impl ReviewView {
    pub(in crate::views::review) fn render_short(
        &self,
        window: &Window,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        if self.short_count() == 0 {
            return None;
        }
        let open = self.short_limit > 0;
        let toggle = kit::section_disclosure(
            "review-short-toggle",
            i18n::t(Key::ReviewTooShort, cx),
            Some(self.short_count()),
            open,
            cx,
            |this, _, cx| this.toggle_short(cx),
        );

        Some(
            div()
                .id("review-short")
                .role(Role::Group)
                .aria_label(i18n::t(Key::ReviewTooShort, cx))
                .flex()
                .flex_col()
                .gap(kit::SPACE_2)
                .child(div().flex().p(kit::SPACE_3).child(toggle))
                .when(open, |section| {
                    let end = self.visible_waiting_len();
                    let focused = self.short_focus.contains_focused(window, cx);
                    let stops = super::super::render::RowStops::Selected(
                        self.selected
                            .checked_sub(self.primary_len)
                            .filter(|_| self.selected < end),
                    );
                    let rows = self.list_rows(
                        &self.short_list,
                        (end - self.primary_len, stops),
                        window,
                        cx,
                        move |this, offset, window, cx| {
                            let ix = this.primary_len + offset;
                            this.render_waiting(ix, &this.rows[ix], focused, window, cx)
                                .into_any_element()
                        },
                    );
                    let enabled = !self.loading && self.saving.is_none() && !self.identity.saving;
                    section
                        .child(
                            div()
                                .px_3()
                                .flex()
                                .flex_col()
                                .gap_2()
                                .child(
                                    crate::ui::text_line(
                                        "review-short-explanation",
                                        Role::Label,
                                        i18n::t(Key::ReviewShortHelp, cx),
                                    )
                                    .text_role(TextRole::Body),
                                )
                                .child(
                                    div().child(
                                        button(
                                            "review-short-dismiss-all",
                                            i18n::t(Key::ReviewDismissAll, cx),
                                            enabled,
                                            cx,
                                            Self::offer_short_dismissal,
                                        )
                                        .outline()
                                        .track_focus(&self.short_action_focus),
                                    ),
                                ),
                        )
                        .child(self.review_list(
                            rows,
                            end > self.primary_len,
                            super::super::render::QueueSection::Short,
                            false,
                            cx,
                        ))
                        .when(end < self.rows.len(), |section| {
                            section.child(
                                div().px_3().child(kit::focus_target(
                                    button(
                                        "review-short-more",
                                        i18n::t(Key::ReviewShortMore, cx),
                                        true,
                                        cx,
                                        |this: &mut Self, window, cx| {
                                            let first_new = this.visible_waiting_len();
                                            this.short_limit += SHORT_PAGE;
                                            this.select(first_new, cx);
                                            this.focus_selected_list(window, cx);
                                        },
                                    )
                                    .outline(),
                                )),
                            )
                        })
                })
                .into_any_element(),
        )
    }
}

pub(super) fn short_confirmation(
    preview: &ops::ShortReviewPreview,
    success_focus: FocusHandle,
    cx: &App,
) -> kit::ConfirmSpec {
    let mut spec = kit::ConfirmSpec::new(
        kit::confirm_line(
            "review-short-confirm-title",
            i18n::t(Key::ReviewShortTitle, cx),
        ),
        "review-short-confirm-body",
        "review-short-confirm-footer",
        "review-short-cancel",
        kit::confirm_line(
            "review-short-confirm-action",
            i18n::t(Key::ReviewDismissAll, cx),
        ),
    );
    spec.irreversible = false;
    spec.success_focus = Some(success_focus);
    spec.changes.push(kit::confirm_line(
        "review-short-confirm-count",
        i18n::fmt(
            Key::ReviewShortCount,
            &[
                (
                    "voices",
                    &i18n::plural(PluralKey::ReviewVoices, preview.voices as u64, cx),
                ),
                (
                    "meetings",
                    &i18n::plural(PluralKey::ReviewMeetings, preview.meetings as u64, cx),
                ),
            ],
            cx,
        ),
    ));
    if preview.recordings.is_empty() {
        spec.changes.push(kit::confirm_line(
            "review-short-confirm-holds",
            i18n::t(Key::ReviewShortZero, cx),
        ));
    } else {
        let recordings = preview.recordings.len() as u64;
        let mut times = BTreeMap::new();
        for recording in &preview.recordings {
            *times.entry(recording.eligible_after_s).or_insert(0u64) += 1;
        }
        spec.changes.push(kit::confirm_line(
            "review-short-confirm-holds",
            i18n::plural(PluralKey::ReviewHolds, recordings, cx),
        ));
        for (ix, (seconds, n)) in times.into_iter().enumerate() {
            let delay = if seconds % 60 == 0 {
                i18n::plural(PluralKey::FormatMinutes, (seconds / 60) as u64, cx)
            } else {
                crate::ui::format::spoken_seconds_in(i18n::locale(cx), seconds as u64)
            };
            spec.changes.push(kit::confirm_line(
                ("review-short-confirm-grace", ix),
                i18n::fmt_plural(PluralKey::ReviewGrace, n, &[("delay", &delay)], cx),
            ));
        }
        spec.caveat = Some(kit::confirm_line(
            "review-short-confirm-audio",
            i18n::t(Key::ReviewShortCaveat, cx),
        ));
    }
    spec
}
