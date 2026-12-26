//! Review page layout and secondary sections. The route and queue state live in ReviewView.
mod list;
mod row;

use super::*;
pub(super) use list::{QueueSection, RowStops, VIRTUAL_QUEUE_MIN};

const COMPACT_WIDTH_REM: f32 = 42.;

pub(crate) fn render(view: Option<&Entity<ReviewView>>) -> gpui::AnyElement {
    div().size_full().children(view.cloned()).into_any_element()
}

/// The focused mode currently shares Review's entity and identity session.
pub(crate) fn render_identify(view: Option<&Entity<ReviewView>>) -> AnyElement {
    render(view)
}

impl ReviewView {
    /// What the last decision did, including Undo for a dismissal.
    pub(super) fn render_activity(
        &self,
        window: &Window,
        cx: &Context<Self>,
    ) -> Option<gpui::Stateful<gpui::Div>> {
        let restoring = self
            .saving
            .as_ref()
            .is_some_and(|(_, decision)| *decision == Decision::Undo);
        let undo = if restoring {
            Some(
                button(
                    "review-undo",
                    Decision::Undo.label(true, cx),
                    false,
                    cx,
                    |_, _, _| {},
                )
                .small()
                .outline()
                .tab_stop(false),
            )
        } else {
            self.undo.as_ref().map(|undo| {
                let generation = undo.generation;
                button(
                    "review-undo",
                    i18n::t(Key::MenuEditUndo, cx),
                    self.saving.is_none() && !self.identity.saving,
                    cx,
                    move |this: &mut Self, window, cx| {
                        this.undo_shown(generation, cx);
                        this.focus_selected_list(window, cx);
                    },
                )
                .small()
                .outline()
                .accessibility_label(i18n::fmt(
                    Key::ReviewUndoReturn,
                    &[(
                        "voice",
                        &undo.group.as_ref().map_or_else(
                            || voice_in(undo.key.1, undo.meeting_title.as_deref(), cx),
                            |group| i18n::plural(PluralKey::ReviewVoices, group.len() as u64, cx),
                        ),
                    )],
                    cx,
                ))
                .children(Kbd::binding_for_action_in(
                    &Undo,
                    &self.focus_handle,
                    window,
                ))
            })
        };
        if !(self.message.is_some() || self.identity.saving || undo.is_some()) {
            return None;
        }
        Some(
            div()
                .id("review-activity")
                .role(Role::Group)
                .aria_label(i18n::t(Key::ReviewActivity, cx))
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_2()
                        .when(self.identity.saving, |el| {
                            el.child(kit::status_line(
                                "identity-saving",
                                StatusKind::Pending,
                                i18n::t(Key::ReviewSaving, cx),
                                cx,
                            ))
                        })
                        .children(self.message.as_ref().map(|message| {
                            let words = message.text_in(i18n::locale(cx)).to_owned();
                            kit::status_line("review-message", self.message_kind, words, cx)
                        }))
                        .when(restoring, |el| {
                            el.child(kit::status_line(
                                "review-undo-pending",
                                StatusKind::Pending,
                                i18n::t(Key::ReviewSaving, cx),
                                cx,
                            ))
                        })
                        .children(undo),
                ),
        )
    }

    pub(super) fn render_review_recheck(
        &self,
        cx: &Context<Self>,
    ) -> Option<(StatusKind, gpui::Stateful<gpui::Div>)> {
        let shown = self.recheck(cx)?;
        let status = self.state.read(cx).recheck().status.as_ref();
        let phase = learning::recheck_phase(status, None);
        let placement = if shown.failure.is_some() {
            StatusKind::Failed
        } else {
            phase
        };
        Some((
            placement,
            learning::render_recheck(
                "review-recheck",
                RecheckText {
                    outcome: shown.outcome,
                    lines: shown.lines,
                    links: shown.links,
                },
                shown.failure,
                phase,
                &self.state,
                |this: &mut Self, window, cx| {
                    this.hide_recheck(cx);
                    this.focus_selected_list(window, cx);
                },
                cx,
            )
            .border_0()
            .p_0()
            .when(
                placement == StatusKind::Done || self.focus.is_none(),
                |notice| {
                    notice
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap_x(kit::SPACE_2)
                        .debug_selector(|| "review-recheck".into())
                },
            ),
        ))
    }

    fn render_live(&self, window: &Window, cx: &Context<Self>) -> Option<AnyElement> {
        if self.live.is_empty() {
            return None;
        }
        let rows = self.list_rows(
            &self.live_list,
            (self.live.len(), RowStops::Every),
            window,
            cx,
            |this, ix, _, cx| this.render_live_row(ix, cx).into_any_element(),
        );
        Some(
            div()
                .id("review-live")
                .role(Role::Group)
                .aria_label(i18n::t(Key::ReviewLive, cx))
                .flex()
                .flex_col()
                .gap_1()
                .p(kit::SPACE_3)
                .child(crate::ui::heading(
                    "review-live-heading",
                    i18n::fmt(
                        Key::ReviewLiveHeading,
                        &[("count", &count_text(self.live.len(), cx))],
                        cx,
                    ),
                ))
                .on_key_down(cx.listener(|this, event, _, cx| {
                    let list = this.live_list.clone();
                    this.secondary_list_keys(&list, event, cx);
                }))
                .children(rows)
                .into_any_element(),
        )
    }

    fn render_live_row(&self, ix: usize, cx: &Context<Self>) -> impl IntoElement {
        let meeting = &self.live[ix];
        let id = meeting.meeting_id.clone();
        let title = title_or_untitled(meeting.title.as_deref(), cx);
        let names = i18n::plural(PluralKey::ReviewLiveCount, meeting.items.len() as u64, cx);
        let header = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .px_3()
            .py_2()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(
                        crate::ui::text_line(
                            ("review-live-label", ix),
                            Role::Label,
                            title.to_owned(),
                        )
                        .text_role(TextRole::Label)
                        .font_weight(FontWeight::MEDIUM),
                    )
                    .child(
                        crate::ui::text_line(
                            ("review-live-caption", ix),
                            Role::Label,
                            format!(
                                "{names} · {}",
                                crate::ui::format::local_date_in(
                                    i18n::locale(cx),
                                    &meeting.started_at
                                )
                            ),
                        )
                        .text_role(TextRole::Caption)
                        .text_color(cx.theme().muted_foreground),
                    ),
            )
            .child(
                button(
                    ("review-live-open", ix),
                    i18n::t(Key::ReviewLiveOpen, cx),
                    true,
                    cx,
                    move |this: &mut Self, _, cx| {
                        this.state
                            .update(cx, |state, cx| state.open_meeting(id.clone(), cx));
                    },
                )
                .outline()
                .small()
                .accessibility_label(i18n::fmt(Key::ReviewLiveOpenTitle, &[("title", title)], cx))
                .tooltip(i18n::t(Key::ReviewLiveHint, cx)),
            );
        div()
            .id(("review-live-row", ix))
            .flex()
            .flex_col()
            .gap(kit::SPACE_2)
            .child(header)
            .children(
                meeting
                    .items
                    .iter()
                    .enumerate()
                    .map(|(at, item)| self.render_live_conflict(meeting, item, at, cx)),
            )
    }

    fn render_quality(&self, window: &Window, cx: &Context<Self>) -> Option<AnyElement> {
        if self.without_transcript.is_empty() {
            return None;
        }
        let total = self
            .without_transcript
            .iter()
            .map(|entry| entry.item.talk_s)
            .sum::<f64>();
        let heading = i18n::fmt(
            Key::ReviewWithoutHeading,
            &[
                ("count", &count_text(self.without_transcript.len(), cx)),
                ("duration", &duration(total, false, cx)),
            ],
            cx,
        );
        Some(
            div()
                .id("review-quality")
                .role(Role::Group)
                .aria_label(i18n::t(Key::ReviewWithout, cx))
                .flex()
                .flex_col()
                .gap_1()
                .pt_3()
                .child(
                    div()
                        .id("review-quality-heading")
                        .role(Role::Heading)
                        .aria_label(heading.clone())
                        .aria_level(2)
                        .child(
                            kit::disclosure(
                                "review-quality-toggle",
                                heading,
                                self.show_without_transcript,
                                cx,
                                |this, _, cx| {
                                    this.show_without_transcript = !this.show_without_transcript;
                                    cx.notify();
                                },
                            )
                            .debug_selector(|| "review-quality-toggle".into()),
                        ),
                )
                .when(self.show_without_transcript, |section| {
                    section
                        .child(
                            crate::ui::text_line(
                                "review-coverage-hint",
                                Role::Label,
                                i18n::t(Key::ReviewWithoutHint, cx),
                            )
                            .text_role(TextRole::Caption)
                            .text_color(cx.theme().muted_foreground),
                        )
                        .child(
                            div()
                                .id("review-quality-list")
                                .role(Role::List)
                                .aria_label(i18n::t(Key::ReviewWithout, cx))
                                .on_key_down(cx.listener(|this, event, _, cx| {
                                    let list = this.coverage_list.clone();
                                    this.secondary_list_keys(&list, event, cx);
                                }))
                                .children(self.list_rows(
                                    &self.coverage_list,
                                    (self.without_transcript.len(), RowStops::Every),
                                    window,
                                    cx,
                                    |this, ix, _, cx| {
                                        this.render_quality_row(ix, cx).into_any_element()
                                    },
                                )),
                        )
                })
                .into_any_element(),
        )
    }
    fn render_quality_row(&self, ix: usize, cx: &Context<Self>) -> impl IntoElement {
        let entry = &self.without_transcript[ix];
        let id = entry.item.meeting_id.clone();
        let talk = entry.item.talk_s;
        let label = voice_label(&entry.item, cx);
        div()
            .id(("review-quality-speaker", ix))
            .role(Role::ListItem)
            .aria_label(format!("{label} · {}", duration(talk, true, cx)))
            .flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .px_3()
            .py_2()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                div()
                    .text_role(TextRole::Body)
                    .child(format!("{label} · {}", duration(talk, false, cx))),
            )
            .child(
                button(
                    ("review-quality-open", ix),
                    i18n::t(Key::ReviewOpenMeeting, cx),
                    true,
                    cx,
                    move |this: &mut Self, _, cx| {
                        this.state
                            .update(cx, |state, cx| state.open_meeting(id.clone(), cx));
                    },
                )
                .outline()
                .small()
                .accessibility_label(i18n::fmt(
                    Key::ReviewOpenFor,
                    &[("label", &label)],
                    cx,
                )),
            )
    }
}

impl Focusable for ReviewView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.selected_list_focus().clone()
    }
}

impl Render for ReviewView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let upgrade = self.state.read(cx).index_upgrade();
        let upgrade_status = match upgrade.failure_in(i18n::locale(cx)) {
            Some(error) => Some(
                kit::retry_line("review-index-upgrade", error, cx, |this, _, cx| {
                    this.state
                        .update(cx, |state, cx| state.check_index_upgrade(cx));
                })
                .into_any_element(),
            ),
            None => upgrade.progress_key().map(|key| {
                let words = i18n::t(key, cx);
                kit::status_line("review-index-upgrade", StatusKind::Pending, words, cx)
                    .into_any_element()
            }),
        };
        if let Some(status) = upgrade_status {
            return div()
                .id("review")
                .role(Role::Main)
                .aria_label(i18n::t(Key::ShortcutsGroupReviewQueue, cx))
                .track_focus(self.selected_list_focus())
                .p_4()
                .child(status)
                .into_any_element();
        }
        if self.focus.is_some() {
            return self.render_focus(window, cx).into_any_element();
        }
        if let Some((picker_focus, popover)) = self.stale_naming_popover.take()
            && (popover.contains_focused(window, cx)
                || picker_focus.contains_focused(window, cx)
                || window.focused(cx).is_none())
        {
            let fallback = self.selected_list_focus().clone();
            let prior_focus = window.focused(cx);
            window.defer(cx, move |window, cx| {
                let current = window.focused(cx);
                if current.is_none() || current == prior_focus {
                    popover.dismiss_detached(&fallback, window, cx);
                } else {
                    popover.dismiss(window, cx);
                }
            });
        }
        if std::mem::take(&mut self.reveal_selection) {
            let view = cx.weak_entity();
            window.defer(cx, move |_, cx| {
                let _ = view.update(cx, |view, cx| view.reveal_laid_out_selection(cx));
            });
        }
        // The dismissal banner applies to all tabs, including duplicates,
        // which have no speaker list. Never fall through to an older edit.
        let dismissal = self.undo.as_ref().map(|undo| undo.generation);
        let undo = self
            .identity
            .can_replay(false)
            .then(|| self.replay_target(false))
            .flatten();
        let redo = self.replay_target(true);
        div()
            .id("review")
            .role(Role::Main)
            .aria_label(i18n::t(Key::ShortcutsGroupReviewQueue, cx))
            .on_action(cx.listener(move |this, _: &Undo, window, cx| {
                if this.naming.is_some() || this.check_naming.is_some() {
                    cx.propagate();
                } else if let Some(generation) = dismissal {
                    this.undo_shown(generation, cx);
                    this.focus_selected_list(window, cx);
                    cx.stop_propagation();
                } else if let Some(target) = &undo
                    && this.undo.is_none()
                {
                    this.replay_shown(false, target, cx);
                } else {
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(move |this, _: &Redo, _, cx| {
                if let Some(target) = &redo
                    && this.naming.is_none()
                    && this.check_naming.is_none()
                {
                    this.replay_shown(true, target, cx);
                } else {
                    cx.propagate();
                }
            }))
            .size_full()
            .flex()
            .flex_col()
            .text_color(cx.theme().foreground)
            .child(self.render_header(window, cx))
            .children(
                self.render_activity(window, cx)
                    .map(|row| row.px(kit::SPACE_4).pt(kit::SPACE_2)),
            )
            .child(
                kit::scroll_y("review-scroll")
                    .track_scroll(&self.scroll)
                    .debug_selector(|| "review-scroll".into())
                    .role(Role::Group)
                    .aria_label(i18n::t(Key::ReviewDecisions, cx))
                    .flex_1()
                    .min_h_0()
                    .px(kit::SPACE_4)
                    .child(
                        div()
                            .w_full()
                            .max_w(gpui::rems(46.))
                            .mx_auto()
                            .py(kit::SPACE_4)
                            .flex()
                            .flex_col()
                            .gap(kit::SPACE_3)
                            .child(self.render_summary(cx))
                            .children(self.render_pending_merge(cx).map(kit::focus_target))
                            .children(
                                self.render_review_recheck(cx)
                                    .map(|(_, notice)| kit::focus_target(notice)),
                            )
                            .child(self.render_tab(window, cx))
                            .child(
                                kit::desk_card("review-history-card", cx)
                                    .child(kit::focus_target(self.render_identity_history(cx))),
                            ),
                    ),
            )
            .children(self.row_popup.as_ref().map(|p| p.render()))
            .into_any_element()
    }
}

impl ReviewView {
    fn render_header(&self, window: &Window, cx: &Context<Self>) -> impl IntoElement {
        let compact = window.viewport_size().width / window.rem_size() < COMPACT_WIDTH_REM;
        let options = [
            (ReviewTab::Identify, Key::ReviewIdentify),
            (ReviewTab::Dismissed, Key::ReviewDismissed),
            (ReviewTab::Duplicates, Key::ReviewDuplicates),
        ];
        let tabs = kit::tabs_with_content(
            "review-tabs",
            i18n::t(Key::NavReview, cx),
            options.map(|(tab, key)| {
                let name = i18n::t(key, cx);
                let count = count_text(self.tab_count(tab), cx);
                let label = format!("{name} ({count})");
                let content = div()
                    .flex()
                    .flex_none()
                    .items_baseline()
                    .whitespace_nowrap()
                    .gap(kit::SPACE_1)
                    .text_role(if compact {
                        TextRole::Caption
                    } else {
                        TextRole::Label
                    })
                    .child(name)
                    .child(div().text_role(TextRole::Caption).child(count));
                (content, label.into())
            }),
            self.tab as usize,
            cx.listener(move |this, ix: &usize, window, cx| {
                this.open_tab(options[*ix].0, window, cx);
            }),
            cx,
        );
        let start = kit::design_button(
            "review-start-identifying",
            i18n::t(Key::ReviewStart, cx),
            kit::ActionStyle {
                variant: if self.identity.snapshot.pending.is_some()
                    || self.identity.identify.is_some()
                    || (self.tab == ReviewTab::Identify
                        && self
                            .rows
                            .get(self.selected)
                            .is_some_and(|row| accept_target(&row.entry.item).is_some()))
                {
                    kit::ActionVariant::Outline
                } else {
                    kit::ActionVariant::Primary
                },
                size: kit::ActionSize::Small,
                disabled_reason: (self.saving.is_some() || self.identity.saving)
                    .then(|| i18n::t(Key::ReviewWait, cx).into()),
                ..Default::default()
            },
            cx,
            |this: &mut Self, _, cx| {
                this.state
                    .update(cx, |state, cx| state.open_identify(None, cx));
            },
        );
        div()
            .id("review-header")
            .role(Role::Group)
            .aria_label(i18n::t(Key::ReviewControls, cx))
            .flex()
            .flex_none()
            .flex_wrap()
            .items_center()
            .gap(kit::SPACE_2)
            .px(if compact { kit::SPACE_2 } else { kit::SPACE_4 })
            .py(kit::SPACE_2)
            .border_b_1()
            .border_color(cx.theme().border)
            .when(!self.embedded, |el| {
                el.child(title(
                    "review-title",
                    i18n::t(Key::ShortcutsGroupReviewQueue, cx),
                ))
            })
            .child(div().max_w_full().flex_shrink_0().child(tabs))
            .child(
                div()
                    .ml_auto()
                    .flex()
                    .flex_wrap()
                    .gap(kit::SPACE_2)
                    .items_center()
                    .child(self.render_history_controls(cx))
                    .when(self.primary_len > 0, |row| row.child(start)),
            )
    }

    fn render_summary(&self, cx: &Context<Self>) -> impl IntoElement {
        let summary = self.summary_in(i18n::locale(cx));
        let status = if self.error.is_some() || self.identity.snapshot.group_error.is_some() {
            kit::retry_line("review-status", summary, cx, |this, _, cx| this.reload(cx))
                .into_any_element()
        } else if self.loading && !self.loaded {
            kit::status_line("review-status", StatusKind::Pending, summary, cx).into_any_element()
        } else {
            crate::ui::text_line("review-status", Role::Status, summary).into_any_element()
        };
        let hint = match self.tab {
            ReviewTab::Identify if self.visible_waiting_len() > 0 => Some(Key::ReviewKeys),
            ReviewTab::Dismissed if !self.dismissed.is_empty() => Some(Key::ReviewRestoreKeys),
            _ => None,
        };
        div()
            .flex()
            .flex_wrap()
            .justify_between()
            .gap(kit::SPACE_2)
            .text_role(TextRole::Caption)
            .text_color(cx.theme().muted_foreground)
            .child(status)
            .children(hint.map(|key| {
                crate::ui::text_line("review-keyboard-help", Role::Label, i18n::t(key, cx))
            }))
    }

    fn render_tab(&self, window: &Window, cx: &Context<Self>) -> AnyElement {
        let ready = self.loaded && self.error.is_none();
        if self.tab == ReviewTab::Duplicates {
            let empty = ready
                && self.tab_count(self.tab) == 0
                && !self.identity.comparing
                && self.identity.manual_merge.is_none()
                && self.identity.snapshot.duplicate_error.is_none();
            return kit::desk_card("review-duplicates-card", cx)
                .role(Role::Group)
                .aria_label(i18n::t(Key::ReviewDuplicates, cx))
                .track_focus(&self.duplicates_focus)
                .child(self.render_duplicates(window, cx))
                .when(empty, |card| {
                    card.child(
                        crate::ui::text_line(
                            "review-no-duplicates",
                            Role::Status,
                            i18n::t(Key::ReviewNoDuplicates, cx),
                        )
                        .p(kit::SPACE_3),
                    )
                })
                .into_any_element();
        }
        let dismissed = self.tab == ReviewTab::Dismissed;
        let (kind, focus, count) = if dismissed {
            (
                QueueSection::Dismissed,
                &self.dismissed_focus,
                self.dismissed.len(),
            )
        } else {
            (QueueSection::Waiting, &self.focus_handle, self.primary_len)
        };
        let rows = self.queue_rows(dismissed, focus.contains_focused(window, cx), window, cx);
        let list = self.review_list(
            rows,
            count > 0,
            kind,
            count == 0 && focus.is_focused(window),
            cx,
        );
        let page = div().flex().flex_col().gap(kit::SPACE_3).child(list);
        if dismissed {
            return page
                .when(ready && count == 0, |page| {
                    page.child(kit::empty_state(
                        "review-dismissed-empty",
                        i18n::t(Key::ReviewNoneDismissed, cx),
                        crate::ui::text_line(
                            "review-dismissed-hint",
                            Role::Label,
                            i18n::t(Key::ReviewDismissedHint, cx),
                        ),
                        false,
                        None,
                        None,
                        cx,
                    ))
                })
                .into_any_element();
        }
        let empty = ready
            && count == 0
            && self.without_transcript.is_empty()
            && self.live.is_empty()
            && !self.has_actionable_identity_checks()
            && self.short_count() == 0
            && self.identity.snapshot.group_error.is_none();
        page.when(empty, |page| {
            page.child(kit::empty_state(
                "review-empty-title",
                i18n::t(Key::ReviewNoneWaiting, cx),
                crate::ui::text_line(
                    "review-empty-hint",
                    Role::Label,
                    i18n::t(Key::ReviewWaitingHint, cx),
                ),
                true,
                None,
                (!self.dismissed.is_empty()).then(|| {
                    button(
                        "review-show-dismissed",
                        i18n::t(Key::ReviewShowDismissed, cx),
                        true,
                        cx,
                        |this: &mut Self, window, cx| {
                            this.open_tab(ReviewTab::Dismissed, window, cx)
                        },
                    )
                    .ghost()
                }),
                cx,
            ))
        })
        .children(
            self.render_short(window, cx)
                .map(|short| kit::desk_card("review-short-card", cx).child(short)),
        )
        .children(self.render_live(window, cx).map(|live| {
            kit::desk_card("review-conflicts-card", cx)
                .child(
                    kit::card_header(
                        "review-conflicts-heading",
                        i18n::t(Key::ReviewConflicts, cx),
                        None,
                        [],
                        cx,
                    )
                    .px(kit::SPACE_3)
                    .pt(kit::SPACE_2),
                )
                .child(live)
        }))
        .children(self.render_quality(window, cx).map(|quality| {
            kit::desk_card("review-quality-card", cx)
                .p(kit::SPACE_3)
                .child(quality)
        }))
        .children(
            self.render_identity_checks(window, cx)
                .map(|checks| kit::desk_card("review-checks-card", cx).child(checks)),
        )
        .into_any_element()
    }
}
