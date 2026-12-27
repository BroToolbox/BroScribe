use super::*;

impl ReviewView {
    pub(in crate::views::review) fn render_history_controls(&self, cx: &Context<Self>) -> Div {
        let button_for = |id, redo: bool, label: &'static str, entry: Option<&HistoryEntry>| {
            let target = self.replay_target(redo);
            let live = !redo && entry.is_none() && self.latest_live_naming.is_some();
            let enabled = self.saving.is_none()
                && !self.identity.saving
                && (self.identity.can_replay(redo) || live);
            let action = if live {
                i18n::t(Key::ReviewUndoLive, cx).to_owned()
            } else {
                entry.map_or_else(
                    || label.to_owned(),
                    |entry| {
                        let key = if redo {
                            Key::MenuEditRedoNamed
                        } else {
                            Key::MenuEditUndoNamed
                        };
                        i18n::fmt(key, &[("step", i18n::t(entry.label, cx))], cx)
                    },
                )
            };
            let hint = if entry.is_some() || live {
                action.clone()
            } else if redo {
                i18n::t(Key::ReviewNoRedo, cx).to_owned()
            } else {
                i18n::t(Key::ReviewNoUndo, cx).to_owned()
            };
            button(id, "", enabled, cx, move |this: &mut Self, _, cx| {
                if let Some(target) = &target {
                    this.replay_shown(redo, target, cx);
                }
            })
            .small()
            .ghost()
            .icon(if redo {
                gpui::assets::IconName::Redo
            } else {
                gpui::assets::IconName::Undo
            })
            .accessibility_label(action)
            .tooltip(hint)
        };
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(kit::SPACE_2)
            .child(button_for(
                "review-identity-undo",
                false,
                i18n::t(Key::MenuEditUndo, cx),
                self.identity.undo_edits.last(),
            ))
            .child(button_for(
                "review-identity-redo",
                true,
                i18n::t(Key::MenuEditRedo, cx),
                self.identity.redo_edits.last(),
            ))
    }

    pub(in crate::views::review) fn render_identity_history(&self, cx: &Context<Self>) -> Div {
        let done = self
            .identity
            .undo_edits
            .iter()
            .rev()
            .map(|edit| (edit, false));
        let undone = self.identity.redo_edits.iter().map(|edit| (edit, true));
        div()
            .flex()
            .flex_col()
            .gap(kit::SPACE_2)
            .p(kit::SPACE_3)
            .child(kit::card_header(
                "review-history-heading",
                i18n::t(Key::ReviewHistory, cx),
                None,
                [],
                cx,
            ))
            .child(
                crate::ui::text_line(
                    "review-history-note",
                    Role::Label,
                    i18n::t(Key::ReviewHistoryNote, cx),
                )
                .text_role(TextRole::Caption),
            )
            .child(
                div()
                    .id("review-history-list")
                    .role(Role::List)
                    .aria_label(i18n::t(Key::ReviewHistory, cx))
                    .children(undone.chain(done).take(HISTORY_LIMIT).enumerate().map(
                        |(ix, (entry, undone))| {
                            let outcome = entry.outcome.text_in(i18n::locale(cx));
                            let label = if undone {
                                i18n::fmt(Key::ReviewUndone, &[("outcome", outcome)], cx)
                            } else {
                                outcome.to_owned()
                            };
                            crate::ui::text_line(
                                ("review-history-decision", ix),
                                Role::ListItem,
                                label,
                            )
                            .text_role(TextRole::Body)
                            .py(kit::SPACE_2)
                        },
                    )),
            )
    }

    pub(in crate::views::review) fn render_identity_preview(
        &self,
        key: &RowKey,
        cx: &Context<Self>,
    ) -> Option<Div> {
        let preview = self.identification_for(key)?;
        let snapshot = self.displayed_snapshot();
        let enabled = self.saving.is_none() && !self.identity.saving;
        let meetings = preview.selected_meeting_count();
        let count = i18n::plural(PluralKey::ReviewMeetings, meetings as u64, cx);
        let label = preview
            .label
            .action_text_in(i18n::locale(cx), &self.names, preview.person());
        let confirm = if label.is_empty() {
            i18n::fmt(Key::ReviewLink, &[("count", &count)], cx)
        } else {
            i18n::fmt(
                Key::ReviewLinkName,
                &[("name", &label), ("count", &count)],
                cx,
            )
        };
        Some(
            crate::ui::kit::as_inset(div(), cx)
                .flex()
                .flex_col()
                .gap_2()
                .px_3()
                .py_2()
                .child(crate::ui::text_line(
                    "identify-preview-heading",
                    Role::Heading,
                    i18n::t(Key::ReviewConfirmMatches, cx),
                ))
                .children(
                    preview
                        .group
                        .members
                        .iter()
                        .zip(&preview.chosen)
                        .enumerate()
                        .filter(|_| self.focus.is_none())
                        .map(|(ix, ((o, clip), chosen))| {
                            let allowed = preview.eligible(ix);
                            let title = title_or_untitled(o.meeting_title.as_deref(), cx);
                            let meeting = o.meeting_id.clone();
                            let label = format!("{} · {title}", voice_name(o.speaker_id, cx));
                            div()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .gap_2()
                                .child(
                                    Checkbox::new(("identify-include", ix))
                                        .label(label)
                                        .checked(*chosen)
                                        .disabled(!enabled || !allowed)
                                        .on_change(cx.listener(
                                            move |this, checked: &bool, _, cx| {
                                                if this.require_displayed_snapshot(snapshot, cx)
                                                    && let Some(preview) =
                                                        this.identity.identify.as_mut()
                                                    && let Some(chosen) = preview.chosen.get_mut(ix)
                                                {
                                                    *chosen = *checked;
                                                    this.snapshot_generation += 1;
                                                    cx.notify();
                                                }
                                            },
                                        )),
                                )
                                .children((!allowed).then(|| {
                                    crate::ui::text_line(
                                        ("identify-rejected", ix),
                                        Role::Label,
                                        i18n::t(Key::ReviewPersonRejected, cx),
                                    )
                                }))
                                .child(
                                    button(
                                        ("identify-meeting", ix),
                                        i18n::t(Key::ReviewOpenMeeting, cx),
                                        enabled,
                                        cx,
                                        move |this: &mut Self, _, cx| {
                                            this.state.update(cx, |state, cx| {
                                                state.navigate(Route::meeting(meeting.clone()), cx)
                                            })
                                        },
                                    )
                                    .small()
                                    .link(),
                                )
                                .children(clip.clone().map(|clip| {
                                    self.identity_play(
                                        ("identify-sample", ix),
                                        format!(
                                            "{PREVIEW_SAMPLE_PREFIX}{}/{}",
                                            o.meeting_id, o.speaker_id
                                        )
                                        .into(),
                                        clip,
                                        cx,
                                    )
                                }))
                        }),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(kit::primary(
                            button(
                                "identify-confirm",
                                confirm,
                                enabled && meetings > 0,
                                cx,
                                move |this: &mut Self, _, cx| {
                                    if this.require_displayed_snapshot(snapshot, cx) {
                                        this.save_identification(cx);
                                    }
                                },
                            ),
                            !enabled || meetings == 0,
                            cx,
                        ))
                        .child(
                            button(
                                "identify-cancel",
                                i18n::t(Key::CommonCancel, cx),
                                enabled,
                                cx,
                                Self::cancel_identification,
                            )
                            .outline(),
                        ),
                ),
        )
    }
}

impl ReviewView {
    pub(in crate::views::review) fn render_pending_merge(&self, cx: &Context<Self>) -> Option<Div> {
        let enabled = !self.identity.saving && self.saving.is_none();
        self.identity.snapshot.pending.clone().map(|pending| {
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(crate::ui::text_line(
                    "resume-profile-merge-status",
                    Role::Status,
                    i18n::t(Key::ReviewInterrupted, cx),
                ))
                .child(
                    button(
                        "resume-profile-merge",
                        i18n::t(Key::ReviewResumeMerge, cx),
                        enabled,
                        cx,
                        move |this: &mut Self, _, cx| {
                            this.write_identity(Write::ResumeMerge(pending.clone()), cx)
                        },
                    )
                    .outline(),
                )
        })
    }

    pub(in crate::views::review) fn render_duplicates(
        &self,
        window: &Window,
        cx: &Context<Self>,
    ) -> Div {
        let enabled = !self.identity.saving
            && self.saving.is_none()
            && self.identity.snapshot.pending.is_none();
        let manual = self.identity.manual_merge.as_ref();
        let hidden = manual.and_then(|preview| {
            self.identity
                .snapshot
                .duplicates
                .iter()
                .position(|duplicate| duplicate.pair == preview.pair)
        });
        div()
            .flex()
            .flex_col()
            .gap_2()
            .px_3()
            .py(kit::SPACE_2)
            .child(kit::card_header(
                "review-duplicates-heading",
                i18n::t(Key::ReviewDuplicates, cx),
                Some(self.tab_count(ReviewTab::Duplicates)),
                [],
                cx,
            ))
            .children(
                self.identity
                    .snapshot
                    .duplicate_error
                    .as_ref()
                    .map(|error| {
                        kit::retry_line(
                            "review-duplicates-error",
                            review_failure_in(i18n::locale(cx), Key::ReviewCompareError, error),
                            cx,
                            |this: &mut Self, _, cx| this.reload(cx),
                        )
                    }),
            )
            .when(self.identity.comparing, |card| {
                card.child(kit::status_line(
                    "review-comparing",
                    StatusKind::Pending,
                    i18n::t(Key::ReviewComparing, cx),
                    cx,
                ))
            })
            .children(manual.map(|preview| self.render_profile_pair(0, preview, None, enabled, cx)))
            .on_key_down(cx.listener(|this, event, _, cx| {
                let list = this.duplicate_list.clone();
                this.secondary_list_keys(&list, event, cx);
            }))
            .children(self.list_rows(
                &self.duplicate_list,
                (
                    self.identity.snapshot.duplicates.len() - usize::from(hidden.is_some()),
                    super::super::render::RowStops::Every,
                ),
                window,
                cx,
                move |this, ix, _, cx| {
                    let source = ix + usize::from(hidden.is_some_and(|hidden| ix >= hidden));
                    let duplicate = &this.identity.snapshot.duplicates[source];
                    this.render_duplicate(source + 1, duplicate, enabled, cx)
                        .into_any_element()
                },
            ))
    }

    pub(in crate::views::review) fn render_duplicate(
        &self,
        ix: usize,
        duplicate: &PersonDuplicate,
        enabled: bool,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let current = PersonMergePreview::from(duplicate);
        let (shown, similarity) = self
            .identity
            .merge
            .as_ref()
            .filter(|selection| selection.preview.pair == duplicate.pair)
            .map_or(
                (&current, Some((duplicate.score, duplicate.meeting_count))),
                |selection| (&selection.preview, selection.similarity),
            );
        self.render_profile_pair(ix, shown, similarity, enabled, cx)
    }

    fn render_profile_pair(
        &self,
        ix: usize,
        duplicate: &PersonMergePreview,
        similarity: Option<(f32, usize)>,
        enabled: bool,
        cx: &Context<Self>,
    ) -> gpui::Stateful<Div> {
        let pair = duplicate.pair.clone();
        let chosen = self
            .identity
            .merge
            .as_ref()
            .filter(|selection| selection.preview.pair == pair)
            .map(|selection| &selection.keep);
        let suggested = duplicate.keep.clone();
        let separate = pair.clone();
        let separate_revision = duplicate.revision.clone();
        let comparison = duplicate.clone();
        let locale = i18n::locale(cx);
        let display = self.names.pair(&pair, &duplicate.names, locale);
        let names = i18n::fmt(
            Key::ReviewPair,
            &[("first", display[0]), ("second", display[1])],
            cx,
        );
        div()
            .id(("duplicate-profile-pair", ix))
            .flex()
            .flex_col()
            .gap_2()
            .py_2()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(crate::ui::text_line(
                ("duplicate-names", ix),
                Role::Heading,
                names,
            ))
            .children(similarity.map(|(score, count)| {
                let meetings = i18n::plural(PluralKey::ReviewMeetings, count as u64, cx);
                crate::ui::text_line(
                    ("duplicate-voice", ix),
                    Role::Label,
                    format!(
                        "{} · {meetings}",
                        i18n::fmt(
                            Key::ReviewSimilarity,
                            &[("score", &voice_score(score, cx))],
                            cx
                        )
                    ),
                )
                .text_role(TextRole::Caption)
            }))
            .children(
                [&pair.0, &pair.1]
                    .into_iter()
                    .enumerate()
                    .map(|(side, person)| {
                        let at = ix * 2 + side;
                        let name =
                            merge_profile_name(locale, person, display[side], display[1 - side]);
                        let clip = duplicate.sample_clips[side].clone().or_else(|| {
                            duplicate.samples[side]
                                .as_ref()
                                .and_then(|sample| people::clip_of(person, sample))
                        });
                        let about = person.clone();
                        let select = person.clone();

                        crate::ui::kit::as_inset(div(), cx)
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap_2()
                            .px_3()
                            .py_2()
                            .child(
                                button(
                                    ("duplicate-profile", at),
                                    name.clone(),
                                    enabled,
                                    cx,
                                    move |this: &mut Self, _, cx| {
                                        this.state.update(cx, |state, cx| {
                                            state.navigate(
                                                Route::People {
                                                    person: Some(about.clone()),
                                                },
                                                cx,
                                            )
                                        })
                                    },
                                )
                                .link()
                                .tooltip(name.clone())
                                .max_w_full()
                                .small(),
                            )
                            .children(clip.map(|clip| {
                                self.identity_play(
                                    ("duplicate-sample", at),
                                    format!("duplicate/{}/{}/{}", pair.0, pair.1, side).into(),
                                    clip,
                                    cx,
                                )
                            }))
                            .children(chosen.map(|chosen| {
                                let preview = duplicate.clone();
                                let label = if chosen == person {
                                    i18n::t(Key::ReviewKeepThis, cx).into()
                                } else {
                                    i18n::fmt(Key::ReviewKeepName, &[("name", &name)], cx)
                                };
                                button(
                                    ("duplicate-keep", at),
                                    label,
                                    enabled && !duplicate.keep_locked,
                                    cx,
                                    move |this: &mut Self, _, cx| {
                                        this.identity.merge = Some(MergeSelection {
                                            preview: preview.clone(),
                                            keep: select.clone(),
                                            similarity,
                                        });
                                        cx.notify();
                                    },
                                )
                                .small()
                                .max_w_full()
                                .outline()
                            }))
                    }),
            )
            .child(div().flex().flex_wrap().items_center().gap_2().map(|el| {
                if let Some(keep) = chosen {
                    let keep_side = usize::from(keep == &pair.1);
                    let source = if keep_side == 0 {
                        pair.1.clone()
                    } else {
                        pair.0.clone()
                    };
                    let kept = self.names.label(keep, &duplicate.names[keep_side]);
                    let removed = self.names.label(&source, &duplicate.names[1 - keep_side]);
                    let spec = MergePeople {
                        keep: keep.clone(),
                        source,
                        revision: duplicate.revision.clone(),
                    };
                    el.child(
                        button(
                            ("duplicate-confirm", ix),
                            i18n::t(Key::ReviewMerge, cx),
                            enabled,
                            cx,
                            move |this: &mut Self, window, cx| {
                                this.confirm_merge(
                                    spec.clone(),
                                    kept.clone(),
                                    removed.clone(),
                                    window,
                                    cx,
                                )
                            },
                        )
                        .outline()
                        .track_focus(&self.duplicate_merge_focus),
                    )
                    .child(
                        button(
                            ("duplicate-cancel", ix),
                            i18n::t(Key::ReviewCancelMerge, cx),
                            enabled,
                            cx,
                            move |this: &mut Self, window, cx| {
                                this.focus_selected_list(window, cx);
                                if similarity.is_none() {
                                    this.clear_identity_preview(cx);
                                } else {
                                    this.identity.merge = None;
                                }
                                this.playback.stop(&this.state, cx);
                                cx.notify();
                            },
                        )
                        .outline(),
                    )
                } else {
                    el.child(
                        button(
                            ("duplicate-review", ix),
                            i18n::t(Key::ReviewReviewMerge, cx),
                            enabled,
                            cx,
                            move |this: &mut Self, _, cx| {
                                this.identity.merge = Some(MergeSelection {
                                    preview: comparison.clone(),
                                    keep: suggested.clone(),
                                    similarity,
                                });
                                cx.notify();
                            },
                        )
                        .outline(),
                    )
                    .children(similarity.map(|_| {
                        button(
                            ("duplicate-separate", ix),
                            i18n::t(Key::ReviewDifferent, cx),
                            enabled,
                            cx,
                            move |this: &mut Self, window, cx| {
                                this.focus_selected_list(window, cx);
                                this.write_identity(
                                    Write::Separate(separate.clone(), separate_revision.clone()),
                                    cx,
                                )
                            },
                        )
                        .outline()
                    }))
                }
            }))
    }
}

impl ReviewView {
    pub(in crate::views::review) fn identity_play(
        &self,
        id: (&'static str, usize),
        key: SharedString,
        clip: Clip,
        cx: &Context<Self>,
    ) -> Div {
        let label = if self.playback.is_playing(&key) || self.playback.is_pending(&key) {
            i18n::t(Key::ReviewStopSample, cx)
        } else {
            i18n::t(Key::ReviewPlay, cx)
        };
        let playing_key = key.clone();
        div()
            .flex()
            .items_center()
            .gap_2()
            .child(
                button(
                    id,
                    label,
                    !self.identity.saving,
                    cx,
                    move |this: &mut Self, _, cx| {
                        this.playback.toggle(
                            playing_key.clone(),
                            clip.clone(),
                            &this.state,
                            cx,
                            playback_of,
                        );
                    },
                )
                .small()
                .outline(),
            )
            .children(crate::views::speaker_review::playback_status_line(
                ("review-playback-status", id.1),
                &key,
                &self.playback,
                cx,
            ))
    }
}
