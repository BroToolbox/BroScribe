use super::*;
use crate::ui::Spoken as _;
use crate::ui::kit::InSet as _;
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
        let snapshot = self.displayed_snapshot();
        let selection = self.preview_voice_count(&key, decision);
        let label = if let Some(count) = selection.filter(|_| !saving) {
            i18n::fmt_plural(
                PluralKey::ReviewSelected,
                count as u64,
                &[("action", decision.label(false, cx))],
                cx,
            )
        } else if decision == Decision::Accept
            && !saving
            && let Some(name) = self
                .names
                .action_name(&self.rows[id.1].entry.item, i18n::locale(cx))
        {
            i18n::fmt(Key::ReviewAcceptName, &[("name", name)], cx)
        } else {
            decision.label(saving, cx).to_owned()
        };
        button(
            id,
            "",
            fence.is_some()
                && self.saving.is_none()
                && !self.identity.saving
                && selection != Some(0),
            cx,
            move |this, window, cx| {
                if !this.require_displayed_snapshot(snapshot, cx) {
                    return;
                }

                if !this.select_in_tab(&key, cx) {
                    return;
                }
                let current = if this.tab == ReviewTab::Dismissed {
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
                    this.message = Some(Key::ReviewChanged.into());
                    cx.notify();
                }
            },
        )
        .small()
        .max_w_full()
        .accessibility_label(format!("{label} {target}"))
        .child(
            div()
                .text_role(TextRole::Caption)
                .truncate()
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
        let target = voice_label(item, cx);
        let selected = ix == self.selected;
        let tab_stop = self.waiting_tab_row(ix >= self.primary_len) == Some(ix);
        let readable = row.fence.is_some();
        let previewing = self.identification_for(&key).is_some();
        let decorate = |button: Button, tooltip: &str, action: &dyn gpui::Action| {
            button
                .tooltip_with_action(
                    if readable {
                        tooltip
                    } else {
                        i18n::t(Key::ReviewUnreadable, cx)
                    }
                    .to_owned(),
                    action,
                    Some("ReviewQueue"),
                )
                .tab_stop(tab_stop)
        };
        let mut decisions = div().flex().flex_wrap().items_center().gap_2();
        if let Some(person) = accept_target(item) {
            let name = self
                .names
                .action_name(item, i18n::locale(cx))
                .unwrap_or(i18n::t(Key::ReviewSuggestion, cx));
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
                .when_else(
                    selected
                        && self.identity.identify.is_none()
                        && self.identity.snapshot.pending.is_none(),
                    |control| {
                        kit::primary(
                            control,
                            !readable || self.saving.is_some() || self.identity.saving,
                            cx,
                        )
                    },
                    |control| control.outline(),
                );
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
                .outline();
            decisions = decisions
                .child(decorate(
                    accept,
                    &i18n::fmt(
                        Key::ReviewAcceptHelp,
                        &[("name", name), ("voice", &target)],
                        cx,
                    ),
                    &Decide,
                ))
                .child(decorate(
                    reject,
                    &if previewing {
                        i18n::fmt(Key::ReviewRejectGroup, &[("name", name)], cx)
                    } else {
                        i18n::fmt(Key::ReviewRejectHelp, &[("name", name)], cx)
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
            .outline();
        let name_help = i18n::fmt(
            if accept_target(item).is_none() {
                Key::ReviewChooseEnter
            } else {
                Key::ReviewChoose
            },
            &[("voice", &target)],
            cx,
        );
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
            i18n::t(Key::ReviewDismissGroup, cx).into()
        } else {
            i18n::fmt(
                Key::ReviewDismissHelp,
                &[("voice", &voice_name(item.speaker_id, cx))],
                cx,
            )
        };
        let name = match self.naming.as_ref().filter(|n| n.key == key) {
            Some(naming) if let Some(popover) = &naming.popover => {
                let voice = voice_name(item.speaker_id, cx);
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
                            i18n::fmt(Key::ReviewAllLines, &[("voice", &voice)], cx),
                        ))
                        .child(naming.picker.clone()),
                    window,
                    cx,
                )
            }
            _ => name.into_any_element(),
        };
        let snapshot = self.displayed_snapshot();
        let speaker = voice_name(item.speaker_id, cx);
        decisions
            .child(name)
            .child(decorate(dismiss, &dismiss_help, &Dismiss))
            .child(
                Button::new(("review-more", ix))
                    .icon(gpui::assets::IconName::Ellipsis)
                    .ghost()
                    .small()
                    .tab_stop(tab_stop)
                    .accessibility_label(i18n::fmt(
                        Key::ReviewMoreFor,
                        &[("speaker", &speaker)],
                        cx,
                    ))
                    .tooltip_with_action(
                        i18n::t(Key::ReviewMoreActions, cx),
                        &OpenRowMenu,
                        Some("ReviewQueue"),
                    )
                    .on_click(
                        cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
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

    pub(in crate::views::review) fn render_waiting(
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
            .map(|n| i18n::plural(PluralKey::ReviewNamedLive, n as u64, cx));
        let proposal = self
            .names
            .proposal(item, i18n::locale(cx))
            .map(|(kind, name, score)| {
                (i18n::t(kind, cx), name, score.filter(|_| origin.is_none()))
            });
        let mut summary = proposal.map_or_else(
            || i18n::t(Key::ReviewNoSuggestion, cx).to_owned(),
            |(kind, name, score)| {
                let name = format!("{kind} {name}");
                match score {
                    None => name,
                    Some(score) => i18n::fmt(
                        Key::ReviewSuggestionScore,
                        &[("name", &name), ("score", &voice_score(score, cx))],
                        cx,
                    ),
                }
            },
        );
        let group = self
            .identity
            .snapshot
            .groups
            .get(&row.key())
            .map(|group| group.caption(cx));
        if let Some(group) = &group {
            summary.push_str(&format!(" · {group}"));
        }
        let common = RowContent {
            key: row.key(),
            proposed: proposal.map(|(_, name, _)| name),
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
            dismissed: false,
        };
        let row_conflict = row.conflict_text(cx);
        let activity = self.activity_line(
            ix,
            row,
            self.waiting_tab_row(ix >= self.primary_len) == Some(ix),
            cx,
        );
        let row = self.render_row(
            &common,
            div().flex().flex_wrap().items_center().gap_2().map(|line| {
                let line = if let Some((kind, _, score)) = proposal {
                    line.child(
                        kit::badge(BadgeTone::Suggested, kind, cx)
                            .id(("review-proposal", ix))
                            .test_support(),
                    )
                    .children(score.map(|score| {
                        let score = voice_score(score, cx);
                        let caption = i18n::fmt(Key::ReviewVoiceScore, &[("score", &score)], cx);
                        div()
                            .id(("review-voice-score", ix))
                            .role(Role::Label)
                            .aria_label(i18n::fmt(Key::ReviewSimilarity, &[("score", &score)], cx))
                            .text_role(TextRole::Caption)
                            .text_color(cx.theme().muted_foreground)
                            .child(caption.clone())
                            .test_text(caption)
                    }))
                } else {
                    let text = i18n::t(Key::ReviewNoSuggestion, cx);
                    line.child(
                        kit::badge(BadgeTone::Attention, text, cx)
                            .id(("review-no-suggestion", ix))
                            .role(Role::Label)
                            .aria_value(text),
                    )
                };
                line.children(group.map(|caption| kit::badge(BadgeTone::Suggested, caption, cx)))
            }),
            self.waiting_actions(ix, row, window, cx),
            window,
            cx,
        );
        row.children(origin.map(|text| {
            crate::ui::text_line(("review-live-origin", ix), Role::Label, text)
                .text_role(TextRole::Caption)
        }))
        .children(activity)
        .children(row_conflict.map(|text| {
            crate::ui::text_line(("review-speaker-conflict", ix), Role::Label, text)
                .text_role(TextRole::Caption)
        }))
        .children(
            self.render_identity_preview(&common.key, cx)
                .map(|preview| preview.track_focus(&self.preview_focus)),
        )
    }

    pub(in crate::views::review) fn render_dismissed(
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
        let label = voice_in(row.speaker_id, row.meeting_title.as_deref(), cx);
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
            .tooltip(i18n::fmt(Key::ReviewRestoreHelp, &[("label", &label)], cx))
            .debug_selector(move || format!("review-restore-{ix}"));
        let summary = i18n::fmt(
            Key::ReviewDismissedAt,
            &[(
                "date",
                &crate::ui::format::local_date_time_in(i18n::locale(cx), &row.dismissed_at),
            )],
            cx,
        );
        let caption = crate::ui::text_line(("review-dismissed-date", ix), Role::Label, summary)
            .text_role(TextRole::Caption)
            .text_color(kit::row_metadata_colour(selected, cx));
        self.render_row(
            &RowContent {
                key,
                proposed: None,
                title: row.meeting_title.as_deref(),
                started_at: &row.started_at,
                talk_s: row.talk_s,
                summary: i18n::fmt(
                    Key::ReviewDismissedAt,
                    &[(
                        "date",
                        &crate::ui::format::spoken_date_time_in(
                            i18n::locale(cx),
                            &row.dismissed_at,
                        ),
                    )],
                    cx,
                ),
                quotes: &row.sample_text,
                source: entry.source.is_some(),
                samples: &entry.samples,
                readable: entry.fence.is_some(),
                list_index: ix,
                position: ix,
                count: self.dismissed.len(),
                selected,
                focused,
                dismissed: true,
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
        let dismissed = row.dismissed;
        let tab_stop = if dismissed {
            selected
        } else {
            self.waiting_tab_row(ix >= self.primary_len) == Some(ix)
        };
        let locale = i18n::locale(cx);
        let label = voice_in(key.1, row.title, cx);
        let title = title_or_untitled(row.title, cx);
        let quotes = row
            .quotes
            .iter()
            .map(|text| format!("“{}”", text.trim()))
            .collect::<Vec<_>>()
            .join(" ");
        let speech = i18n::fmt(
            Key::ReviewSpeech,
            &[("duration", &duration(row.talk_s, true, cx))],
            cx,
        );
        let aria = format!(
            "{label}, {}, {speech}. {}. {quotes}",
            crate::ui::format::spoken_date_time_in(locale, row.started_at),
            row.summary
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
            tab_stop,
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
                        if this.select_in_tab(&key, cx) {
                            this.play_selected(cx);
                        }
                    }
                },
                {
                    let key = key.clone();
                    move |this: &mut Self, forward, _, cx| {
                        if this.select_in_tab(&key, cx) {
                            this.step_selected(forward, cx);
                        }
                    }
                },
            ),
        );
        let compact = window.viewport_size().width / window.rem_size() < COMPACT_WIDTH_REM;
        let link = button(
            ("review-open", ix),
            if compact {
                ""
            } else {
                i18n::t(Key::ReviewOpenMeeting, cx)
            },
            true,
            cx,
            {
                let key = key.clone();
                move |this: &mut Self, _, cx| this.open_meeting(&key, cx)
            },
        )
        .when(compact, |button| {
            button.icon(gpui::assets::IconName::ExternalLink)
        })
        .role(Role::Link)
        .ghost()
        .small()
        .tab_stop(tab_stop)
        .accessibility_label(format!("{} · {title}", i18n::t(Key::ReviewOpenMeeting, cx)))
        .tooltip(title.to_owned());
        let index = self.cursor.index(&pkey, row.samples.len());
        let clip = row.samples.get(index);
        let excerpt = clip
            .map(|c| c.text.trim())
            .filter(|text| !text.is_empty())
            .or_else(|| {
                if clip.is_none() {
                    row.quotes.first().map(String::as_str)
                } else {
                    None
                }
            });
        let mut navigation = navigation.into_iter();
        let mark = row.proposed.map_or(
            kit::AvatarIdentity::Voice {
                number: key.1.number(),
            },
            |name| kit::AvatarIdentity::Suggested { name },
        );
        let speaker = row.proposed.map_or_else(
            || voice_name(key.1, cx),
            |name| i18n::fmt(Key::IdentitySuggestedName, &[("name", name)], cx),
        );
        let saving = self.saving.as_ref().is_some_and(|(owner, _)| *owner == key);
        let row_id = if dismissed {
            DISMISSED_ROW
        } else {
            WAITING_ROW
        };
        let style = div()
            .id((row_id, ix))
            .debug_selector(move || format!("{row_id}-{ix}"))
            .role(Role::ListBoxOption)
            .aria_label(aria)
            .aria_selected(selected)
            .in_set(row.position, row.count)
            .when(selected && focused, |row| row.aria_active_descendant())
            .when(selected, |row| row.track_focus(&self.selected_row_focus))
            .key_context("ReviewActions")
            .flex()
            .flex_col()
            .flex_none()
            .gap(kit::SPACE_2)
            .pl(kit::SPACE_4)
            .pr(kit::SPACE_4)
            .py(kit::SPACE_3);
        let select_key = key.clone();
        let snapshot = self.displayed_snapshot();
        kit::selected_row(
            kit::as_card(style, cx).when(selected, |card| card.rounded(cx.theme().radius)),
            selected,
            list_focus.is_focused(window),
            cx,
        )
        .on_click(cx.listener(move |this, _, window, cx| {
            this.select_in_tab(&select_key, cx);
            if this.naming.is_none() {
                this.focus_selected_list(window, cx);
            }
        }))
        .on_mouse_down(
            gpui::MouseButton::Right,
            cx.listener(move |this, ev: &gpui::MouseDownEvent, window, cx| {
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
                .child(
                    kit::person_avatar(("review-voice-disc", ix), mark, kit::AvatarSize::Md, cx)
                        .aria_label(voice_name(row.key.1, cx))
                        .debug_selector(move || format!("review-voice-disc-{ix}")),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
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
                                        speaker.clone(),
                                    )
                                    .max_w_full()
                                    .truncate()
                                    .tooltip(kit::title_tooltip(speaker))
                                    .text_role(TextRole::Label)
                                    .font_weight(FontWeight::SEMIBOLD),
                                )
                                .children(row.readable.then_some(detail)),
                        )
                        .child(
                            div()
                                .flex()
                                .gap(kit::SPACE_1)
                                .text_role(TextRole::Caption)
                                .text_color(kit::row_metadata_colour(selected, cx))
                                .child(div().min_w_0().truncate().child(title.to_owned()))
                                .child(div().flex_none().child(format!(
                                    "· {} · {}",
                                    crate::ui::format::local_date_in(locale, row.started_at),
                                    duration(row.talk_s, false, cx)
                                ))),
                        ),
                )
                .child(link),
        )
        .when(
            row.readable && (excerpt.is_some() || clip.is_some()),
            |card| {
                // At high magnification give the excerpt a full line of its own.
                // Keep the play label, navigation and sample position together.
                let mut quote = excerpt.map(|text| {
                    div()
                        .debug_selector(move || format!("review-excerpt-{ix}"))
                        .min_w_0()
                        .text_role(TextRole::Body)
                        .line_clamp(2)
                        .text_ellipsis()
                        .when_else(
                            compact,
                            |element| element.w_full(),
                            |element| element.flex_1(),
                        )
                        .child(format!("“{text}”"))
                });
                let controls = div()
                    .w_full()
                    .flex()
                    .items_center()
                    .gap(if compact { kit::SPACE_1 } else { kit::SPACE_2 })
                    .when(compact, |row| row.flex_wrap().justify_between())
                    .child(play)
                    .children(navigation.next())
                    .when(!compact, |row| {
                        row.child(quote.take().unwrap_or_else(|| div().flex_1()))
                    })
                    .children(clip.map(|clip| {
                        let position = crate::views::speaker_review::sample_number(
                            index,
                            row.samples.len(),
                            cx,
                        );
                        let time = crate::ui::format::format_clock(clip.start);
                        let length = crate::ui::format::format_clock(clip.end - clip.start);
                        let caption = format!("{position} · {length} · {time}");
                        let visible = if compact {
                            format!("{} / {}", index + 1, row.samples.len())
                        } else {
                            position.clone()
                        };
                        div()
                            .id(("review-sample-caption", ix))
                            .spoken(Role::Label, position)
                            .child(visible)
                            .flex_none()
                            .text_role(TextRole::Caption)
                            .text_color(kit::row_metadata_colour(selected, cx))
                            .tooltip(kit::title_tooltip(caption))
                    }))
                    .children(navigation.next());
                card.child(
                    kit::as_inset(div().id(("review-samples", ix)), cx)
                        .role(Role::Group)
                        .aria_label(i18n::fmt(Key::ReviewSamples, &[("label", &label)], cx))
                        .flex()
                        .flex_col()
                        .px(kit::SPACE_2)
                        .py(kit::SPACE_1)
                        .child(controls)
                        .children(quote),
                )
            },
        )
        .when(!row.readable, |el| {
            el.child(kit::retry_line_with_id(
                ("review-unreadable", ix),
                ("review-retry", ix),
                i18n::t(Key::ReviewUnreadable, cx),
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
                            i18n::t(Key::ReviewNoSample, cx)
                        } else {
                            i18n::t(Key::ReviewNoRecording, cx)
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
                i18n::t(Key::ReviewSaving, cx),
                cx,
            ))
        })
        .children(samples.status(("review-sample-status", ix), &self.playback, cx))
        .child(
            div()
                .id(("review-row-actions", ix))
                .role(Role::Group)
                .aria_label(i18n::fmt(Key::ReviewRowActions, &[("label", &label)], cx))
                .flex()
                .flex_wrap()
                .items_center()
                .gap(kit::SPACE_2)
                .key_context("ReviewActions")
                .child(decisions),
        )
        .children(samples.line(("review-sample-line", ix), &self.cursor, cx))
    }
}

struct RowContent<'a> {
    proposed: Option<&'a str>,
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
    dismissed: bool,
}
