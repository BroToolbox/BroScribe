use super::*;
use crate::ui::kit::{InSet as _, SetSize as _};
use crate::views::speaker_review::{SampleButtons, SamplePresentation};
use gpui::base::TestTextExt as _;

impl ReviewView {
    fn decision_button(
        &self,
        id: (&'static str, usize),
        decision: Decision,
        row: (&RowKey, &str, Option<&Arc<SpeakerFence>>),
        cx: &Context<Self>,
        apply: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) -> Button {
        let (key, target, fence) = row;
        let saving = self
            .saving
            .as_ref()
            .is_some_and(|(owner, action)| owner == key && *action == decision);
        let key = key.clone();
        let fence = fence.cloned();
        let dismissed = decision == Decision::Restore;
        let snapshot = self.displayed_snapshot();
        let selection = self.preview_voice_count(&key, decision);
        let label = selection.filter(|_| !saving).map_or_else(
            || match decision {
                Decision::Accept if !saving => "Confirm".into(),
                Decision::Reject if !saving => "Not this person".into(),
                _ => decision.label(saving).to_owned(),
            },
            |count| {
                format!(
                    "{} · {} selected",
                    decision.label(false),
                    crate::ui::format::count(count as u64, "voice", "voices"),
                )
            },
        );
        button(
            id,
            "",
            fence.is_some() && self.saving.is_none() && selection != Some(0),
            cx,
            move |this, window, cx| {
                if !this.require_displayed_snapshot(snapshot, cx) {
                    return;
                }
                this.activate_queue(dismissed, cx);
                if !this.select_in_tab(&key, cx) {
                    return;
                }
                let current = if this.show_dismissed {
                    &this.dismissed[this.dismissed_selection].fence
                } else {
                    &this.rows[this.selected].fence
                };
                if current == &fence {
                    if decision != Decision::Name {
                        this.focus_selected_list(window, cx);
                    }
                    apply(this, window, cx);
                } else {
                    this.message_kind = StatusKind::Attention;
                    this.message =
                        Some("The speaker changed. Review the row and try again.".into());
                    cx.notify();
                }
            },
        )
        .small()
        .accessibility_label(format!("{label} {target}"))
        .child(
            div()
                .text_role(TextRole::Caption)
                .child(label.clone())
                .test_text(label),
        )
    }

    fn preview_voice_count(&self, key: &RowKey, decision: Decision) -> Option<usize> {
        if matches!(decision, Decision::Reject | Decision::Dismiss) {
            self.identification_for(key)
                .map(|preview| preview.selected().count())
        } else {
            None
        }
    }

    fn waiting_actions(
        &self,
        ix: usize,
        row: &ReviewRow,
        window: &Window,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let item = &row.entry.item;
        let key = row.key();
        let target = speaker_label(item);
        let selected = ix == self.selected;
        let readable = row.fence.is_some();
        let previewing = self.identification_for(&key).is_some();
        let decorate = |button: Button, tooltip: &str, action: &dyn gpui::Action| {
            button
                .tooltip_with_action(
                    if readable {
                        tooltip
                    } else {
                        "Can’t read this meeting"
                    }
                    .to_owned(),
                    action,
                    Some("ReviewQueue"),
                )
                .tab_stop(selected)
        };
        let mut decisions = div().flex().flex_wrap().items_center().gap_2();
        if let Some(person) = accept_target(item) {
            let name = proposal(item).map_or("the suggestion", |(_, name, _)| name);
            let accept = self
                .decision_button(
                    ("review-accept", ix),
                    Decision::Accept,
                    (&key, &target, row.fence.as_ref()),
                    cx,
                    {
                        let key = key.clone();
                        let person = person.clone();
                        move |this, _, cx| this.run(key.clone(), Action::Accept(person.clone()), cx)
                    },
                )
                .outline();
            let reject = self
                .decision_button(
                    ("review-reject", ix),
                    Decision::Reject,
                    (&key, &target, row.fence.as_ref()),
                    cx,
                    {
                        let key = key.clone();
                        let person = person.clone();
                        move |this, _, cx| this.run(key.clone(), Action::Reject(person.clone()), cx)
                    },
                )
                .ghost();
            decisions = decisions
                .child(decorate(
                    accept,
                    &format!(
                        "Accept {name} as {}. BroScribe learns this voice from the speaker’s samples.",
                        speaker_label(item)
                    ),
                    &Decide,
                ))
                .child(decorate(
                    reject,
                    &if previewing {
                        format!("BroScribe won’t suggest {name} for the selected voices again")
                    } else {
                        format!("BroScribe won’t suggest {name} for this speaker again")
                    },
                    &Reject,
                ));
        }
        let name = self
            .decision_button(
                ("review-name", ix),
                Decision::Name,
                (&key, &target, row.fence.as_ref()),
                cx,
                Self::start_naming,
            )
            .when_else(
                accept_target(item).is_some(),
                |control| control.ghost(),
                |control| control.outline(),
            );
        let name_help = if accept_target(item).is_none() {
            format!(
                "Choose who {} is (Enter also opens the picker)",
                speaker_label(item)
            )
        } else {
            format!("Choose who {} is", speaker_label(item))
        };
        let name = decorate(name, &name_help, &Name);
        let dismiss = self
            .decision_button(
                ("review-dismiss", ix),
                Decision::Dismiss,
                (&key, &target, row.fence.as_ref()),
                cx,
                {
                    let key = key.clone();
                    move |this, _, cx| this.run(key.clone(), Action::Dismiss(true), cx)
                },
            )
            .ghost();
        let dismiss_help = if previewing {
            "Skip the selected voices without naming them. You can restore them from Dismissed."
                .into()
        } else {
            format!(
                "Skip {} without naming. You can restore it from Dismissed.",
                speaker_name(item.speaker_id)
            )
        };
        let name = match self.naming.as_ref().filter(|n| n.key == key) {
            Some(naming) if let Some(popover) = &naming.popover => {
                let voice = speaker_name(item.speaker_id);
                popover.render(
                    ("review-naming", ix),
                    name,
                    voice.clone(),
                    kit::stack()
                        .child(crate::ui::heading(
                            ("review-naming-voice", ix),
                            voice.clone(),
                        ))
                        .child(crate::ui::naming_popover::scope_note(
                            ("review-naming-scope", ix),
                            crate::ui::naming_popover::all_lines(&voice),
                        ))
                        .child(naming.picker.clone()),
                    window,
                    cx,
                )
            }
            _ => name.into_any_element(),
        };
        let snapshot = self.displayed_snapshot();
        let speaker = speaker_name(item.speaker_id);
        decisions
            .child(name)
            .child(decorate(dismiss, &dismiss_help, &Dismiss))
            .child(
                Button::new(("review-more", ix))
                    .label("More")
                    .ghost()
                    .small()
                    .tab_stop(selected)
                    .accessibility_label(format!("More for {speaker}"))
                    .tooltip_with_action("More actions", &OpenRowMenu, Some("ReviewQueue"))
                    .on_click(
                        cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                            this.activate_queue(false, cx);
                            if this.require_displayed_snapshot(snapshot, cx) {
                                let origin = if event.is_keyboard() {
                                    this.row_layout_bounds(ix)
                                        .map_or(event.position(), |bounds| {
                                            gpui::point(bounds.left(), bounds.bottom())
                                        })
                                } else {
                                    event.position()
                                };
                                this.open_row_menu(key.clone(), origin, window, cx);
                            }
                            cx.stop_propagation();
                        }),
                    ),
            )
    }

    pub(super) fn render_waiting(
        &self,
        ix: usize,
        row: &ReviewRow,
        focused: bool,
        window: &Window,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        use gpui::base::TestSupportExt as _;

        let item = &row.entry.item;
        let origin = row
            .entry
            .live_suggestion_lines
            .map(crate::views::meeting::live_name_source);
        let proposal = proposal(item)
            .map(|(kind, name, score)| (kind, name, origin.is_none().then_some(score).flatten()));
        let summary = proposal
            .map(|(kind, name, score)| {
                let score = score.map_or_else(String::new, |value| {
                    format!(", voice similarity {value:.2}")
                });
                format!("{kind} {name}{score}")
            })
            .unwrap_or_else(|| "No suggestion".into());
        let common = RowContent {
            key: row.key(),
            title: item.meeting_title.as_deref(),
            started_at: &item.started_at,
            talk_s: item.talk_s,
            summary,
            quotes: &row.entry.sample_text,
            source: row.source.is_some(),
            samples: &row.samples,
            readable: row.fence.is_some(),
            list_index: ix,
            position: if row.entry.too_short {
                ix - self.primary_len
            } else {
                ix
            },
            count: if row.entry.too_short {
                self.visible_waiting_len() - self.primary_len
            } else {
                self.primary_len
            },
            selected: ix == self.selected,
            focused,
            id: "review-row",
        };
        let group = self.identity.snapshot.groups.get(&common.key);
        let row_conflict = row.entry.identity_conflict.clone();
        let row = self.render_row(
            &common,
            div().flex().flex_wrap().items_center().gap_2().map(|line| {
                let line = line.children(
                    group.map(|group| kit::badge(BadgeTone::Neutral, group.caption(), cx)),
                );
                if let Some((kind, name, score)) = proposal {
                    line.child(
                        kit::badge(BadgeTone::Suggested, format!("{kind} · {name}"), cx)
                            .id(("review-proposal", ix))
                            .test_support(),
                    )
                    .children(score.map(|score| {
                        div()
                            .id(("review-voice-score", ix))
                            .role(Role::Label)
                            .aria_label(format!("Voice similarity {score:.2}"))
                            .text_role(TextRole::Caption)
                            .text_color(cx.theme().muted_foreground)
                            .map(|label| {
                                // The concise visual unit has the same precision as the picker.
                                label.test_text(crate::views::person_picker::voice_score(score))
                            })
                    }))
                } else {
                    line.child(
                        crate::ui::text_line(
                            ("review-no-suggestion", ix),
                            Role::Label,
                            "No suggestion",
                        )
                        .text_role(TextRole::Caption)
                        .text_color(cx.theme().muted_foreground),
                    )
                }
            }),
            self.waiting_actions(ix, row, window, cx),
            window,
            cx,
        );
        row.children(origin.map(|text| {
            crate::ui::text_line(("review-live-origin", ix), Role::Label, text)
                .text_role(TextRole::Caption)
        }))
        .children(row_conflict.map(|text| {
            crate::ui::text_line(("review-speaker-conflict", ix), Role::Label, text)
                .text_role(TextRole::Caption)
        }))
        .children(self.render_identity_preview(&common.key, cx))
    }

    pub(super) fn render_dismissed(
        &self,
        ix: usize,
        entry: &DismissedEntry,
        focused: bool,
        window: &Window,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let row = &entry.row;
        let key = entry.key();
        let selected = ix == self.dismissed_selection;
        let label = label_of(row.speaker_id, row.meeting_title.as_deref());
        let restore = self
            .decision_button(
                ("review-restore", ix),
                Decision::Restore,
                (&key, &label, entry.fence.as_ref()),
                cx,
                {
                    let key = key.clone();
                    move |this, _, cx| this.restore(key.clone(), cx)
                },
            )
            .outline()
            .tab_stop(selected)
            .tooltip(format!("Restore {label} to the review queue"))
            .debug_selector(move || format!("review-restore-{ix}"));
        let summary = format!("Dismissed {}", local_date_time(&row.dismissed_at));
        let caption = crate::ui::text_line(("review-dismissed-date", ix), Role::Label, summary)
            .text_role(TextRole::Caption)
            .text_color(kit::row_metadata_colour(selected, cx));
        self.render_row(
            &RowContent {
                key,
                title: row.meeting_title.as_deref(),
                started_at: &row.started_at,
                talk_s: row.talk_s,
                summary: format!("Dismissed {}", spoken_date_time(&row.dismissed_at)),
                quotes: &row.sample_text,
                source: entry.source.is_some(),
                samples: &entry.samples,
                readable: entry.fence.is_some(),
                list_index: ix,
                position: ix,
                count: self.dismissed.len(),
                selected,
                focused,
                id: "review-dismissed",
            },
            caption,
            restore,
            window,
            cx,
        )
    }

    fn render_row(
        &self,
        row: &RowContent<'_>,
        detail: impl IntoElement,
        decisions: impl IntoElement,
        window: &Window,
        cx: &Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let ix = row.list_index;
        let selected = row.selected;
        let focused = row.focused;
        let key = row.key.clone();
        let dismissed = row.id == "review-dismissed";
        let label = label_of(key.1, row.title);
        let quote = |text: &String| format!("“{}”", text.trim());
        let compact = window.viewport_size().width < window.rem_size() * 48.;
        let quotes = row
            .quotes
            .iter()
            .take(if compact && !dismissed { 1 } else { 2 })
            .map(quote);
        let aria = format!(
            "{label}, {}, {} of speech. {}. {}",
            spoken_date_time(row.started_at),
            speech_length(row.talk_s, true),
            row.summary,
            row.quotes.iter().map(quote).collect::<Vec<_>>().join(" "),
        );
        let list_focus = if dismissed {
            &self.dismissed_focus
        } else if ix >= self.primary_len {
            &self.short_focus
        } else {
            &self.focus_handle
        };
        // The small inbox shares the page's scroll. Virtual queues reveal
        // their selection through their own list state.
        let reveal_row_start = selected
            && list_focus == &self.focus_handle
            && self.primary_len < VIRTUAL_QUEUE_MIN
            && list_focus.is_focused(window);
        let pkey = playback_key(&key);
        let samples = SampleControls {
            key: &pkey,
            speaker: &label,
            clips: row.samples,
            playable: row.source,
            tab_stop: selected,
            keyboard: Some(SampleKeyboard {
                actions: [&PlaySample, &PreviousSample, &NextSample],
                context: "ReviewQueue",
            }),
        };
        let SampleButtons { play, navigation } = samples.sample_buttons(
            &self.cursor,
            &self.playback,
            Some(SamplePresentation::Compact),
            cx,
            (
                {
                    let key = key.clone();
                    move |this: &mut Self, _, cx| {
                        this.activate_queue(dismissed, cx);
                        if this.select_in_tab(&key, cx) {
                            this.play_selected(cx);
                        }
                    }
                },
                {
                    let key = key.clone();
                    move |this: &mut Self, forward, _, cx| {
                        this.activate_queue(dismissed, cx);
                        if this.select_in_tab(&key, cx) {
                            this.step_selected(forward, cx);
                        }
                    }
                },
            ),
        );
        let title = meeting_title(row.title).to_owned();
        let link = kit::design_button(
            ("review-open", ix),
            title.clone(),
            kit::ActionStyle {
                variant: kit::ActionVariant::Link,
                size: kit::ActionSize::Small,
                ..Default::default()
            },
            cx,
            {
                let key = key.clone();
                move |this: &mut Self, _, cx| {
                    this.activate_queue(dismissed, cx);
                    this.open_meeting(&key, cx);
                }
            },
        )
        .role(Role::Link)
        .tab_stop(selected)
        .tooltip("Open meeting");
        let saving = self.saving.as_ref().is_some_and(|(owner, _)| *owner == key);
        let row_id = row.id;
        let style = div()
            .id((row_id, ix))
            .debug_selector(move || format!("{row_id}-{ix}"))
            .role(Role::ListBoxOption)
            .aria_label(aria)
            .aria_selected(selected)
            .in_set(row.position, row.count)
            .when(selected && focused, |row| row.aria_active_descendant())
            .when(selected && self.show_dismissed == dismissed, |row| {
                row.track_focus(&self.selected_row_focus)
            })
            .key_context("ReviewActions")
            .flex()
            .flex_col()
            .flex_none()
            .gap(kit::SPACE_2)
            .pl(kit::SPACE_4)
            .pr(kit::SPACE_4)
            .py(kit::SPACE_3)
            .border_b_1()
            .border_color(cx.theme().border);
        let select_key = key.clone();
        let snapshot = self.displayed_snapshot();
        kit::selected_row(style, selected, list_focus.is_focused(window), cx)
            .on_click(cx.listener(move |this, _, window, cx| {
                this.activate_queue(dismissed, cx);
                this.select_in_tab(&select_key, cx);
                if this.naming.is_none() {
                    this.focus_selected_list(window, cx);
                }
            }))
            .on_mouse_down(
                gpui::MouseButton::Right,
                cx.listener(move |this, ev: &gpui::MouseDownEvent, window, cx| {
                    this.activate_queue(dismissed, cx);
                    if this.require_displayed_snapshot(snapshot, cx) {
                        this.open_row_menu(key.clone(), ev.position, window, cx);
                    }
                    cx.stop_propagation();
                }),
            )
            .child(
                div()
                    .when(reveal_row_start, kit::reveal_active_row_start)
                    .flex()
                    .items_start()
                    .gap(kit::SPACE_3)
                    .when(!dismissed, |header| {
                        header.child(
                            kit::person_avatar(
                                ("review-voice-disc", ix),
                                kit::AvatarIdentity::Voice {
                                    number: row.key.1.number(),
                                },
                                kit::AvatarSize::Lg,
                                cx,
                            )
                            .debug_selector(move || format!("review-voice-disc-{ix}")),
                        )
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(kit::SPACE_1)
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .items_center()
                                    .gap(kit::SPACE_2)
                                    .child(
                                        crate::ui::text_line(
                                            ("review-speaker", ix),
                                            Role::Label,
                                            speaker_name(row.key.1),
                                        )
                                        .text_role(TextRole::Label)
                                        .font_weight(FontWeight::SEMIBOLD),
                                    )
                                    .children(row.readable.then_some(detail)),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .items_center()
                                    .gap(kit::SPACE_1)
                                    .child(link)
                                    .child(
                                        div()
                                            .text_role(TextRole::Caption)
                                            .text_color(kit::row_metadata_colour(selected, cx))
                                            .child(format!(
                                                "· {} · {} of speech",
                                                local_date(row.started_at),
                                                speech_length(row.talk_s, false)
                                            )),
                                    ),
                            )
                            .children(quotes.map(|q| {
                                div().text_role(TextRole::Reading).line_clamp(2).child(q)
                            })),
                    ),
            )
            .when(!row.readable, |el| {
                el.child(kit::retry_line_with_id(
                    ("review-unreadable", ix),
                    ("review-retry", ix),
                    "Can’t read this meeting",
                    cx,
                    |this, _, cx| this.reload(cx),
                ))
            })
            .when(
                row.readable && (!row.source || row.samples.is_empty()),
                |el| {
                    el.child(
                        crate::ui::text_line(
                            ("review-no-sample", ix),
                            Role::Label,
                            if row.source {
                                "No voice sample for this speaker."
                            } else {
                                "Recording unavailable."
                            },
                        )
                        .text_role(TextRole::Caption)
                        .text_color(kit::row_metadata_colour(selected, cx)),
                    )
                },
            )
            .when(saving, |el| {
                el.child(kit::status_line(
                    ("review-saving", ix),
                    StatusKind::Pending,
                    "Saving…",
                    cx,
                ))
            })
            .children(self.playback.status_of(&pkey).map(|words| {
                kit::status_line(
                    ("review-sample-status", ix),
                    StatusKind::Info,
                    words.to_owned(),
                    cx,
                )
            }))
            .child(
                div()
                    .id(("review-row-actions", ix))
                    .role(Role::Group)
                    .aria_label(format!("Decisions and samples for {label}"))
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(kit::SPACE_2)
                    .key_context("ReviewActions")
                    .child(
                        div()
                            .id(("review-samples", ix))
                            .role(Role::Group)
                            .aria_label(format!("Voice samples of {label}"))
                            .flex()
                            .items_center()
                            .gap(kit::SPACE_1)
                            .child(play)
                            .children(navigation),
                    )
                    .child(decisions),
            )
            .children(
                samples
                    .clip_caption(&self.cursor)
                    .filter(|_| row.source && !self.cursor.is_current(&pkey))
                    .map(|caption| {
                        crate::ui::text_line(("review-sample-caption", ix), Role::Label, caption)
                            .text_role(TextRole::Caption)
                            .text_color(kit::row_metadata_colour(selected, cx))
                    }),
            )
            .children(samples.line(("review-sample-line", ix), &self.cursor, cx))
    }

    /// What the last decision did, including the "Can't tell" Undo.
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
                    Decision::Undo.label(true),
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
                    "Undo",
                    self.saving.is_none() && !self.identity.saving,
                    cx,
                    move |this: &mut Self, window, cx| {
                        this.undo_shown(generation, cx);
                        this.focus_handle.focus(window, cx);
                    },
                )
                .small()
                .outline()
                .accessibility_label(undo.group.as_ref().map_or_else(
                    || format!("Undo: return {} to the review queue", undo.label),
                    |group| {
                        format!(
                            "Undo: return {} to the review queue",
                            crate::ui::format::count(group.len() as u64, "voice", "voices")
                        )
                    },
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
                .aria_label("Review activity")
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
                                "Saving…",
                                cx,
                            ))
                        })
                        .children(self.message.clone().map(|words| {
                            kit::status_line("review-message", self.message_kind, words, cx)
                        }))
                        .when(restoring, |el| {
                            el.child(kit::status_line(
                                "review-undo-pending",
                                StatusKind::Pending,
                                "Saving…",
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
                    this.focus_handle.focus(window, cx);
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
                .aria_label("Names given during recordings that need review")
                .flex()
                .flex_col()
                .gap_1()
                .pt_3()
                .child(crate::ui::heading(
                    "review-live-heading",
                    format!("Names from recordings ({})", self.live.len()),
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
        let title = meeting_title(meeting.title.as_deref());
        let names = live_review_count(meeting.items.len());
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
                            format!("{names} · {}", local_date(&meeting.started_at)),
                        )
                        .text_role(TextRole::Caption)
                        .text_color(cx.theme().muted_foreground),
                    ),
            )
            .child(
                button(
                    ("review-live-open", ix),
                    "Review in meeting",
                    true,
                    cx,
                    move |this: &mut Self, _, cx| {
                        this.state
                            .update(cx, |state, cx| state.open_meeting(id.clone(), cx));
                    },
                )
                .outline()
                .small()
                .accessibility_label(format!("Review in meeting: {title}"))
                .tooltip("Check the names given during its recording"),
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
        let heading = format!(
            "Without a transcript ({} · {})",
            self.without_transcript.len(),
            speech_length(total, false)
        );
        Some(div().id("review-quality").role(Role::Group).aria_label("Voices without a transcript")
            .flex().flex_col().gap_1().pt_3()
            .child(div().id("review-quality-heading").role(Role::Heading).aria_label(heading.clone()).aria_level(2).child(
                kit::disclosure("review-quality-toggle", heading, self.show_without_transcript, cx, |this, _, cx| {
                    this.show_without_transcript = !this.show_without_transcript;
                    cx.notify();
                }).debug_selector(|| "review-quality-toggle".into())
            ))
            .when(self.show_without_transcript, |section| section
                .child(crate::ui::text_line("review-coverage-hint", Role::Label,
                    "No transcript or playable samples for these speakers. Open the meeting for details.")
                    .text_role(TextRole::Caption).text_color(cx.theme().muted_foreground))
                .child(div().id("review-quality-list").role(Role::List).aria_label("Voices without a transcript")
                    .on_key_down(cx.listener(|this, event, _, cx| {
                        let list = this.coverage_list.clone();
                        this.secondary_list_keys(&list, event, cx);
                    }))
                    .children(self.list_rows(&self.coverage_list, (self.without_transcript.len(), RowStops::Every), window, cx,
                        |this, ix, _, cx| this.render_quality_row(ix, cx).into_any_element()))))

            .into_any_element())
    }
    fn render_quality_row(&self, ix: usize, cx: &Context<Self>) -> impl IntoElement {
        let entry = &self.without_transcript[ix];
        let id = entry.item.meeting_id.clone();
        let talk = entry.item.talk_s;
        let label = speaker_label(&entry.item);
        div()
            .id(("review-quality-speaker", ix))
            .role(Role::ListItem)
            .aria_label(format!("{label} · {}", speech_length(talk, true)))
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
                    .child(format!("{label} · {}", speech_length(talk, false))),
            )
            .child(
                button(
                    ("review-quality-open", ix),
                    "Open meeting",
                    true,
                    cx,
                    move |this: &mut Self, _, cx| {
                        this.state
                            .update(cx, |state, cx| state.open_meeting(id.clone(), cx));
                    },
                )
                .outline()
                .small()
                .accessibility_label(format!("Open meeting for {label}")),
            )
    }
}

struct RowContent<'a> {
    key: RowKey,
    title: Option<&'a str>,
    started_at: &'a chrono::DateTime<chrono::FixedOffset>,
    talk_s: f64,
    summary: String,
    quotes: &'a [String],
    source: bool,
    samples: &'a [SampleClip],
    readable: bool,
    position: usize,
    count: usize,
    list_index: usize,
    selected: bool,
    focused: bool,
    id: &'static str,
}

// Keep short queues in the desk flow. Larger queues have a bounded,
// variable-height viewport so offscreen actions aren't built or painted.
pub(super) const VIRTUAL_QUEUE_MIN: usize = 8;

/// Which rows of a long review list hold Tab stops, so Tab reaches them
/// when they are scrolled out of view (`kit::VirtualList::tab_items`).
#[derive(Clone, Copy)]
pub(super) enum RowStops {
    /// Every row has its own controls.
    Every,
    /// Only the selected row's controls are stops (the list's selection
    /// moves with the arrow keys); `None` when no row of this list is
    /// selected.
    Selected(Option<usize>),
    /// No row holds a stop.
    None,
}

impl ReviewView {
    pub(super) fn virtual_waiting_list(&self, index: usize) -> Option<(&gpui::ListState, usize)> {
        let (count, list, local) = if self.show_dismissed {
            (self.dismissed.len(), &self.dismissed_list, index)
        } else if index >= self.primary_len {
            (
                self.visible_waiting_len() - self.primary_len,
                &self.short_list,
                index - self.primary_len,
            )
        } else {
            (self.primary_len, &self.queue_list, index)
        };
        (count >= VIRTUAL_QUEUE_MIN && local < count).then_some((list, local))
    }

    pub(super) fn list_rows(
        &self,
        list: &gpui::ListState,
        (count, stops): (usize, RowStops),
        window: &Window,
        cx: &Context<Self>,
        render: impl Fn(&Self, usize, &Window, &Context<Self>) -> AnyElement + 'static,
    ) -> Vec<AnyElement> {
        if count < VIRTUAL_QUEUE_MIN {
            return (0..count)
                .map(|ix| kit::focus_target(render(self, ix, window, cx)).into_any_element())
                .collect();
        }
        if list.item_count() != count {
            list.reset(count);
        }
        let height = (window.viewport_size().height * 0.62).max(window.rem_size() * 6.);
        let rows = kit::virtual_list(
            "review-rows",
            list,
            cx.processor(move |this, ix, window, cx| {
                kit::focus_target(render(this, ix, window, cx)).into_any_element()
            }),
        );
        let rows = match stops {
            RowStops::Every => rows.tab_items(|_| true),
            RowStops::Selected(selected) => rows.tab_items(move |ix| Some(ix) == selected),
            RowStops::None => rows,
        }
        .w_full()
        .h(height)
        .into_any_element();
        vec![rows]
    }

    pub(super) fn secondary_list_keys(
        &self,
        list: &gpui::ListState,
        event: &KeyDownEvent,
        cx: &mut Context<Self>,
    ) -> Option<usize> {
        let key = review_key(&event.keystroke)?;
        let count = list.item_count();
        if count < VIRTUAL_QUEUE_MIN {
            return None;
        }
        let index = list.logical_scroll_top().item_ix;
        let target = match key {
            ReviewKey::First => 0,
            ReviewKey::Last => count - 1,
            ReviewKey::PageUp => index.saturating_sub(5),
            ReviewKey::PageDown => (index + 5).min(count - 1),
            _ => return None,
        };
        list.scroll_to(gpui::ListOffset {
            item_ix: target,
            offset_in_item: gpui::Pixels::ZERO,
        });
        cx.stop_propagation();
        cx.notify();
        Some(target)
    }

    fn queue_rows(
        &self,
        dismissed: bool,
        focused: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let count = if dismissed {
            self.dismissed.len()
        } else {
            self.primary_len
        };
        let list = if dismissed {
            &self.dismissed_list
        } else {
            &self.queue_list
        };
        let selected = if dismissed {
            self.dismissed_selection
        } else {
            self.selected
        };
        let stops = RowStops::Selected((selected < count).then_some(selected));
        self.list_rows(
            list,
            (count, stops),
            window,
            cx,
            move |this, ix, window, cx| this.queue_row(dismissed, ix, focused, window, cx),
        )
    }

    fn queue_row(
        &self,
        dismissed: bool,
        ix: usize,
        focused: bool,
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        if dismissed {
            self.render_dismissed(ix, &self.dismissed[ix], focused, window, cx)
                .into_any_element()
        } else {
            let row = &self.rows[ix];
            let heading = (row.entry.identity_conflict.is_some()
                && (ix == 0 || self.rows[ix - 1].entry.identity_conflict.is_none()))
            .then(|| {
                kit::card_header(
                    "review-speaker-conflicts-heading",
                    "Conflicts",
                    None,
                    [],
                    cx,
                )
                .px(kit::SPACE_3)
                .py(kit::SPACE_2)
            });
            let rendered = self.render_waiting(ix, row, focused, window, cx);
            if let Some(heading) = heading {
                div().child(heading).child(rendered).into_any_element()
            } else {
                rendered.into_any_element()
            }
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum QueueSection {
    Waiting,
    Short,
    Dismissed,
}

impl ReviewView {
    pub(super) fn review_list(
        &self,
        content: impl IntoIterator<Item = AnyElement>,
        has_rows: bool,
        kind: QueueSection,
        show_focus: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let (id, label, focus, bounds) = match kind {
            QueueSection::Short => (
                "review-short-list",
                "Short voices",
                &self.short_focus,
                &self.short_row_bounds,
            ),
            QueueSection::Dismissed => (
                "review-dismissed-list",
                "Dismissed speakers",
                &self.dismissed_focus,
                &self.dismissed_row_bounds,
            ),
            QueueSection::Waiting => (
                "review-list",
                "Speakers waiting for review",
                &self.focus_handle,
                &self.row_bounds,
            ),
        };
        let dismissed = id == "review-dismissed-list";
        // The rows this list box owns (each row's place counts within it).
        let rows = match kind {
            QueueSection::Waiting => self.primary_len,
            QueueSection::Short => self.visible_waiting_len() - self.primary_len,
            QueueSection::Dismissed => self.dismissed.len(),
        };
        let snapshot = self.displayed_snapshot();
        let undo = self.undo.as_ref().map(|undo| undo.generation);
        let focus = focus.clone();
        let list = div()
            .id(id)
            .role(Role::ListBox)
            .aria_label(label)
            .set_size(rows)
            .aria_keyshortcuts(if dismissed {
                "Enter ArrowUp ArrowDown ArrowLeft ArrowRight Space Home End PageUp PageDown"
            } else {
                "Enter R N D ArrowUp ArrowDown ArrowLeft ArrowRight Space Home End PageUp PageDown"
            })
            .track_focus(&focus.clone().tab_index(0).tab_stop(true))
            .track_scroll(bounds)
            .key_context("ReviewQueue")
            .flex()
            .flex_col()
            .flex_none()
            .when(has_rows, |list| {
                list.on_action(cx.listener(move |this, _: &OpenRowMenu, window, cx| {
                    this.activate_queue(dismissed, cx);
                    if this.require_displayed_snapshot(snapshot, cx) {
                        this.open_selected_menu(window, cx);
                    }
                    cx.stop_propagation();
                }))
            })
            .on_action(cx.listener(move |this, _: &Undo, window, cx| {
                if let Some(generation) = undo
                    && this.undo_has_focus(window, cx)
                {
                    this.undo_shown(generation, cx);
                    this.focus_selected_list(window, cx);
                    cx.stop_propagation();
                } else {
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(move |this, _: &Decide, window, cx| {
                this.activate_queue(dismissed, cx);
                this.dispatch_key(snapshot, ReviewKey::Accept, window, cx)
            }))
            .on_action(cx.listener(move |this, _: &Reject, window, cx| {
                this.activate_queue(dismissed, cx);
                this.dispatch_key(snapshot, ReviewKey::Reject, window, cx)
            }))
            .on_action(cx.listener(move |this, _: &Name, window, cx| {
                this.activate_queue(dismissed, cx);
                this.dispatch_key(snapshot, ReviewKey::Name, window, cx)
            }))
            .on_action(cx.listener(move |this, _: &Dismiss, window, cx| {
                this.activate_queue(dismissed, cx);
                this.dispatch_key(snapshot, ReviewKey::Dismiss, window, cx)
            }))
            .on_action(cx.listener(move |this, _: &PlaySample, window, cx| {
                this.activate_queue(dismissed, cx);
                this.dispatch_key(snapshot, ReviewKey::Play, window, cx)
            }))
            .on_action(cx.listener(move |this, _: &PreviousSample, window, cx| {
                this.activate_queue(dismissed, cx);
                this.dispatch_key(snapshot, ReviewKey::Previous, window, cx)
            }))
            .on_action(cx.listener(move |this, _: &NextSample, window, cx| {
                this.activate_queue(dismissed, cx);
                this.dispatch_key(snapshot, ReviewKey::Next, window, cx)
            }))
            .capture_key_down(cx.listener(move |this, ev, window, cx| {
                this.activate_queue(dismissed, cx);
                this.handle_key(snapshot, ev, window, cx);
            }))
            .children(content);
        // The list box is one Tab stop; arrow keys move its selection. Its
        // focus is a ring around it; the selected row has the fill.
        let list = if show_focus {
            kit::focus_ring(&focus, list).into_any_element()
        } else {
            list.into_any_element()
        };
        kit::focus_target(list).into_any_element()
    }
}

impl Focusable for ReviewView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for ReviewView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let upgrade = self.state.read(cx).index_upgrade();
        let upgrade_status = match upgrade {
            crate::state::IndexUpgrade::Failed(error) => Some(
                kit::retry_line("review-index-upgrade", error.clone(), cx, |this, _, cx| {
                    this.state
                        .update(cx, |state, cx| state.check_index_upgrade(cx));
                })
                .into_any_element(),
            ),
            _ => upgrade.progress().map(|words| {
                kit::status_line("review-index-upgrade", StatusKind::Pending, words, cx)
                    .into_any_element()
            }),
        };
        if let Some(status) = upgrade_status {
            return div()
                .id("review")
                .role(Role::Main)
                .aria_label("Review queue")
                .track_focus(&self.focus_handle)
                .p_4()
                .child(status)
                .into_any_element();
        }
        if self.focus.is_some() {
            return self.render_focus(window, cx).into_any_element();
        }
        let list_focused = self.focus_handle.is_focused(window);
        let selection_focused = self.focus_handle.contains_focused(window, cx);
        if std::mem::take(&mut self.reveal_selection) {
            let view = cx.weak_entity();
            window.defer(cx, move |_, cx| {
                let _ = view.update(cx, |view, cx| view.reveal_laid_out_selection(cx));
            });
        }
        let foreground = cx.theme().foreground;
        let summary = self.summary();
        let loading = self.loading && !self.loaded;
        let count = self.primary_len;
        let recheck = self
            .render_review_recheck(cx)
            .map(|(_, notice)| notice.px(kit::SPACE_3).py(kit::SPACE_1));
        let content = self.queue_rows(false, selection_focused, window, cx);
        let list = self.review_list(
            content,
            count > 0,
            QueueSection::Waiting,
            count == 0 && list_focused,
            cx,
        );
        let dismissed = self.dismissed_open.then(|| {
            let focused = self.dismissed_focus.contains_focused(window, cx);
            self.queue_rows(true, focused, window, cx)
        });
        let checks = self.render_identity_checks(window, cx);
        let duplicates = !self.identity.snapshot.duplicates.is_empty()
            || self.identity.snapshot.pending.is_some()
            || self.identity.snapshot.duplicate_error.is_some()
            || self.identity.manual_merge.is_some();
        if !self.loading && std::mem::take(&mut self.reveal_duplicates) && duplicates {
            self.duplicates_anchor.scroll_to(window, cx);
            let focus = self.duplicates_focus.clone();
            window.on_next_frame(move |window, cx| focus.focus(window, cx));
        }
        let no_work = self.without_transcript.is_empty()
            && self.live.is_empty()
            && !self.has_actionable_identity_checks()
            && self.short_count() == 0
            && !duplicates;
        let start = kit::design_button(
            "review-start-identifying",
            "Start identifying",
            kit::ActionStyle {
                variant: if self.identity.snapshot.pending.is_some()
                    || self.identity.identify.is_some()
                {
                    kit::ActionVariant::Outline
                } else {
                    kit::ActionVariant::Primary
                },
                size: kit::ActionSize::Medium,
                disabled_reason: (self.saving.is_some() || self.identity.saving)
                    .then_some("Wait for the current change to finish.".into()),
                ..Default::default()
            },
            cx,
            |this: &mut Self, window, cx| {
                this.state
                    .update(cx, |state, cx| state.open_identify(None, cx));
                this.focus_handle.focus(window, cx);
            },
        );
        let section_switch = kit::section_disclosure(
            "review-dismissed-toggle",
            "Dismissed",
            Some(self.dismissed.len()),
            self.dismissed_open,
            cx,
            |this, window, cx| {
                let open = !this.dismissed_open;
                this.set_dismissed_tab(open, cx);
                if open {
                    this.dismissed_focus.focus(window, cx);
                } else {
                    this.dismissed_toggle_focus.focus(window, cx);
                }
            },
        )
        .track_focus(&self.dismissed_toggle_focus);
        let undo = self
            .identity
            .can_replay(false)
            .then(|| self.replay_target(false))
            .flatten();
        let redo = self.replay_target(true);
        div()
            .id("review")
            .role(Role::Main)
            .aria_label("Review queue")
            .on_action(cx.listener(move |this, _: &Undo, _, cx| {
                if let Some(target) = &undo
                    && this.naming.is_none()
                    && this.check_naming.is_none()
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
            .gap_2()
            .p(kit::DESK_PADDING)
            .text_color(foreground)
            .when(!self.embedded, |el| {
                el.child(title("review-title", "Review queue"))
            })
            .child(
                div()
                    .id("review-header")
                    .role(Role::Group)
                    .aria_label("Review queue controls")
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap(kit::SPACE_2)
                    .child(
                        div()
                            .flex_1()
                            .min_w(gpui::rems(11.))
                            .max_w_full()
                            .map(|el| {
                                if self.error.is_some()
                                    || self.identity.snapshot.group_error.is_some()
                                {
                                    el.child(kit::retry_line(
                                        "review-status",
                                        summary,
                                        cx,
                                        |this, _, cx| this.reload(cx),
                                    ))
                                } else if loading {
                                    el.child(kit::status_line(
                                        "review-status",
                                        StatusKind::Pending,
                                        summary,
                                        cx,
                                    ))
                                } else {
                                    el.child(
                                        crate::ui::text_line(
                                            "review-status",
                                            Role::Status,
                                            summary,
                                        )
                                        .text_role(TextRole::Body)
                                        .text_color(cx.theme().muted_foreground),
                                    )
                                }
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row_reverse()
                            .flex_wrap()
                            .items_center()
                            .gap(kit::SPACE_2)
                            .when(
                                self.primary_len + self.identity.snapshot.duplicates.len() > 0,
                                |el| el.child(start),
                            )
                            .child(self.render_history_controls(cx)),
                    ),
            )
            .children(self.render_activity(window, cx))
            .child(
                kit::scroll_y("review-scroll")
                    .track_scroll(&self.scroll)
                    .debug_selector(|| "review-scroll".into())
                    .role(Role::Group)
                    .aria_label("Review decisions")
                    .flex_1()
                    .min_h_0()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(kit::SPACE_4)
                            .children(recheck.map(kit::focus_target))
                            // An interrupted merge takes priority over the inbox.
                            .children(self.render_pending_merge(cx).map(kit::focus_target))
                            .child(
                                kit::desk_card("review-naming-card", cx)
                                    .child(
                                        kit::card_header(
                                            "review-inbox-heading",
                                            "To identify",
                                            None,
                                            [],
                                            cx,
                                        )
                                        .px(kit::SPACE_3)
                                        .py(kit::SPACE_2),
                                    )
                                    .child(list)
                                    .when(
                                        count == 0 && !loading && self.error.is_none() && no_work,
                                        |el| {
                                            let (heading, hint) = (
                                                "No speakers to review",
                                                "Speakers who need a name appear here.",
                                            );
                                            el.child(kit::empty_state(
                                                "review-empty-title",
                                                heading,
                                                crate::ui::text_line(
                                                    "review-empty-hint",
                                                    Role::Label,
                                                    hint,
                                                ),
                                                true,
                                                None,
                                                None,
                                                cx,
                                            ))
                                        },
                                    ),
                            )
                            .children(
                                self.render_short(window, cx).map(|short| {
                                    kit::desk_card("review-short-card", cx).child(short)
                                }),
                            )
                            .children(checks.map(|checks| {
                                kit::desk_card("review-checks-card", cx).child(checks)
                            }))
                            .when(duplicates, |el| {
                                el.child(
                                    kit::desk_card("review-duplicates-card", cx)
                                        .role(Role::Group)
                                        .aria_label("Possible duplicates")
                                        .track_focus(&self.duplicates_focus)
                                        .anchor_scroll(Some(self.duplicates_anchor.clone()))
                                        .child(self.render_duplicates(window, cx)),
                                )
                            })
                            .children(self.render_live(window, cx).map(|live| {
                                kit::desk_card("review-conflicts-card", cx)
                                    .child(
                                        kit::card_header(
                                            "review-conflicts-heading",
                                            "Conflicts",
                                            None,
                                            [],
                                            cx,
                                        )
                                        .px(kit::SPACE_3)
                                        .py(kit::SPACE_2),
                                    )
                                    .child(live)
                            }))
                            .children(self.render_quality(window, cx).map(|quality| {
                                kit::desk_card("review-quality-card", cx).child(quality)
                            }))
                            .child(
                                kit::desk_card("review-dismissed-card", cx)
                                    .p(kit::SPACE_3)
                                    .child(kit::collapsible_section(
                                        section_switch,
                                        [],
                                        dismissed.map(|rows| {
                                            let count = self.dismissed.len();
                                            div()
                                                .child(self.review_list(
                                                    rows,
                                                    count > 0,
                                                    QueueSection::Dismissed,
                                                    count == 0,
                                                    cx,
                                                ))
                                                .when(count == 0, |el| {
                                                    el.child(crate::ui::text_line(
                                                        "review-dismissed-empty",
                                                        Role::Status,
                                                        "No dismissed speakers",
                                                    ))
                                                })
                                                .into_any_element()
                                        }),
                                    )),
                            )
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
