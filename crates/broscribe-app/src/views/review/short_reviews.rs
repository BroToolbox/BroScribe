//! Short-voice disclosure and the single reversible bulk decision.
mod render;
use render::short_confirmation;

use std::collections::BTreeMap;

use gpui::component::WindowExt as _;
use gpui::{Bounds, Pixels};

use super::*;

const SHORT_PAGE: usize = 50;

enum ShortDismissal {
    Changed(ops::ShortReviewPreview),
    Applied(ops::ShortReviewOutcome, ops::BulkDismiss),
}

impl ReviewView {
    pub(super) fn short_count(&self) -> usize {
        self.rows.len() - self.primary_len
    }

    pub(super) fn visible_waiting_len(&self) -> usize {
        self.primary_len + self.short_limit.min(self.short_count())
    }

    pub(super) fn reveal_short_index(&mut self, index: usize) {
        if index >= self.primary_len {
            let page = (index - self.primary_len) / SHORT_PAGE + 1;
            self.short_limit = self.short_limit.max(page * SHORT_PAGE);
        }
    }

    fn toggle_short(&mut self, cx: &mut Context<Self>) {
        if self.short_limit == 0 {
            self.short_limit = SHORT_PAGE;
            if self.primary_len == 0 {
                self.selected = 0;
            }
        } else {
            self.short_limit = 0;
            if self.selected >= self.primary_len {
                self.selected = self.primary_len.saturating_sub(1);
                self.end_naming(cx);
                self.playback.stop(&self.state, cx);
            }
        }
        cx.notify();
    }

    pub(super) fn row_layout_bounds(&self, index: usize) -> Option<Bounds<Pixels>> {
        if let Some((list, local)) = self.virtual_waiting_list(index) {
            list.bounds_for_item(local)
        } else if self.tab != ReviewTab::Dismissed && index >= self.primary_len {
            self.short_row_bounds
                .bounds_for_item(index - self.primary_len)
        } else if self.tab == ReviewTab::Dismissed {
            self.dismissed_row_bounds.bounds_for_item(index)
        } else {
            self.row_bounds.bounds_for_item(index)
        }
    }

    pub(super) fn focus_selected_list(&self, window: &mut Window, cx: &mut App) {
        self.selected_list_focus().focus(window, cx);
    }

    pub(super) fn selected_list_focus(&self) -> &FocusHandle {
        if self.focus.is_some() {
            return &self.focus_handle;
        }
        if self.tab == ReviewTab::Duplicates {
            return &self.duplicates_focus;
        }
        if self.tab == ReviewTab::Dismissed {
            &self.dismissed_focus
        } else if self.selected >= self.primary_len
            && self.short_limit > 0
            && self.short_count() > 0
        {
            &self.short_focus
        } else {
            &self.focus_handle
        }
    }

    fn offer_short_dismissal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(preview) = &self.short_preview else {
            return;
        };
        let preview = match preview {
            Ok(preview) => preview.clone(),
            Err(error) => {
                self.message_kind = StatusKind::Failed;
                self.message = Some(ReviewText::new(|locale| {
                    failure_text(
                        i18n::t_in(locale, Key::ReviewShortPreviewError),
                        &review_cause_in(locale, error),
                        i18n::t_in(locale, Key::ReviewReload),
                    )
                }));
                cx.notify();
                return;
            }
        };
        self.confirm_short_dismissal(preview, false, window, cx);
    }

    fn confirm_short_dismissal(
        &self,
        preview: ops::ShortReviewPreview,
        changed: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let approval = preview.confirmation();
        let focus = self.focus_handle.clone();
        let view = cx.weak_entity();
        kit::confirm_dialog(
            self.short_action_focus.clone(),
            window,
            cx,
            move |cx| {
                let mut spec = short_confirmation(&approval.label, focus.clone(), cx);
                if changed {
                    spec.status = Some((
                        kit::confirm_line(
                            "review-short-retention-changed",
                            i18n::t(Key::ReviewShortChanged, cx),
                        ),
                        StatusKind::Attention,
                    ));
                }
                Some(spec)
            },
            |_, _| true,
            move |window, cx| {
                view.update(cx, |this, cx| {
                    this.apply_short_dismissal(approval.token.clone(), window, cx)
                })
                .is_ok()
            },
        );
    }

    fn apply_short_dismissal(
        &mut self,
        preview: ops::ShortReviewPreview,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.saving.is_some() || self.identity.saving {
            self.wait_for_write(cx);
            return;
        }
        self.begin_identity_edit(cx);
        self.end_naming(cx);
        self.message_kind = StatusKind::Pending;
        self.message = Some(Key::ReviewShortChecking.into());
        let state = self.state.read(cx);
        let library = state.library().clone();
        let data_dir = state.paths().data_dir.clone();
        let task = cx.background_executor().spawn(async move {
            let result = library.write(|tx| {
                let config = Config::load_effective(&data_dir)?.0;
                ops::dismiss_short_reviews(tx, &config, &preview)
            });
            match result {
                Ok((outcome, receipt)) => Ok(ShortDismissal::Applied(outcome, receipt)),
                Err(error) if error.code() == broscribe_core::confirmation::CHANGED_CODE => {
                    let config = Config::load_effective(&data_dir)?.0;
                    Ok(ShortDismissal::Changed(ops::preview_short_reviews(
                        &library, &config,
                    )?))
                }
                Err(error) => Err(error),
            }
        });
        cx.spawn_in(window, async move |view, cx| {
            let result = task.await;
            let _ = view.update_in(cx, |view, window, cx| {
                view.identity.saving = false;
                match result {
                    Ok(ShortDismissal::Changed(preview)) => {
                        view.message = None;
                        if preview.targets.is_empty() {
                            view.reload(cx);
                        } else {
                            view.short_preview = Some(Ok(preview.clone()));
                            if matches!(view.state.read(cx).route(), Route::Review)
                                && !window.has_active_dialog(cx)
                            {
                                view.confirm_short_dismissal(preview, true, window, cx);
                            }
                        }
                        cx.notify();
                    }
                    Ok(ShortDismissal::Applied(outcome, receipt)) => {
                        view.identity.remember_short(receipt);
                        view.finish_short_decision(true, &outcome, cx);
                    }
                    Err(error) => {
                        view.message_kind = StatusKind::Failed;
                        view.message = Some(ReviewText::failure(Key::ReviewShortError, &error));
                        view.reload(cx);
                    }
                }
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn finish_short_decision(
        &mut self,
        dismiss: bool,
        outcome: &ops::ShortReviewOutcome,
        cx: &mut Context<Self>,
    ) {
        self.message_kind = if outcome.error.is_some() || !outcome.skipped.is_empty() {
            StatusKind::Attention
        } else {
            StatusKind::Done
        };
        self.message = Some(ReviewText::new(|locale| {
            short_decision_in(locale, dismiss, outcome)
        }));
        self.state
            .update(cx, |state, cx| state.refresh_review_count(cx));
        self.reload(cx);
    }
}

fn short_decision_in(locale: Locale, dismiss: bool, outcome: &ops::ShortReviewOutcome) -> String {
    let action = if dismiss {
        PluralKey::ReviewDismissOccurrences
    } else {
        PluralKey::ReviewRestoreOccurrences
    };
    let mut words = i18n::plural_in(locale, action, outcome.changed.len() as u64);
    let mut reasons = BTreeMap::new();
    for skip in &outcome.skipped {
        let key = match skip.reason {
            "new_suggestion" => Key::ReviewNewSuggestion,
            "library_busy" => Key::ReviewBusy,
            "recording_hold_changed" => Key::ReviewHoldChanged,
            _ => Key::ReviewVoiceChanged,
        };
        *reasons.entry(i18n::t_in(locale, key)).or_insert(0u64) += 1;
    }
    let occurrences = |n| i18n::plural_in(locale, PluralKey::ReviewOccurrences, n);
    for (reason, n) in reasons {
        words.push(' ');
        words.push_str(&i18n::fmt_in(
            locale,
            Key::ReviewShortSkipped,
            &[("count", &occurrences(n)), ("reason", reason)],
        ));
    }
    if outcome.skipped.iter().any(|skip| skip.retryable) {
        words.push(' ');
        words.push_str(i18n::t_in(locale, Key::ReviewRetryBusy));
    }
    if outcome.error.is_some() {
        words.push(' ');
        words.push_str(&i18n::fmt_in(
            locale,
            Key::ReviewShortUnverified,
            &[("count", &occurrences(outcome.incomplete.len() as u64))],
        ));
    }
    words
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::kit::dialog_gate::{click, draw};
    use crate::views::person_picker::fixtures;
    use broscribe_core::config::Retention;
    use broscribe_core::index::Index;
    use gpui::{TestAppContext, VisualTestContext, component::Root};

    #[gpui::test]
    fn short_voices_are_collapsed_paginated_and_one_undo_restores_the_bulk(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (app, lib, fixture) = fixtures::state(cx, dir.path());
        let data_dir = app.read_with(cx, |state, _| state.paths().data_dir.clone());
        app.update(cx, |state, cx| state.navigate(Route::Review, cx));
        super::super::tests::with_audio(&lib, &fixture);
        let second_id = lib
            .write(|tx| {
                let mut meeting = tx.load_meeting(&fixture.meeting)?;
                for speaker in &mut meeting.speakers {
                    speaker.talk_s = if speaker.assignment == Assignment::Suggested {
                        3.0
                    } else {
                        1.0
                    };
                }
                tx.save_meeting(&meeting)?;
                let mut second = meeting.clone();
                second.id = MeetingId::random();
                second.title = Some("Second synthetic sync".into());
                second.speakers.retain(|speaker| {
                    speaker.assignment == Assignment::None && speaker.id.number() == 1
                });
                second
                    .segments
                    .retain(|segment| segment.speaker == Some(second.speakers[0].id));
                let prototype_speaker = second.speakers[0].clone();
                let prototype_segment = second.segments[0].clone();
                second.segments.truncate(1);
                for n in 4..=53 {
                    let mut speaker = prototype_speaker.clone();
                    speaker.id = SpeakerId::new(n).unwrap();
                    let mut line = prototype_segment.clone();
                    line.id = n + 100;
                    line.speaker = Some(speaker.id);
                    second.speakers.push(speaker);
                    second.segments.push(line);
                }
                tx.create_meeting_dir(&second)?;
                tx.save_meeting(&second)?;
                Index::rebuild(tx)?;
                Ok(second.id)
            })
            .unwrap();
        std::fs::write(
            lib.meeting_dir(&second_id).unwrap().join("audio.m4a"),
            b"synthetic",
        )
        .unwrap();

        let mut view = None;
        cx.update(|cx| cx.bind_keys(crate::ui::keymap::key_bindings(cx)));
        let window = cx.add_window(|window, cx| {
            let review = cx.new(|cx| ReviewView::new(app.clone(), window, cx));
            view = Some(review.clone());
            Root::new(review, window, cx)
        });
        let view = view.unwrap();
        app.update(cx, |state, cx| state.refresh_review_count(cx));
        cx.run_until_parked();
        let mut visual = VisualTestContext::from_window(window.into(), cx);
        visual.update(|window, _| window.activate_window());
        visual.simulate_resize(gpui::size(1440_u32.into(), 900_u32.into()));
        for rem in [gpui::Pixels::from(32.), gpui::Pixels::from(16.)] {
            visual.update(|window, _| window.set_rem_size(rem));
            draw(&mut visual);
            visual.update(|window, _| {
                let nodes = gpui::base::test_support::snapshots(window);
                let bounds = |id| {
                    nodes
                        .iter()
                        .find(|node| {
                            node.path()
                                .last()
                                .is_some_and(|part| part.to_string() == id)
                        })
                        .unwrap_or_else(|| panic!("missing {id}"))
                        .bounds()
                };
                let short = bounds("review-short-toggle");
                assert!(short.left() >= px(0.) && short.right() <= window.viewport_size().width);
                assert!(short.bottom() > short.top());
            });
        }
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("review-short-toggle")),
                ("Button", "Too short to tell (53)")
            );
            assert!(tree.all("review-short-list").is_empty());
            assert_eq!(
                tree.read(tree.find("review-status")).1,
                "1 speaker to review"
            );
            assert_eq!(app.read(cx).review_count(), Some(1));
        });
        click(&mut visual, "review-short-toggle", Role::Button);
        visual.run_until_parked();
        draw(&mut visual);
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(tree.read(tree.find("review-short-list")).0, "ListBox");
            assert_eq!(view.read(cx).visible_waiting_len(), 51);
            assert_eq!(tree.read(tree.find("review-short-more")).1, "Show 50 more");
        });
        // The two lists share a selection. Shortcuts belong to the list
        // reached by Tab, even before the first arrow key.
        assert!(kit::tab_to(&mut visual, "Short voices"));
        assert_eq!(view.read_with(&visual, |v, _| v.selected), 1);
        assert!(kit::tab_to(&mut visual, "Speakers waiting for review"));
        assert_eq!(view.read_with(&visual, |v, _| v.selected), 0);
        click(&mut visual, "review-short-dismiss-all", Role::Button);
        draw(&mut visual);
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let hold = tree.read(tree.find("review-short-confirm-holds")).1;
            assert!(hold.contains("0 recordings"), "{hold}");
        });
        let mut config = Config::load(&data_dir).unwrap();
        config.retention = Retention::DeleteImmediately {
            wait_until_named: true,
        };
        config.save(&data_dir).unwrap();
        click(&mut visual, "review-short-confirm-action", Role::Button);
        assert_eq!(ops::review_dismissed_count(&lib).unwrap(), 0);
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(
                tree.read(tree.find("review-short-retention-changed"))
                    .1
                    .contains("confirming again")
            );
            let count = tree.read(tree.find("review-short-confirm-count")).1;
            assert!(count.contains("53 voices in 2 meetings"), "{count}");
            let hold = tree.read(tree.find("review-short-confirm-holds")).1;
            assert!(hold.contains("1 recording"), "{hold}");
            let delay = tree.read(tree.find("review-short-confirm-grace-0")).1;
            assert!(delay.contains("10 minutes"), "{delay}");
            assert!(
                gpui::base::test_support::snapshots(window)
                    .iter()
                    .any(|node| node
                        .path()
                        .last()
                        .is_some_and(|id| id.to_string() == "review-short-cancel")
                        && node.focused() == Some(true))
            );
        });
        // The revised preview must stay open and keep the same approved holds.
        for (locale, scope, delay) in [
            (Locale::PtBr, "53 vozes em 2 reuniões", "10 minutos"),
            (Locale::FrFr, "53 voix dans 2 réunions", "10 minutes"),
            (Locale::EnUs, "53 voices in 2 meetings", "10 minutes"),
        ] {
            visual.update(|window, cx| {
                i18n::apply_locale(locale, cx);
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                let label = |id| tree.read(tree.all(id)[0]).1;
                assert!(label("review-short-confirm-title") == i18n::t(Key::ReviewShortTitle, cx));
                assert!(label("review-short-confirm-action") == i18n::t(Key::ReviewDismissAll, cx));
                assert!(
                    label("review-short-retention-changed") == i18n::t(Key::ReviewShortChanged, cx)
                );
                assert!(label("review-short-confirm-count").contains(scope));
                assert!(
                    label("review-short-confirm-holds")
                        == i18n::plural(PluralKey::ReviewHolds, 1, cx)
                );
                let grace = i18n::fmt_plural(PluralKey::ReviewGrace, 1, &[("delay", delay)], cx);
                assert!(label("review-short-confirm-grace-0") == grace);
                assert!(label("review-short-confirm-audio") == i18n::t(Key::ReviewShortCaveat, cx));
            });
        }
        assert_eq!(ops::review_dismissed_count(&lib).unwrap(), 0);
        click(&mut visual, "review-short-confirm-action", Role::Button);
        visual.run_until_parked();
        draw(&mut visual);
        assert_eq!(ops::review_dismissed_count(&lib).unwrap(), 53);
        let check_result = |visual: &mut VisualTestContext, key| {
            for locale in [Locale::PtBr, Locale::FrFr, Locale::EnUs] {
                visual.update(|window, cx| {
                    i18n::apply_locale(locale, cx);
                    let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                    let message = tree.read(tree.all("review-message")[0]).1;
                    assert!(message == i18n::plural(key, 53, cx));
                });
            }
        };
        check_result(&mut visual, PluralKey::ReviewDismissOccurrences);
        click(&mut visual, "review-identity-undo", Role::Button);
        visual.run_until_parked();
        draw(&mut visual);
        assert_eq!(ops::review_dismissed_count(&lib).unwrap(), 0);
        check_result(&mut visual, PluralKey::ReviewRestoreOccurrences);
        visual.update(|_, cx| {
            let view = view.read(cx);
            assert_eq!(view.short_count(), 53);
            assert_eq!(view.summary(), "1 speaker to review");
            assert_eq!(app.read(cx).review_count(), Some(1));
            assert!(!view.identity.can_replay(false));
            assert!(view.identity.can_replay(true));
        });

        visual.simulate_resize(gpui::size(1440_u32.into(), 900_u32.into()));
        visual.update(|window, _| window.set_rem_size(gpui::Pixels::from(32.)));
        view.update(&mut visual, |view, cx| {
            if view.short_limit == 0 {
                view.toggle_short(cx);
            }
            view.scroll.set_offset(gpui::Point::default());
        });
        draw(&mut visual);
        for reverse in [false, true] {
            let mut target = None;
            for _ in 0..96 {
                visual.update(|window, cx| {
                    if reverse {
                        window.focus_prev(cx);
                    } else {
                        window.focus_next(cx);
                    }
                });
                draw(&mut visual);
                target = visual.update(|window, _| {
                    let tree: serde_json::Value =
                        serde_json::from_str(&window.debug_a11y_tree_json().unwrap()).unwrap();
                    let focused = tree["gpui_focus"].as_str()?;
                    tree["nodes"][focused]["element_id"]
                        .as_str()?
                        .contains("review-short-more")
                        .then(|| {
                            gpui::base::test_support::snapshots(window)
                                .into_iter()
                                .find(|node| node.label() == Some("Show 50 more"))
                                .unwrap()
                                .bounds()
                        })
                });
                if target.is_some() {
                    break;
                }
            }
            let target = target.expect("Tab reaches Show 50 more");
            let viewport = visual.debug_bounds("review-scroll").unwrap();
            assert!(
                target.top() >= viewport.top() && target.bottom() <= viewport.bottom(),
                "{target:?} outside {viewport:?}, reverse={reverse}"
            );
        }
    }
}
