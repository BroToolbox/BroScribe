use crate::ui::kit::Checkbox;
use gpui::{Refineable as _, base::Disableable as _};

use super::*;
use crate::views::review::render::VIRTUAL_QUEUE_MIN;
use crate::views::speaker_review::{SampleButtons, SamplePresentation};

#[derive(Clone, Copy)]
enum ListKind {
    Meetings,
    Answers,
}

fn key_hint(key: &'static str) -> Option<Kbd> {
    Keystroke::parse(key).ok().map(Kbd::new)
}

impl ReviewView {
    fn focus_reference_button(
        &self,
        option: &FocusOption,
        row: &RowKey,
        cx: &Context<Self>,
    ) -> Option<Div> {
        let naming = self.naming.as_ref().filter(|naming| &naming.key == row)?;
        naming.reference_voices.get(&option.person)?;
        let person = option.person.clone();
        let generation = naming.generation;
        let key = SharedString::from(format!("{REFERENCE_PREFIX}{person}"));
        let play_key = key.clone();
        let active = self.playback.is_playing(&key) || self.playback.is_pending(&key);
        let name = &option.name;
        let label = format!("Play {name}'s voice");
        let play = kit::design_button(
            key.clone(),
            if active {
                "Stop".to_owned()
            } else {
                label.clone()
            },
            kit::ActionStyle {
                size: kit::ActionSize::Small,
                ..Default::default()
            },
            cx,
            move |this: &mut Self, _, cx| {
                if let Some(clip) = this
                    .naming
                    .as_ref()
                    .filter(|naming| naming.generation == generation)
                    .and_then(|naming| naming.reference_voices.get(&person))
                    .cloned()
                {
                    let state = this.state.clone();
                    this.playback
                        .toggle(play_key.clone(), clip, &state, cx, playback_of);
                }
            },
        )
        .tab_stop(true)
        .accessibility_label(if active {
            format!("Stop {name}'s voice")
        } else {
            format!("{label}, a saved sample of their known voice")
        });
        Some(div().min_w_0().child(kit::focus_target(play)).children(
            self.playback.status_of(&key).map(|status| {
                kit::status_line(
                    SharedString::from(format!("{key}/status")),
                    if self.playback.is_pending(&key) {
                        StatusKind::Pending
                    } else {
                        StatusKind::Failed
                    },
                    status.to_owned(),
                    cx,
                )
            }),
        ))
    }

    fn identify_progress(
        &self,
        key: &RowKey,
        total: usize,
        cx: &Context<Self>,
    ) -> Option<gpui::Stateful<Div>> {
        let focus = self.focus.as_ref()?;
        let answered = focus.answers().len();
        let theme = cx.theme();
        let track = crate::ui::brand::brand(cx).meter_track;
        let bar = div()
            .id("identify-progress")
            .role(Role::ProgressIndicator)
            .aria_label("Voices answered")
            .aria_numeric_value(answered as f64)
            .aria_max_numeric_value(total as f64)
            .aria_value(format!("{answered} of {total} answered"))
            .w(gpui::rems(12.))
            .max_w_full()
            .flex()
            .items_center()
            .gap(kit::SPACE_1);
        Some(if total <= 12 {
            bar.children(focus.seen.iter().map(|voice| {
                let current = voice == key;
                let fill = if focus.answers().iter().any(|answer| &answer.key == voice) {
                    theme.primary
                } else if focus.skipped.contains(voice) {
                    theme.input
                } else {
                    track
                };
                div().flex_1().h(kit::SPACE_2).rounded_full().when_else(
                    current,
                    |segment| segment.border_2().border_color(theme.primary),
                    |segment| segment.bg(fill),
                )
            }))
        } else {
            bar.child(
                div()
                    .w_full()
                    .h(kit::SPACE_2)
                    .rounded_full()
                    .bg(track)
                    .child(
                        div()
                            .h_full()
                            .w(gpui::relative(answered as f32 / total as f32))
                            .rounded_full()
                            .bg(theme.primary),
                    ),
            )
        })
    }

    pub(in crate::views::review) fn render_focus(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<Div> {
        let phase = self.focus_phase();
        let snapshot = self.displayed_snapshot();
        let options = self
            .focus_row()
            .map_or_else(Vec::new, |row| self.focus_options(row, cx));
        let heard_key = match phase {
            Phase::Voice(ix) => self.rows.get(ix).map(ReviewRow::key),
            _ => None,
        };
        if self.heard_list_key != heard_key {
            self.heard_list.reset();
            self.heard_list_key = heard_key.clone();
        }
        if phase != Phase::Finished && self.finish_list.state.item_count() > 0 {
            self.finish_list.reset();
        }
        let view = cx.weak_entity();
        window.defer(cx, move |window, cx| {
            let _ = view.update(cx, |view, cx| {
                view.ensure_focus_picker(window, cx);
                view.read_waveform(cx);
            });
        });
        let theme = cx.theme();
        let scope_title = self.focus.as_ref().and_then(|f| f.scope.clone()).map(|m| {
            self.rows
                .iter()
                .find(|r| r.entry.item.meeting_id == m)
                .and_then(|r| r.entry.item.meeting_title.clone())
                .unwrap_or_else(|| "this meeting".to_owned())
        });
        let rows: Vec<_> = self
            .scoped_rows()
            .into_iter()
            .map(|(_, key, label)| (key, label))
            .collect();
        let progress = self.focus.as_ref().map(|focus| focus.progress(&rows));
        let heading = match phase {
            Phase::Voice(_) => {
                let (at, total) = progress.unwrap_or((1, 1));
                format!("Identify voices · {at} of {total}")
            }
            Phase::Duplicate(ix) => {
                let total = self.identity.snapshot.duplicates.len();
                format!("Possible duplicates · {} of {total}", ix + 1)
            }
            Phase::Loading => "Identify voices".to_owned(),
            Phase::Finished => "Identify voices · finished".to_owned(),
        };
        let available = window.viewport_size().width / window.rem_size();
        let compact = available < 48.;
        let stack_header = available < 27.;
        let header_padding = if compact { kit::SPACE_4 } else { kit::SPACE_6 };
        let leave = kit::design_button(
            "identify-leave",
            "Done for now",
            kit::ActionStyle {
                variant: kit::ActionVariant::Ghost,
                before: Some(gpui::assets::IconName::ArrowLeft),
                ..Default::default()
            },
            cx,
            |this: &mut Self, window, cx| this.leave_focus(window, cx),
        )
        .tooltip("Back to the review queue (Esc)")
        .children(key_hint("escape"));
        let legend = match phase {
            Phase::Voice(_) => Some(
                "1–3 choose · Enter confirm · N search · D can’t tell · R not this person · S skip · Space play",
            ),
            Phase::Duplicate(_) => Some("S skip"),
            _ => None,
        };
        let mut legend_line = div()
            .debug_selector(|| "identify-key-legend".into())
            .text_right()
            .text_role(TextRole::Caption)
            .text_color(theme.muted_foreground)
            .whitespace_nowrap();
        let legend = legend.filter(|text| {
            if available < 62. {
                return false;
            }
            // The header has three equal flex cells separated by two gaps.
            let rem = window.rem_size();
            let insets = (header_padding.to_pixels(rem) + kit::SPACE_2.to_pixels(rem)) * 2.;
            let cell = (window.viewport_size().width - insets) / 3.;
            let mut style = window.text_style();
            style.refine(legend_line.text_style());
            window
                .text_system()
                .shape_line(
                    (*text).into(),
                    style.font_size.to_pixels(rem),
                    &[style.to_run(text.len())],
                    None,
                )
                .width
                <= cell
        });
        let header = div()
            .id("identify-header")
            .role(Role::Group)
            .aria_label("Identify voices")
            .flex()
            .items_center()
            .justify_between()
            .gap(kit::SPACE_2)
            .when(stack_header, |header| header.flex_col().items_start())
            .child(div().flex_1().min_w_0().child(leave))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .items_center()
                    .text_center()
                    .gap(kit::SPACE_1)
                    .when(stack_header, |header| header.self_center().w_full())
                    .child(
                        crate::ui::text_line("identify-title", Role::Heading, heading)
                            .debug_selector(|| "identify-title".into())
                            .aria_level(1)
                            .text_role(TextRole::Subheading),
                    )
                    .children(
                        heard_key
                            .as_ref()
                            .zip(progress)
                            .and_then(|(key, (_, total))| self.identify_progress(key, total, cx)),
                    )
                    .children(scope_title.map(|t| {
                        crate::ui::text_line("identify-scope", Role::Label, t)
                            .text_role(TextRole::Caption)
                            .text_color(theme.muted_foreground)
                    })),
            )
            .when(!stack_header, |header| {
                header.child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .children(legend.map(|text| legend_line.child(text))),
                )
            });
        let dismissal = self.undo.as_ref().map(|undo| undo.generation);
        let undo = self
            .identity
            .can_replay(false)
            .then(|| self.replay_target(false))
            .flatten();
        let redo = self.replay_target(true);
        let body = match phase {
            Phase::Loading if self.error.is_some() => {
                kit::retry_line("identify-load-error", self.summary(), cx, |this, _, cx| {
                    this.reload(cx);
                })
                .into_any_element()
            }
            Phase::Loading => kit::status_line(
                "identify-loading",
                StatusKind::Pending,
                "Reading the review queue…",
                cx,
            )
            .into_any_element(),
            Phase::Voice(ix) => self
                .render_focus_voice(ix, &options, compact, window, cx)
                .into_any_element(),
            Phase::Duplicate(ix) => self.render_focus_duplicate(ix, cx).into_any_element(),
            Phase::Finished => self
                .render_focus_finish(&rows, window, cx)
                .into_any_element(),
        };
        let mut recheck = self.render_review_recheck(cx);
        let active_recheck = if recheck
            .as_ref()
            .is_some_and(|(phase, _)| *phase != StatusKind::Done)
        {
            recheck.take().map(|(_, element)| element)
        } else {
            None
        };
        div()
            .id("identify")
            .role(Role::Main)
            .aria_label("Identify voices")
            .key_context("IdentifyVoices")
            .track_focus(&self.focus_handle.clone().tab_index(0).tab_stop(true))
            .capture_key_down(cx.listener(move |this, event, window, cx| {
                this.handle_focus_key(snapshot, &options, event, window, cx);
            }))
            .on_action(cx.listener(move |this, _: &Undo, _, cx| {
                if let Some(generation) = dismissal {
                    this.undo_shown(generation, cx);
                } else if let Some(target) = &undo {
                    this.replay_shown(false, target, cx);
                } else {
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(move |this, _: &Redo, _, cx| {
                if let Some(target) = &redo {
                    this.replay_shown(true, target, cx);
                } else {
                    cx.propagate();
                }
            }))
            .size_full()
            .flex()
            .flex_col()
            .text_color(theme.foreground)
            .child(
                header
                    .flex_none()
                    .pl(header_padding)
                    .pr(header_padding)
                    .py(kit::SPACE_2)
                    .border_b_1()
                    .border_color(theme.border),
            )
            .child(
                kit::scroll_y("identify-card")
                    .track_scroll(&self.identify_scroll)
                    .debug_selector(|| "identify-card".into())
                    .role(Role::Group)
                    .aria_label("Identify voice details")
                    .flex_1()
                    .min_h_0()
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .justify_center()
                            .pl(if compact { kit::SPACE_4 } else { kit::SPACE_6 })
                            .pr(if compact { kit::SPACE_4 } else { kit::SPACE_6 })
                            .py(if compact { kit::SPACE_2 } else { kit::SPACE_8 })
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .w_full()
                                    .max_w(gpui::rems(46.))
                                    .gap(kit::SPACE_4)
                                    .children(self.render_pending_merge(cx).map(kit::focus_target))
                                    .children(self.render_activity(window, cx))
                                    .children(active_recheck.map(kit::focus_target))
                                    .child(kit::focus_target(body))
                                    .child(kit::focus_target(self.render_history_controls(cx)))
                                    .children(
                                        recheck.map(|(_, element)| kit::focus_target(element)),
                                    ),
                            ),
                    ),
            )
    }

    fn render_focus_voice(
        &self,
        ix: usize,
        options: &[FocusOption],
        compact: bool,
        window: &Window,
        cx: &Context<Self>,
    ) -> gpui::Stateful<Div> {
        let theme = cx.theme();
        let Some(row) = self.rows.get(ix) else {
            return div().id("identify-empty");
        };
        let item = &row.entry.item;
        let key = row.key();
        let readable = row.fence.is_some();
        let writing = self.saving.is_some() || self.identity.saving;
        let enabled = readable && !writing;
        let group = self.displayed_group(&key);
        let snapshot = self.displayed_snapshot();
        let meeting = meeting_title(item.meeting_title.as_deref());
        let context = match group {
            Some(group) if group.meeting_count() > 1 => format!(
                "{} · heard in {} meetings · {} of speech",
                speaker_name(item.speaker_id),
                group.meeting_count(),
                speech_length(item.talk_s, false)
            ),
            _ => format!(
                "{} · {} · {} of speech",
                speaker_name(item.speaker_id),
                local_date(&item.started_at),
                speech_length(item.talk_s, false)
            ),
        };
        let label = label_of(key.1, item.meeting_title.as_deref());
        let pkey = playback_key(&key);
        let samples = SampleControls {
            key: &pkey,
            speaker: &label,
            clips: &row.samples,
            playable: row.source.is_some(),
            tab_stop: true,
            keyboard: Some(SampleKeyboard {
                actions: [&PlaySample, &PreviousSample, &NextSample],
                context: "IdentifyVoices",
            }),
        };
        let SampleButtons { play, navigation } = samples.sample_buttons(
            &self.cursor,
            &self.playback,
            Some(SamplePresentation::Player(if compact {
                kit::CONTROL_LG
            } else {
                gpui::rems(4.5)
            })),
            cx,
            (
                |this: &mut Self, _, cx| this.play_selected(cx),
                |this: &mut Self, forward, _, cx| this.step_selected(forward, cx),
            ),
        );
        let quotes = row
            .entry
            .sample_text
            .iter()
            .take(2)
            .enumerate()
            .map(|(qi, text)| {
                let timestamp = row
                    .samples
                    .iter()
                    .find(|clip| clip.text.trim() == text.trim());
                let source = timestamp.map_or_else(
                    || meeting.to_owned(),
                    |clip| {
                        format!(
                            "{meeting} · {}",
                            crate::ui::format::format_clock(clip.start)
                        )
                    },
                );
                div()
                    .id(("identify-quote", qi))
                    .role(Role::Group)
                    .aria_label(format!("Transcript excerpt {idx}", idx = qi + 1))
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(kit::SPACE_1)
                    .pl(kit::SPACE_3)
                    .border_l_2()
                    .border_color(theme.border)
                    .child(
                        crate::ui::text_line(
                            ("identify-quote-text", qi),
                            Role::Label,
                            format!("“{}”", text.trim()),
                        )
                        .text_role(TextRole::Reading),
                    )
                    .child(
                        crate::ui::text_line(("identify-quote-source", qi), Role::Label, source)
                            .text_role(TextRole::Caption)
                            .text_color(theme.muted_foreground),
                    )
            });
        let excerpts = div()
            .flex()
            .when(
                window.viewport_size().width < window.rem_size() * 34.,
                |quotes| quotes.flex_col(),
            )
            .gap(kit::SPACE_3)
            .children(quotes);
        // Keep the player and its decisions in the first compact viewport.
        // The transcript evidence follows in the same scroll.
        let (leading_quotes, trailing_quotes) = if compact {
            (None, Some(excerpts))
        } else {
            (Some(excerpts), None)
        };
        let staged = self
            .staged_name
            .as_ref()
            .filter(|staged| staged.key == key && row.fence.as_ref() == Some(&staged.fence));
        let chosen = staged
            .and_then(|staged| match &staged.action {
                Action::Accept(person)
                | Action::Name {
                    choice: PersonChoice::Existing(person),
                    ..
                } => Some(person),
                _ => None,
            })
            .or_else(|| {
                self.identification_for(&key)
                    .and_then(|preview| preview.person())
            });
        let option_rows = options.iter().enumerate().map(|(oi, option)| {
            let score = option
                .score
                .map(crate::views::person_picker::voice_score)
                .map_or_else(String::new, |s| format!(" · {s}"));
            let detail = format!("{}{score}", option.why);
            let aria = format!("{}, {detail}", option.name);
            let selected = chosen == Some(&option.person);
            let detail = if selected {
                format!("Chosen · {detail}")
            } else {
                detail
            };
            let who = option.name.clone();
            let choice = option.clone();
            let choose = kit::disable_with_reason(
                Button::new(("identify-option", oi))
                    .ghost()
                    .outline()
                    .toggled(selected)
                    .accessibility_label(aria)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if this.require_displayed_snapshot(snapshot, cx) {
                            this.focus_choose(choice.clone(), cx);
                        }
                        cx.stop_propagation();
                    })),
                !enabled,
                "This voice is temporarily unavailable.",
                cx,
            )
            .w_full()
            .h_auto()
            .min_h(kit::CONTROL_LG)
            .p(kit::SPACE_2)
            .border_color(theme.input)
            .when(selected, |option| {
                option.bg(theme.list_active).border_color(theme.primary)
            })
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(kit::SPACE_2)
                    .children(key_hint(["1", "2", "3"][oi]))
                    .child(kit::person_avatar(
                        ("identify-option-avatar", oi),
                        kit::AvatarIdentity::Suggested { name: &option.name },
                        kit::AvatarSize::Lg,
                        cx,
                    ))
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .flex()
                            .flex_col()
                            .text_left()
                            .whitespace_normal()
                            .child(div().text_role(TextRole::Subheading).child(who))
                            .child(
                                crate::ui::text_line(
                                    ("identify-option-detail", oi),
                                    Role::Label,
                                    detail,
                                )
                                .text_role(TextRole::Caption)
                                .text_color(theme.muted_foreground),
                            ),
                    ),
            );
            div()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(kit::SPACE_1)
                .child(kit::focus_target(choose))
                .children(self.focus_reference_button(option, &key, cx))
        });
        let choose_heading = if options.is_empty() {
            "Search or add a person"
        } else if accept_target(item).is_some() {
            "Is it…"
        } else {
            "No suggestion. Closest voices:"
        };
        let has_suggestion = accept_target(item).is_some();
        let selected_count = self
            .identification_for(&key)
            .map(|preview| preview.selected_meeting_count())
            .or_else(|| {
                group.map(|group| {
                    group
                        .meeting_members
                        .iter()
                        .filter(|indices| {
                            self.focus_includes(&key, &group.members[indices[0]].0.meeting_id)
                        })
                        .count()
                })
            });
        let dismiss_label = selected_count.map_or_else(
            || "Can't tell".to_owned(),
            |n| {
                format!(
                    "Can't tell · {} selected",
                    crate::ui::format::count(n as u64, "meeting", "meetings")
                )
            },
        );
        let reject_label = selected_count.map_or_else(
            || "Not this person".to_owned(),
            |n| {
                format!(
                    "Not this person · {} selected",
                    crate::ui::format::count(n as u64, "meeting", "meetings")
                )
            },
        );
        let can_answer = enabled && selected_count != Some(0);
        let search = self
            .naming
            .as_ref()
            .filter(|n| n.key == key && self.identity.identify.is_none())
            .map(|n| {
                div()
                    .w_full()
                    .max_w(gpui::rems(28.))
                    .flex()
                    .flex_col()
                    .gap(kit::SPACE_1)
                    .child(
                        crate::ui::text_line(
                            "identify-search-label",
                            Role::Label,
                            "Someone else, or someone new",
                        )
                        .debug_selector(|| "identify-search-label".into())
                        .text_role(TextRole::Caption)
                        .text_color(theme.muted_foreground),
                    )
                    .child(n.picker.clone())
            });
        let (early_search, late_search) = if compact {
            (None, search)
        } else {
            (search, None)
        };
        let confirm = if self.identity.identify.is_none() && enabled {
            staged
                .map(|staged| staged.name.as_str())
                .or_else(|| {
                    options
                        .iter()
                        .find(|option| option.suggested)
                        .map(|option| option.name.as_str())
                })
                .map(|name| {
                    let label = if let Some(meetings) = selected_count {
                        format!(
                            "Review link to {name} in {}…",
                            crate::ui::format::count(meetings as u64, "meeting", "meetings")
                        )
                    } else {
                        self.focus_link_label(name, row)
                    };
                    kit::design_button(
                        "identify-confirm-single",
                        label,
                        kit::ActionStyle {
                            variant: kit::ActionVariant::Primary,
                            size: kit::ActionSize::Large,
                            disabled_reason: (selected_count == Some(0))
                                .then_some("Select at least one meeting.".into()),
                            ..Default::default()
                        },
                        cx,
                        move |this, window, cx| {
                            if this.require_displayed_snapshot(snapshot, cx) {
                                this.confirm_focus_name(window, cx);
                            }
                        },
                    )
                    .children(key_hint("enter"))
                })
        } else {
            None
        };
        let foot = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .child(
                button(
                    "identify-cant-tell",
                    dismiss_label,
                    can_answer,
                    cx,
                    move |this: &mut Self, _, cx| {
                        if this.require_displayed_snapshot(snapshot, cx) {
                            this.focus_group_decision(false, cx);
                        }
                    },
                )
                .outline()
                .tooltip("Set this voice aside without naming it. Restore it from Dismissed.")
                .children(key_hint("d")),
            )
            .when(has_suggestion, |el| {
                el.child(
                    button(
                        "identify-reject",
                        reject_label,
                        can_answer,
                        cx,
                        move |this: &mut Self, _, cx| {
                            if this.require_displayed_snapshot(snapshot, cx) {
                                this.focus_group_decision(true, cx);
                            }
                        },
                    )
                    .outline()
                    .tooltip("BroScribe won’t suggest this person for this voice again")
                    .children(key_hint("r")),
                )
            })
            .child(
                button(
                    "identify-skip",
                    "Skip",
                    !writing,
                    cx,
                    |this: &mut Self, _, cx| this.focus_skip(cx),
                )
                .ghost()
                .tooltip("Leave it for later; it stays in the review queue")
                .children(key_hint("s")),
            );
        div()
            .id("identify-voice")
            .flex()
            .flex_col()
            .gap(if compact { kit::SPACE_2 } else { kit::SPACE_6 })
            .child(
                div()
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
                                crate::ui::text_line("identify-context", Role::Label, context)
                                    .text_role(TextRole::Caption)
                                    .text_color(theme.muted_foreground),
                            )
                            .when(group.is_none(), |context| {
                                let key = key.clone();
                                context.child(kit::text_action(
                                    "identify-heard-single",
                                    meeting.to_owned(),
                                    cx,
                                    move |this: &mut Self, _, cx| this.open_meeting(&key, cx),
                                ))
                            }),
                    )
                    .child(
                        crate::ui::heading("identify-question", question(item))
                            .debug_selector(|| "identify-question".into())
                            .text_role(if compact {
                                TextRole::Title
                            } else {
                                TextRole::Display
                            }),
                    ),
            )
            .when(!readable, |el| {
                el.child(kit::retry_line_with_id(
                    "identify-unreadable",
                    "identify-retry",
                    "Can’t read this meeting",
                    cx,
                    |this, _, cx| this.reload(cx),
                ))
            })
            .child(
                kit::card("identify-player", cx)
                    .p(if compact { kit::SPACE_2 } else { kit::SPACE_4 })
                    .child(
                        div()
                            .id("identify-samples")
                            .role(Role::Group)
                            .aria_label(format!("Voice samples of {label}"))
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(kit::SPACE_3)
                            .child(kit::focus_target(play))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(gpui::rems(9.))
                                    .max_w_full()
                                    .flex()
                                    .flex_col()
                                    .gap(kit::SPACE_1)
                                    .children(self.render_waveform(compact, cx))
                                    .children(samples.clip_caption(&self.cursor).map(|caption| {
                                        crate::ui::text_line(
                                            "identify-sample-caption",
                                            Role::Label,
                                            format!("{caption} · {meeting}"),
                                        )
                                        .text_role(TextRole::Caption)
                                        .text_color(theme.muted_foreground)
                                    })),
                            )
                            .child(
                                div()
                                    .flex()
                                    .gap(kit::SPACE_1)
                                    .children(navigation.into_iter().map(kit::focus_target)),
                            ),
                    )
                    .children(samples.line("identify-sample-line", &self.cursor, cx))
                    .children(self.playback.status_of(&pkey).map(|words| {
                        kit::status_line(
                            "identify-sample-status",
                            StatusKind::Info,
                            words.to_owned(),
                            cx,
                        )
                    }))
                    .when(row.source.is_none() || row.samples.is_empty(), |el| {
                        el.child(
                            crate::ui::text_line(
                                "identify-no-sample",
                                Role::Label,
                                if row.source.is_some() {
                                    "No voice sample for this speaker."
                                } else {
                                    "Recording unavailable."
                                },
                            )
                            .text_role(TextRole::Caption),
                        )
                    }),
            )
            .children(leading_quotes)
            .children(self.render_heard(row, enabled, window, cx))
            .children(row.entry.identity_conflict.clone().map(|text| {
                crate::ui::text_line("identify-conflict", Role::Label, text)
                    .text_role(TextRole::Caption)
            }))
            .child(
                div()
                    .id("identify-choose")
                    .role(Role::Group)
                    .aria_label("Who is it")
                    .flex()
                    .flex_col()
                    .gap_2()
                    .when(!compact || !options.is_empty(), |choose| {
                        choose.child(
                            crate::ui::text_line(
                                "identify-choose-heading",
                                Role::Heading,
                                choose_heading,
                            )
                            .aria_level(2)
                            .text_role(TextRole::Label),
                        )
                    })
                    .when(!options.is_empty(), |choose| {
                        choose.child(
                            div()
                                .grid()
                                .grid_cols(
                                    if window.viewport_size().width < window.rem_size() * 34. {
                                        1
                                    } else if compact {
                                        options.len().min(2) as u16
                                    } else {
                                        options.len() as u16
                                    },
                                )
                                .gap(kit::SPACE_2)
                                .children(option_rows),
                        )
                    })
                    .children(early_search.map(kit::focus_target))
                    .children(
                        self.render_identity_preview(&key, cx)
                            .map(kit::focus_target),
                    )
                    .children(confirm.map(kit::focus_target))
                    .children(late_search.map(kit::focus_target)),
            )
            .when(self.saving.as_ref().is_some_and(|(k, _)| *k == key), |el| {
                el.child(kit::status_line(
                    "identify-saving",
                    StatusKind::Pending,
                    "Saving…",
                    cx,
                ))
            })
            .child(kit::focus_target(foot))
            .children(trailing_quotes)
    }

    fn render_heard(
        &self,
        row: &ReviewRow,
        enabled: bool,
        window: &Window,
        cx: &Context<Self>,
    ) -> Option<gpui::Stateful<Div>> {
        let key = row.key();
        let count = self.heard_group(&key)?.meeting_count();
        Some(
            kit::desk_card("identify-heard", cx)
                .gap(kit::SPACE_2)
                .p(kit::SPACE_3)
                .child(kit::card_header(
                    "identify-heard-heading",
                    "Where it was heard",
                    None,
                    [],
                    cx,
                ))
                .child(self.identify_list(
                    "identify-heard-list",
                    "Meetings where this voice was heard",
                    ListKind::Meetings,
                    count,
                    self.list_rows(
                        &self.heard_list.state,
                        (count, super::super::render::RowStops::Every),
                        window,
                        cx,
                        move |this, ix, _, cx| {
                            this.render_heard_meeting(&key, ix, enabled, cx)
                                .into_any_element()
                        },
                    ),
                    cx,
                )),
        )
    }

    fn heard_group(&self, key: &RowKey) -> Option<&identity::Group> {
        self.displayed_group(key).map(Arc::as_ref)
    }

    fn render_heard_meeting(
        &self,
        key: &RowKey,
        ix: usize,
        enabled: bool,
        cx: &Context<Self>,
    ) -> gpui::Stateful<Div> {
        let row = div().id(("identify-heard-row", ix)).role(Role::ListItem);
        let Some(group) = self.heard_group(key) else {
            return row;
        };
        let Some(indices) = group.meeting_members.get(ix) else {
            return row;
        };
        let (occurrence, clip) = &group.members[indices[0]];
        let meeting = &occurrence.meeting_id;
        let total = indices.len();
        let (eligible, selected) = self.identification_for(key).map_or_else(
            || {
                (
                    total,
                    if self.focus_includes(key, meeting) {
                        total
                    } else {
                        0
                    },
                )
            },
            |preview| {
                (
                    indices.iter().filter(|&&ix| preview.eligible(ix)).count(),
                    indices.iter().filter(|&&ix| preview.chosen(ix)).count(),
                )
            },
        );
        let mixed = selected > 0 && selected < total;
        let explanation = match eligible {
            0 => Some("Earlier speaker decisions exclude this meeting from the link.".into()),
            n if n < total => Some(format!(
                "{n} of {total} voices can be linked. Earlier speaker decisions exclude the others."
            )),
            _ => None,
        };
        let title = meeting_title(occurrence.meeting_title.as_deref()).to_owned();
        let select_key = key.clone();
        let select_meeting = meeting.clone();
        let open_meeting = meeting.clone();
        let snapshot = self.displayed_snapshot();
        let checkbox = Checkbox::new(("identify-heard-include", ix))
            .label(title.clone())
            .checked(selected == total)
            .indeterminate(mixed)
            .disabled(!enabled || eligible == 0)
            .on_change(cx.listener(move |this, checked: &bool, _, cx| {
                if this.require_displayed_snapshot(snapshot, cx) {
                    this.focus_include(
                        select_key.clone(),
                        select_meeting.clone(),
                        *checked && !mixed,
                        cx,
                    );
                }
            }));
        row.flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(kit::SPACE_3)
                    .child(checkbox)
                    .children(clip.as_ref().map(|clip| {
                        self.identity_play(
                            ("identify-heard-play", ix),
                            format!("identify-heard/{meeting}").into(),
                            clip.clone(),
                            cx,
                        )
                    }))
                    .child(
                        kit::text_action(
                            ("identify-heard-open", ix),
                            "Open meeting",
                            cx,
                            move |this: &mut Self, _, cx| {
                                this.state.update(cx, |state, cx| {
                                    state.open_meeting(open_meeting.clone(), cx)
                                })
                            },
                        )
                        .accessibility_label(format!("Open meeting: {title}"))
                        .when(self.heard_list.target == Some(ix), |button| {
                            button.track_focus(&self.heard_list.row_focus)
                        }),
                    ),
            )
            .children(explanation.map(|words| {
                crate::ui::text_line(("identify-heard-excluded", ix), Role::Label, words)
                    .text_role(TextRole::Caption)
            }))
    }

    fn render_focus_duplicate(&self, ix: usize, cx: &Context<Self>) -> gpui::Stateful<Div> {
        let Some(duplicate) = self.identity.snapshot.duplicates.get(ix) else {
            return div().id("identify-empty");
        };
        let enabled = !self.identity.saving
            && self.saving.is_none()
            && self.identity.snapshot.pending.is_none();
        div()
            .id("identify-duplicate")
            .flex()
            .flex_col()
            .gap_3()
            .max_w(gpui::rems(44.))
            .child(crate::ui::heading(
                "identify-duplicate-question",
                format!(
                    "Is {} the same person as {}?",
                    duplicate.names[0], duplicate.names[1]
                ),
            ))
            .child(
                crate::ui::text_line(
                    "identify-duplicate-hint",
                    Role::Label,
                    "Merging keeps one profile and moves the other’s meetings, notes and voice samples to it.",
                )
                .text_role(TextRole::Caption)
                .text_color(cx.theme().muted_foreground),
            )
            .child(kit::focus_target(self.render_duplicate(ix, duplicate, enabled, cx)))
            .child(
                button(
                    "identify-duplicate-skip",
                    "Skip",
                    enabled,
                    cx,
                    |this: &mut Self, _, cx| this.focus_skip(cx),
                )
                .ghost()
                .tooltip("Leave it for later; it stays under Possible duplicates")
                .children(key_hint("s")),
            )
    }

    fn render_focus_finish(
        &self,
        rows: &[(RowKey, String)],
        window: &Window,
        cx: &Context<Self>,
    ) -> gpui::Stateful<Div> {
        let Some(focus) = &self.focus else {
            return div().id("identify-empty");
        };
        let answers = focus.answers();
        let skipped = focus.skipped_count(rows);
        let heading = if answers.is_empty() && skipped == 0 {
            if focus.scope.is_some() {
                "No voices to identify in this meeting"
            } else {
                "No voices to identify"
            }
        } else if skipped == 0 {
            "All voices answered"
        } else {
            "Done for now"
        };
        let meetings: HashSet<_> = answers
            .iter()
            .filter_map(|answer| focus.changed_meetings.get(&answer.key))
            .flatten()
            .collect();
        let mut words = vec![crate::ui::format::count(
            answers.len() as u64,
            "voice answered",
            "voices answered",
        )];
        if !meetings.is_empty() {
            words.push(crate::ui::format::count(
                meetings.len() as u64,
                "meeting named in",
                "meetings named in",
            ));
        }
        if skipped > 0 {
            words.push(format!("{skipped} skipped, still in the review queue"));
        }
        let back = button(
            "identify-finish-back",
            "Back to the review queue",
            true,
            cx,
            |this: &mut Self, window, cx| this.leave_focus(window, cx),
        );
        let again = (skipped > 0).then(|| {
            button(
                "identify-finish-skipped",
                format!("Go over skipped voices ({skipped})"),
                true,
                cx,
                |this: &mut Self, _, cx| {
                    if let Some(focus) = this.focus.as_mut() {
                        focus.revisit_skipped();
                    }
                    this.focus_sync(cx);
                    cx.notify();
                },
            )
        });
        div()
            .id("identify-finish")
            .flex()
            .flex_col()
            .gap_3()
            .child(kit::empty_state(
                "identify-finish-title",
                heading,
                crate::ui::text_line("identify-finish-summary", Role::Status, words.join(" · ")),
                true,
                Some(back),
                again,
                cx,
            ))
            .when(!answers.is_empty(), |el| {
                el.child(self.identify_list(
                    "identify-results",
                    "Answered voices",
                    ListKind::Answers,
                    answers.len(),
                    self.list_rows(
                        &self.finish_list.state,
                        (answers.len(), super::super::render::RowStops::None),
                        window,
                        cx,
                        |this, ix, _, cx| this.render_answer(ix, cx),
                    ),
                    cx,
                ))
            })
    }

    fn render_answer(&self, ix: usize, cx: &Context<Self>) -> AnyElement {
        let item = div().id(("identify-result", ix)).role(Role::ListItem);
        let Some(answer) = self
            .focus
            .as_ref()
            .and_then(|focus| focus.answers().get(ix))
        else {
            return item.into_any_element();
        };
        let target = self.finish_list.target == Some(ix);
        let row = item
            .aria_label(format!("{}: {}", answer.voice, answer.outcome))
            .when(target, |item| item.track_focus(&self.finish_list.row_focus))
            .flex()
            .flex_wrap()
            .gap_2()
            .px_3()
            .py_2()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(div().text_role(TextRole::Label).child(answer.voice.clone()))
            .when_else(
                answer.outcome.starts_with("Named "),
                |row| row.child(kit::badge(BadgeTone::Named, answer.outcome.clone(), cx)),
                |row| {
                    row.child(
                        div()
                            .text_role(TextRole::Caption)
                            .text_color(cx.theme().muted_foreground)
                            .child(answer.outcome.clone()),
                    )
                },
            );
        if target {
            kit::focus_ring(&self.finish_list.row_focus, row).into_any_element()
        } else {
            row.into_any_element()
        }
    }

    /// A list of `rows`; from [`VIRTUAL_QUEUE_MIN`] rows on, the list itself
    /// is a Tab stop whose keys move through them, ringed (never filled)
    /// while it holds keyboard focus.
    fn identify_list(
        &self,
        id: &'static str,
        name: &'static str,
        kind: ListKind,
        count: usize,
        rows: impl IntoIterator<Item = AnyElement>,
        cx: &Context<Self>,
    ) -> AnyElement {
        let list = match kind {
            ListKind::Meetings => &self.heard_list,
            ListKind::Answers => &self.finish_list,
        };
        let focusable = count >= VIRTUAL_QUEUE_MIN;
        let element = div()
            .id(id)
            .role(Role::List)
            .aria_label(name)
            .flex()
            .flex_col()
            .when(focusable, |element| {
                element
                    .track_focus(&list.focus.clone().tab_stop(true))
                    .on_key_down(cx.listener(move |this, event, window, cx| {
                        this.identify_list_keys(kind, event, window, cx);
                    }))
            })
            .children(rows);
        if focusable {
            kit::focus_ring(&list.focus, element).into_any_element()
        } else {
            element.into_any_element()
        }
    }

    fn identify_list_keys(
        &mut self,
        kind: ListKind,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let state = match kind {
            ListKind::Meetings => &self.heard_list.state,
            ListKind::Answers => &self.finish_list.state,
        }
        .clone();
        let Some(target) = self.secondary_list_keys(&state, event, cx) else {
            return;
        };
        let list = match kind {
            ListKind::Meetings => &mut self.heard_list,
            ListKind::Answers => &mut self.finish_list,
        };
        list.target = Some(target);
        list.row_focus.focus(window, cx);

        let viewport = self.identify_scroll.bounds();
        let nested = state.viewport_bounds();
        if nested.top() < viewport.top() || nested.bottom() > viewport.bottom() {
            let mut offset = self.identify_scroll.offset();
            offset.y += viewport.top() - nested.top();
            self.identify_scroll.set_offset(offset);
        }
    }
}
