use std::time::Duration;

use broscribe_core::config::Config;
use broscribe_core::dictation::{DictationDeliveryRecord, DictationId};
use broscribe_core::dictation_config::DictationAfterAction;
use broscribe_ipc::IpcError;
use broscribe_ipc::dictation::{DictationEvent, DictationMode};
use broscribe_platform::fakes::{FakeAudioPlayer, HotkeyCall};
use broscribe_platform::player::{AudioPlayer, PlaybackPreparation, PreparedPlayback};
use broscribe_platform::{HotkeyAction, HotkeyBindings, PlayerState, parse_hotkey};
use gpui::TestAppContext;

use super::link::{LinkCommand, LinkEvent};
use super::*;
use crate::test_support::{
    DictationFakes, FakeOverlay, attach_dictation, dictation_state, save_recent,
};

fn quiet(config: &mut Config) {
    config.dictation.sound_enabled = false;
}

fn setup(
    cx: &mut TestAppContext,
    dir: &std::path::Path,
    edit: impl FnOnce(&mut Config),
) -> (Entity<AppState>, DictationFakes) {
    let state = dictation_state(cx, dir, edit);
    let fakes = attach_dictation(&state, std::rc::Rc::new(FakeOverlay::default()), cx);
    (state, fakes)
}

fn send(fakes: &DictationFakes, event: LinkEvent, cx: &mut TestAppContext) {
    let (events, _) = fakes.link.session();
    events.unbounded_send(event).unwrap();
    cx.run_until_parked();
}

fn commands(fakes: &DictationFakes) -> Vec<LinkCommand> {
    fakes.link.session().1
}

fn phase(fakes: &DictationFakes, cx: &mut TestAppContext) -> Option<Phase> {
    fakes
        .controller
        .read_with(cx, |ctl, _| ctl.session().map(|s| s.phase))
}

fn entry(data_dir: &std::path::Path, text: &str) -> broscribe_core::dictation::DictationEntry {
    save_recent(data_dir, text, Some("Example Notes"), None)
}

fn started(fakes: &DictationFakes, cx: &mut TestAppContext) -> DictationId {
    let id = DictationId::generate();
    send(fakes, LinkEvent::Started(id.clone()), cx);
    id
}

#[gpui::test]
fn live_checks_use_the_pinned_field_and_never_switch_to_a_new_editor(cx: &mut TestAppContext) {
    for protected in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (_state, fakes) = setup(cx, dir.path(), quiet);
        fakes.output.target.lock().unwrap().secure_input = protected;
        assert!(fakes.monitor.emit(HotkeyAction::Toggle));
        cx.run_until_parked();
        let id = started(&fakes, cx);
        assert_eq!(
            fakes.link.starts.lock().unwrap()[0].verify_target,
            !protected
        );
        let check = |attempt, expected, cx: &mut TestAppContext| {
            send(
                &fakes,
                LinkEvent::Dictation(DictationEvent::CheckTarget {
                    dictation_id: id.clone(),
                    attempt,
                }),
                cx,
            );
            assert_eq!(
                commands(&fakes),
                [LinkCommand::TargetDecision {
                    attempt,
                    allowed: expected
                }]
            );
        };
        fakes.output.target.lock().unwrap().secure_input = false;
        check(1, !protected, cx);
        fakes.output.target.lock().unwrap().control =
            Some(broscribe_platform::FocusedControl::new(2_u32));
        check(2, false, cx);
        assert!(fakes.output.take_deliveries().is_empty());
        // Simulate Escape already in the FIFO when a successful probe
        // returns. GPUI cannot process it until this update yields.
        fakes.output.target.lock().unwrap().control =
            Some(broscribe_platform::FocusedControl::new(1_u32));
        fakes.controller.update(cx, |ctl, cx| {
            let now = Instant::now();
            ctl.input_tx
                .unbounded_send(Input::Hotkey(HotkeyAction::Cancel, now))
                .unwrap();
            ctl.link_event(
                ctl.serial,
                LinkEvent::Dictation(DictationEvent::CheckTarget {
                    dictation_id: id,
                    attempt: 3,
                }),
                now,
                cx,
            );
        });
        cx.run_until_parked();
        assert_eq!(commands(&fakes), [LinkCommand::Cancel]);
    }
}

fn edit_config(state: &Entity<AppState>, cx: &mut TestAppContext, edit: impl FnOnce(&mut Config)) {
    let data_dir = state.read_with(cx, |s, _| s.paths().data_dir.clone());
    let mut config = Config::load(&data_dir).unwrap();
    edit(&mut config);
    config.save(&data_dir).unwrap();
    state.update(cx, |state, cx| state.set_config(config, cx));
    cx.run_until_parked();
}

#[gpui::test]
fn shortcuts_follow_settings_and_release_every_registration_when_all_are_off(
    cx: &mut TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let (state, fakes) = setup(cx, dir.path(), quiet);
    let defaults = HotkeyBindings {
        hold: Some(parse_hotkey("Fn").unwrap()),
        toggle: Some(parse_hotkey("Option+Space").unwrap()),
        ai: None,
    };
    assert_eq!(fakes.monitor.calls(), [HotkeyCall::Started(defaults)]);

    edit_config(&state, cx, |c| c.dictation.ai_enabled = true);
    let with_ai = HotkeyBindings {
        ai: Some(parse_hotkey("Option+Shift+Space").unwrap()),
        ..defaults
    };
    assert_eq!(
        fakes.monitor.calls().last(),
        Some(&HotkeyCall::BindingsChanged(with_ai))
    );

    edit_config(&state, cx, |c| {
        c.dictation.hold_enabled = false;
        c.dictation.toggle_enabled = false;
        c.dictation.ai_enabled = false;
    });
    assert_eq!(fakes.monitor.calls().last(), Some(&HotkeyCall::Released));
    // Nothing is listening for shortcuts once all are off.
    assert!(!fakes.monitor.emit(HotkeyAction::Toggle));

    edit_config(&state, cx, |c| c.dictation.toggle_enabled = true);
    assert!(matches!(
        fakes.monitor.calls().last(),
        Some(HotkeyCall::Started(bindings)) if bindings.toggle.is_some() && bindings.hold.is_none()
    ));
}

#[gpui::test]
fn literal_shortcuts_keep_their_start_mode_through_delivery(cx: &mut TestAppContext) {
    use broscribe_core::dictation_config::DictationTranslateMode;

    let dir = tempfile::tempdir().unwrap();
    let (state, fakes) = setup(cx, dir.path(), |c| {
        quiet(c);
        c.dictation.hold_literal = true;
        c.dictation.translate = DictationTranslateMode::Language("fr".into());
        c.dictation.trailing_space = true;
    });
    fakes.monitor.emit(HotkeyAction::HoldDown);
    cx.run_until_parked();
    let start = fakes.link.starts.lock().unwrap()[0].clone();
    assert_eq!(start.mode, DictationMode::Literal);
    assert!(!start.ai_rewrite && start.translate_to.is_none());
    started(&fakes, cx);
    edit_config(&state, cx, |c| c.dictation.hold_literal = false);
    fakes.controller.update(cx, |ctl, cx| {
        ctl.set_languages_open(true, cx);
        ctl.set_translate(Some("ja".into()), cx);
        assert!(!ctl.session().unwrap().languages_open);
    });
    fakes.monitor.emit(HotkeyAction::HoldUp);
    cx.run_until_parked();
    assert_eq!(
        commands(&fakes),
        [LinkCommand::Finish {
            check_speech: false
        }]
    );
    let raw = "um, the the answer";
    let saved = entry(dir.path(), raw);
    send(
        &fakes,
        LinkEvent::Dictation(DictationEvent::Completed {
            speech_detected: false,
            dictation_id: saved.id.clone(),
            entry: Box::new(saved),
        }),
        cx,
    );
    let deliveries = fakes.output.take_deliveries();
    assert_eq!(deliveries[0].text, raw);
    assert!(!deliveries[0].options.trailing_space);

    fakes.monitor.emit(HotkeyAction::HoldDown);
    cx.run_until_parked();
    let next = fakes.link.starts.lock().unwrap()[1].clone();
    assert_eq!(next.mode, DictationMode::Hold);
    assert_eq!(next.translate_to.as_deref(), Some("fr"));
}

#[gpui::test]
fn a_shortcut_dictation_captures_the_target_first_and_pastes_with_the_settings(
    cx: &mut TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let (state, fakes) = setup(cx, dir.path(), |c| {
        quiet(c);
        c.dictation.press_enter = true;
    });
    let data_dir = state.read_with(cx, |s, _| s.paths().data_dir.clone());
    assert!(fakes.monitor.emit(HotkeyAction::Toggle));
    cx.run_until_parked();
    let start = fakes.link.starts.lock().unwrap()[0].clone();
    assert_eq!(start.mode, DictationMode::Toggle);
    assert_eq!(start.target_app.as_deref(), Some("Example Notes"));
    assert!(start.emit_partials);
    assert_eq!(phase(&fakes, cx), Some(Phase::Arming));

    let id = started(&fakes, cx);
    assert_eq!(phase(&fakes, cx), Some(Phase::Arming));
    send(
        &fakes,
        LinkEvent::Dictation(DictationEvent::Level {
            dictation_id: id.clone(),
            level: 0.,
            input: Some(broscribe_ipc::dictation::DictationInput {
                first_signal_age_ms: Some(0),
                mic_fallback: false,
                channel_fallback: false,
            }),
        }),
        cx,
    );
    assert_eq!(phase(&fakes, cx), Some(Phase::Listening));
    assert_eq!(
        fakes.monitor.calls().last(),
        Some(&HotkeyCall::CancelActive(true))
    );

    send(
        &fakes,
        LinkEvent::Dictation(DictationEvent::Partial {
            dictation_id: id,
            text: "Synthetic words so far".into(),
        }),
        cx,
    );
    fakes.controller.read_with(cx, |ctl, _| {
        assert_eq!(ctl.session().unwrap().partial, "Synthetic words so far")
    });

    assert!(fakes.monitor.emit(HotkeyAction::Toggle));
    cx.run_until_parked();
    assert_eq!(
        commands(&fakes),
        [LinkCommand::Finish {
            check_speech: false
        }]
    );
    send(
        &fakes,
        LinkEvent::Dictation(DictationEvent::Processing {
            dictation_id: DictationId::generate(),
        }),
        cx,
    );
    assert_eq!(phase(&fakes, cx), Some(Phase::Writing));

    let saved = entry(&data_dir, "Synthetic final text.");
    send(
        &fakes,
        LinkEvent::Dictation(DictationEvent::Completed {
            speech_detected: false,
            dictation_id: saved.id.clone(),
            entry: Box::new(saved.clone()),
        }),
        cx,
    );
    let deliveries = fakes.output.take_deliveries();
    assert_eq!(deliveries.len(), 1);
    assert_eq!(deliveries[0].text, "Synthetic final text.");
    assert!(deliveries[0].options.paste);
    assert!(deliveries[0].options.press_enter);
    assert!(deliveries[0].options.keep_clipboard);
    assert!(deliveries[0].options.expected_target == Some(crate::test_support::fake_target()));
    assert_eq!(phase(&fakes, cx), Some(Phase::Done(Done::Pasted)));
    assert_eq!(
        DictationStore::new(&data_dir)
            .get(&saved.id)
            .unwrap()
            .unwrap()
            .outcome,
        DictationDeliveryRecord::Pasted
    );
    fakes.controller.read_with(cx, |ctl, _| {
        assert_eq!(ctl.fresh(), Some(&saved.id));
        assert_eq!(ctl.recents().unwrap().len(), 1);
    });
    assert_eq!(
        fakes.monitor.calls().last(),
        Some(&HotkeyCall::CancelActive(false))
    );

    cx.executor().advance_clock(Duration::from_secs(2));
    cx.run_until_parked();
    assert_eq!(phase(&fakes, cx), None);
}

#[gpui::test]
fn try_it_saves_to_recent_and_never_pastes_into_broscribe(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (state, fakes) = setup(cx, dir.path(), quiet);
    let data_dir = state.read_with(cx, |s, _| s.paths().data_dir.clone());
    fakes.controller.update(cx, |ctl, cx| ctl.try_it(cx));
    cx.run_until_parked();
    let start = fakes.link.starts.lock().unwrap()[0].clone();
    assert_eq!(start.target_app.as_deref(), Some(TEST_TARGET));
    started(&fakes, cx);
    // Try it again finishes the test.
    fakes.controller.update(cx, |ctl, cx| ctl.try_it(cx));
    assert_eq!(
        commands(&fakes),
        [LinkCommand::Finish {
            check_speech: false
        }]
    );
    let saved = save_recent(&data_dir, "Synthetic test.", Some(TEST_TARGET), None);
    send(
        &fakes,
        LinkEvent::Dictation(DictationEvent::Completed {
            speech_detected: false,
            dictation_id: saved.id.clone(),
            entry: Box::new(saved),
        }),
        cx,
    );
    assert!(fakes.output.take_deliveries().is_empty());
    assert_eq!(phase(&fakes, cx), Some(Phase::Done(Done::Saved)));
}

#[gpui::test]
fn copy_only_still_needs_accessibility_for_automatic_transforms(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (state, fakes) = setup(cx, dir.path(), |c| {
        c.dictation.after_action = DictationAfterAction::Copy;
    });
    fakes.privacy.permissions.lock().unwrap().accessibility = PermissionState::Denied;
    fakes
        .controller
        .update(cx, |ctl, cx| ctl.refresh_permissions(cx));
    let notice = |cx: &mut TestAppContext| {
        fakes.controller.read_with(cx, |ctl, cx| {
            ctl.notices(cx).contains(&Notice::Accessibility)
        })
    };
    assert!(!notice(cx));
    edit_config(&state, cx, |c| c.dictation.ai_enabled = true);
    assert!(notice(cx));
    edit_config(&state, cx, |c| {
        c.dictation.ai_enabled = false;
        c.dictation.translate =
            broscribe_core::dictation_config::DictationTranslateMode::Language("fr".into());
    });
    assert!(notice(cx));
}

#[gpui::test]
fn copy_only_and_our_own_window_never_paste_or_press_enter(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (state, fakes) = setup(cx, dir.path(), |c| {
        quiet(c);
        c.dictation.press_enter = true;
        c.dictation.after_action = DictationAfterAction::Copy;
    });
    let data_dir = state.read_with(cx, |s, _| s.paths().data_dir.clone());
    for own in [false, true] {
        if own {
            edit_config(&state, cx, |c| {
                c.dictation.after_action = DictationAfterAction::Paste
            });
            fakes.output.target.lock().unwrap().pid = std::process::id();
        }
        fakes.monitor.emit(HotkeyAction::Toggle);
        cx.run_until_parked();
        assert_eq!(
            fakes
                .link
                .starts
                .lock()
                .unwrap()
                .last()
                .unwrap()
                .target_app
                .as_deref(),
            Some(if own {
                INTERNAL_TARGET
            } else {
                "Example Notes"
            })
        );
        started(&fakes, cx);
        let saved = entry(&data_dir, "Synthetic copy.");
        send(
            &fakes,
            LinkEvent::Dictation(DictationEvent::Completed {
                speech_detected: false,
                dictation_id: saved.id.clone(),
                entry: Box::new(saved),
            }),
            cx,
        );
        let delivery = fakes.output.take_deliveries().pop().unwrap();
        assert!(!delivery.options.paste, "own window: {own}");
        assert!(!delivery.options.press_enter, "own window: {own}");
        let code = if own { "internal_target" } else { "copy_only" };
        assert_eq!(phase(&fakes, cx), Some(Phase::Done(Done::Copied(code))));
        assert_eq!(
            DictationStore::new(&data_dir).list().unwrap()[0].outcome,
            DictationDeliveryRecord::Copied {
                reason: Some(code.into())
            }
        );
        cx.executor().advance_clock(Duration::from_secs(2));
        cx.run_until_parked();
    }
}

#[gpui::test]
fn portal_interruption_finishes_once_without_delivering_or_recreating_text(
    cx: &mut TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let (state, fakes) = setup(cx, dir.path(), |c| {
        quiet(c);
        c.dictation.press_enter = true;
        c.dictation.ai_enabled = true;
    });
    let data = state.read_with(cx, |s, _| s.paths().data_dir.clone());
    let store = DictationStore::new(&data);
    for action in [
        HotkeyAction::HoldDown,
        HotkeyAction::Toggle,
        HotkeyAction::AiToggle,
    ] {
        assert!(fakes.monitor.emit(action));
        cx.run_until_parked();
        let id = started(&fakes, cx);
        let events = fakes.link.session().0;
        if action == HotkeyAction::Toggle {
            // An unrelated reassignment does not end this toggle. Losing the
            // portal during processing must still suppress the delivery.
            fakes
                .monitor
                .emit(HotkeyAction::Interrupted(Some(HotkeyKind::Hold)));
            cx.run_until_parked();
            assert!(commands(&fakes).is_empty());
            fakes.monitor.emit(action);
            send(
                &fakes,
                LinkEvent::Dictation(DictationEvent::Processing { dictation_id: id }),
                cx,
            );
        }
        let saved = entry(&data, "Synthetic interrupted words.");
        let id = saved.id.clone();
        let removed = action == HotkeyAction::AiToggle;
        if removed {
            assert!(store.remove(&id).unwrap());
        }
        // No UI turn between the interruption and completion.
        for _ in 0..2 {
            assert!(fakes.monitor.emit(HotkeyAction::Interrupted(None)));
        }
        events
            .unbounded_send(LinkEvent::Dictation(DictationEvent::Completed {
                speech_detected: false,
                dictation_id: id.clone(),
                entry: Box::new(saved),
            }))
            .unwrap();
        cx.run_until_parked();
        assert_eq!(
            commands(&fakes),
            [LinkCommand::Finish {
                check_speech: false
            }]
        );
        assert!(fakes.output.take_deliveries().is_empty());
        if removed {
            assert!(store.get(&id).unwrap().is_none());
            assert_eq!(
                phase(&fakes, cx),
                Some(Phase::Failed(Failure::ShortcutInterrupted))
            );
        } else {
            assert_eq!(
                phase(&fakes, cx),
                Some(Phase::Failed(Failure::ShortcutSaved))
            );
            let saved = store.get(&id).unwrap().unwrap();
            assert_eq!(saved.text, "Synthetic interrupted words.");
            assert_eq!(
                saved.outcome,
                DictationDeliveryRecord::SavedOnly {
                    reason: Some("shortcut_interrupted".into()),
                }
            );
        }
        cx.executor().advance_clock(Duration::from_secs(2));
        cx.run_until_parked();
    }
    // A second, independent failure must not hide the interruption.
    fakes.monitor.emit(HotkeyAction::Toggle);
    cx.run_until_parked();
    started(&fakes, cx);
    fakes.monitor.emit(HotkeyAction::Interrupted(None));
    send(&fakes, LinkEvent::Closed(None), cx);
    assert_eq!(phase(&fakes, cx), Some(Phase::Failed(Failure::Failed)));
    cx.executor().advance_clock(Duration::from_secs(2));
    cx.run_until_parked();
    assert!(fakes.controller.read_with(cx, |ctl, cx| {
        ctl.notices(cx).contains(&Notice::ShortcutInterrupted)
    }));
}

#[gpui::test]
fn delivery_explanations_survive_reopening_the_history(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (state, fakes) = setup(cx, dir.path(), quiet);
    let data = state.read_with(cx, |s, _| s.paths().data_dir.clone());
    for (reason, code) in [
        (CopyReason::TargetChanged, "target_changed"),
        (CopyReason::PermissionMissing, "permission_missing"),
        (CopyReason::ElevatedTarget, "elevated_target"),
        (CopyReason::PasteUnavailable, "paste_unavailable"),
    ] {
        fakes.monitor.emit(HotkeyAction::Toggle);
        cx.run_until_parked();
        started(&fakes, cx);
        if reason == CopyReason::TargetChanged {
            fakes.output.target.lock().unwrap().control =
                Some(broscribe_platform::FocusedControl::new(2_u32));
        } else {
            *fakes.output.paste_failure.lock().unwrap() = Some(reason);
        }
        if reason == CopyReason::PermissionMissing {
            fakes.privacy.permissions.lock().unwrap().accessibility = PermissionState::Denied;
        }
        completed(&fakes, &data, cx);
        if reason == CopyReason::PermissionMissing {
            assert!(fakes.controller.read_with(cx, |ctl, cx| {
                ctl.notices(cx).contains(&Notice::Accessibility)
            }));
        }
        assert_eq!(phase(&fakes, cx), Some(Phase::Done(Done::Copied(code))));
        assert_eq!(
            DictationStore::new(&data).list().unwrap()[0].outcome,
            DictationDeliveryRecord::Copied {
                reason: Some(code.into())
            }
        );
        cx.executor().advance_clock(Duration::from_secs(2));
        cx.run_until_parked();
    }

    fakes.monitor.emit(HotkeyAction::Toggle);
    cx.run_until_parked();
    started(&fakes, cx);
    fakes.output.target.lock().unwrap().secure_input = true;
    completed(&fakes, &data, cx);
    assert_eq!(phase(&fakes, cx), Some(Phase::Done(Done::Protected)));
    assert_eq!(
        DictationStore::new(&data).list().unwrap()[0].outcome,
        DictationDeliveryRecord::SavedOnly {
            reason: Some("secure_field".into())
        }
    );
}

#[gpui::test]
fn failed_delivery_preserves_the_saved_entry_even_if_the_update_fails(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (state, fakes) = setup(cx, dir.path(), quiet);
    let data = state.read_with(cx, |s, _| s.paths().data_dir.clone());
    fakes
        .output
        .deliver_fails
        .store(true, std::sync::atomic::Ordering::Relaxed);
    for block_update in [false, true] {
        fakes.monitor.emit(HotkeyAction::Toggle);
        cx.run_until_parked();
        started(&fakes, cx);
        let release = fakes
            .controller
            .update(cx, |ctl, _| ctl.hold_next_delivery());
        completed(&fakes, &data, cx);
        if block_update {
            // The initial save succeeded. Prevent just the follow-up write.
            let lock = data.join("dictation/.lock");
            std::fs::remove_file(&lock).unwrap();
            std::fs::create_dir(lock).unwrap();
        }
        release.send(()).unwrap();
        cx.run_until_parked();
        assert_eq!(phase(&fakes, cx), Some(Phase::Failed(Failure::Delivery)));
        let entries = DictationStore::new(&data).list().unwrap();
        assert_eq!(entries[0].text, "Synthetic words.");
        assert_eq!(
            entries[0].outcome,
            DictationDeliveryRecord::SavedOnly {
                reason: (!block_update).then(|| "delivery_failed".into())
            }
        );
        cx.executor().advance_clock(Duration::from_secs(5));
        cx.run_until_parked();
    }
}

#[gpui::test]
fn escape_closes_the_language_list_before_it_cancels(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (state, fakes) = setup(cx, dir.path(), quiet);
    fakes.monitor.emit(HotkeyAction::Toggle);
    cx.run_until_parked();
    started(&fakes, cx);
    fakes
        .controller
        .update(cx, |ctl, cx| ctl.set_languages_open(true, cx));
    // Open without the keyboard, the global Esc stays armed (and closes the
    // list first).
    assert_eq!(
        fakes.monitor.calls().last(),
        Some(&HotkeyCall::CancelActive(true))
    );
    fakes
        .controller
        .update(cx, |ctl, _| ctl.set_picker_focus(true));
    // While the list has the keyboard, Esc belongs to it, not to the global shortcut.
    assert_eq!(
        fakes.monitor.calls().last(),
        Some(&HotkeyCall::CancelActive(false))
    );
    fakes.controller.update(cx, |ctl, cx| ctl.escape(cx));
    fakes.controller.read_with(cx, |ctl, _| {
        let session = ctl.session().unwrap();
        assert!(!session.languages_open);
        assert!(session.is_active());
    });
    assert!(commands(&fakes).is_empty());

    fakes
        .controller
        .update(cx, |ctl, cx| ctl.set_translate(Some("fr".into()), cx));
    cx.run_until_parked();
    assert_eq!(
        commands(&fakes),
        [LinkCommand::Translate(Some("fr".into()))]
    );
    // The pick is remembered once the agent takes it.
    send(&fakes, LinkEvent::TranslateAccepted(Some("fr".into())), cx);
    let data_dir = state.read_with(cx, |s, _| s.paths().data_dir.clone());
    assert_eq!(
        Config::load(&data_dir)
            .unwrap()
            .dictation
            .recent_translate_languages,
        ["fr"]
    );

    assert!(fakes.monitor.emit(HotkeyAction::Cancel));
    cx.run_until_parked();
    assert_eq!(commands(&fakes), [LinkCommand::Cancel]);
    send(
        &fakes,
        LinkEvent::Dictation(DictationEvent::Cancelled {
            dictation_id: DictationId::generate(),
        }),
        cx,
    );
    assert_eq!(phase(&fakes, cx), None);
}

#[gpui::test]
fn failures_say_what_happened_and_keep_text_in_recent(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (state, fakes) = setup(cx, dir.path(), quiet);
    let data_dir = state.read_with(cx, |s, _| s.paths().data_dir.clone());
    let mut kept = entry(&data_dir, "Synthetic partial.");
    kept.outcome = DictationDeliveryRecord::SavedOnly {
        reason: Some("The dictation worker failed.".into()),
    };
    let mut held = kept.clone();
    held.stage = Some(broscribe_core::dictation::DictationStage::AwaitingRewrite);
    held.rewrite_review = Some(broscribe_core::dictation::RewriteReview {
        warning: broscribe_core::dictation::RewriteWarning::Answer,
        suggestion: "Here is an answer.".into(),
    });
    // A preemption says the text is in Recent only when the agent saved it.
    let preempted_saved = entry(&data_dir, "Synthetic words before the meeting.");
    let cases: Vec<(LinkEvent, Failure)> = vec![
        (
            LinkEvent::Dictation(DictationEvent::Completed {
                speech_detected: false,
                dictation_id: held.id.clone(),
                entry: Box::new(held),
            }),
            Failure::ReviewRewrite,
        ),
        (
            LinkEvent::Dictation(DictationEvent::Completed {
                speech_detected: false,
                dictation_id: kept.id.clone(),
                entry: Box::new(kept),
            }),
            Failure::KeptInRecent,
        ),
        (
            LinkEvent::Dictation(DictationEvent::Cancelled {
                dictation_id: DictationId::generate(),
            }),
            Failure::NoSpeech,
        ),
        (
            LinkEvent::Dictation(DictationEvent::Preempted {
                dictation_id: DictationId::generate(),
                reason: "A meeting recording started.".into(),
            }),
            Failure::MeetingStopped,
        ),
        (
            LinkEvent::Dictation(DictationEvent::Preempted {
                dictation_id: preempted_saved.id.clone(),
                reason: "A meeting recording started.".into(),
            }),
            Failure::Meeting,
        ),
        (
            LinkEvent::Closed(Some(IpcError::new(
                crate::daemon::AGENT_UNREACHABLE,
                "synthetic",
            ))),
            Failure::Agent,
        ),
        (
            LinkEvent::Dictation(DictationEvent::Failed {
                dictation_id: DictationId::generate(),
                code: "dictation_microphone".into(),
                message: "Could not start the dictation microphone.".into(),
            }),
            Failure::Microphone,
        ),
    ];
    for (event, failure) in cases {
        fakes.monitor.emit(HotkeyAction::Toggle);
        cx.run_until_parked();
        started(&fakes, cx);
        send(&fakes, event, cx);
        assert_eq!(phase(&fakes, cx), Some(Phase::Failed(failure)));
        assert!(fakes.output.take_deliveries().is_empty());
        cx.executor().advance_clock(Duration::from_secs(2));
        cx.run_until_parked();
    }
    // The microphone notice stays until the next dictation starts.
    fakes.controller.read_with(cx, |ctl, cx| {
        assert!(ctl.notices(cx).contains(&Notice::Microphone));
    });
}

#[gpui::test]
fn the_start_chime_plays_before_capture_and_the_stop_chime_after(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (state, fakes) = setup(cx, dir.path(), |_| {});
    let data_dir = state.read_with(cx, |s, _| s.paths().data_dir.clone());
    fakes
        .cues
        .hold
        .store(true, std::sync::atomic::Ordering::Relaxed);
    fakes.monitor.emit(HotkeyAction::HoldDown);
    cx.run_until_parked();
    assert_eq!(fakes.cues.plays().len(), 1);
    // The agent (which mutes system audio) hears nothing until the chime has
    // played, however long the device takes to start.
    cx.executor().advance_clock(Duration::from_millis(400));
    cx.run_until_parked();
    assert!(fakes.link.starts.lock().unwrap().is_empty());
    fakes.cues.finish();
    cx.run_until_parked();
    assert_eq!(
        fakes.link.starts.lock().unwrap()[0].mode,
        DictationMode::Hold
    );
    started(&fakes, cx);
    fakes.monitor.emit(HotkeyAction::HoldUp);
    cx.run_until_parked();
    assert_eq!(
        commands(&fakes),
        [LinkCommand::Finish {
            check_speech: false
        }]
    );
    let saved = entry(&data_dir, "Synthetic hold.");
    send(
        &fakes,
        LinkEvent::Dictation(DictationEvent::Completed {
            speech_detected: false,
            dictation_id: saved.id.clone(),
            entry: Box::new(saved),
        }),
        cx,
    );
    assert_eq!(fakes.cues.plays().len(), 2);

    // A stalled device holds the start only so long.
    cx.executor().advance_clock(Duration::from_secs(2));
    cx.run_until_parked();
    fakes.monitor.emit(HotkeyAction::Toggle);
    cx.run_until_parked();
    assert_eq!(fakes.link.starts.lock().unwrap().len(), 1);
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    assert_eq!(fakes.link.starts.lock().unwrap().len(), 2);
    fakes.controller.update(cx, |ctl, cx| ctl.cancel(cx));
    cx.run_until_parked();

    // Without sound output, dictation still starts at once.
    fakes
        .cues
        .unavailable
        .store(true, std::sync::atomic::Ordering::Relaxed);
    fakes.monitor.emit(HotkeyAction::Toggle);
    cx.run_until_parked();
    assert_eq!(fakes.link.starts.lock().unwrap().len(), 3);
}

#[gpui::test]
fn a_quick_tap_before_the_microphone_opens_writes_nothing(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (_, fakes) = setup(cx, dir.path(), |_| {});
    fakes.monitor.emit(HotkeyAction::HoldDown);
    fakes.monitor.emit(HotkeyAction::HoldUp);
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_millis(400));
    cx.run_until_parked();
    assert!(fakes.link.starts.lock().unwrap().is_empty());
    assert_eq!(phase(&fakes, cx), None);
}

#[gpui::test]
fn mic_readiness_is_bound_to_the_open_session_and_stops_at_release(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (_, fakes) = setup(cx, dir.path(), quiet);
    let evidence = |id, age| {
        LinkEvent::Dictation(DictationEvent::Level {
            dictation_id: id,
            level: 0.9,
            input: Some(broscribe_ipc::dictation::DictationInput {
                mic_fallback: true,
                channel_fallback: false,
                first_signal_age_ms: age,
            }),
        })
    };
    fakes.monitor.emit(HotkeyAction::HoldDown);
    cx.run_until_parked();
    let stale = started(&fakes, cx);
    let old = fakes.link.session().0;
    fakes.monitor.emit(HotkeyAction::Cancel);
    fakes.monitor.emit(HotkeyAction::HoldDown);
    cx.run_until_parked();
    let id = started(&fakes, cx);
    old.unbounded_send(evidence(id.clone(), Some(0))).unwrap();
    send(&fakes, evidence(stale, Some(0)), cx);
    send(&fakes, evidence(id.clone(), None), cx);
    assert_eq!(phase(&fakes, cx), Some(Phase::Arming));
    fakes.monitor.emit(HotkeyAction::HoldUp);
    send(&fakes, evidence(id, Some(10)), cx);
    assert_eq!(phase(&fakes, cx), Some(Phase::Writing));
    assert_eq!(
        commands(&fakes),
        [LinkCommand::Finish {
            check_speech: false
        }]
    );
}

mod preview;

fn visual_setup(
    cx: &mut TestAppContext,
    dir: &std::path::Path,
    current: Arc<std::sync::Mutex<Option<DictationId>>>,
    desktop: broscribe_platform::fakes::FakeDesktopInterruptions,
) -> (Entity<AppState>, DictationFakes) {
    let (state, fakes) = setup(cx, dir, |config| {
        quiet(config);
        config.library = Some(dir.join("lib"));
        config.visual_context.dictation = true;
        config.dictation.hold_literal = true;
    });
    let transport = crate::test_support::FakeTransport::with_handler(move |call| {
        if matches!(call, broscribe_ipc::Call::CaptureInterval) {
            return Ok(serde_json::json!(
                current
                    .lock()
                    .unwrap()
                    .clone()
                    .map(broscribe_ipc::protocol::CaptureInterval::Dictation)
            ));
        }
        Ok(serde_json::Value::Null)
    });
    let daemon = cx.update(|cx| crate::daemon::DaemonClient::detached(transport, cx));
    let watcher = broscribe_platform::fakes::FakeLibraryWatcher::default();
    state.update(cx, |s, cx| {
        s.attach_daemon(daemon, cx);
        s.attach_watcher(&watcher, cx).unwrap();
        s.visual_policy.set_desktop(Some(Box::new(desktop)));
    });
    (state, fakes)
}

#[gpui::test]
fn visual_capture_only_lasts_while_listening_to_a_shortcut(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let active = Arc::new(std::sync::Mutex::new(None));
    let (state, fakes) = visual_setup(cx, dir.path(), active.clone(), Default::default());
    let ctl = &fakes.controller;
    let capture = |cx: &mut TestAppContext| {
        ctl.read_with(cx, |c, _| c.session().and_then(Session::visual_capture))
    };
    let signal = |signal: Option<u64>, cx: &mut TestAppContext| {
        let id = started(&fakes, cx);
        assert!(capture(cx).is_none());
        send(
            &fakes,
            LinkEvent::Dictation(DictationEvent::Level {
                dictation_id: id.clone(),
                level: 0.8,
                input: signal.map(|age| broscribe_ipc::dictation::DictationInput {
                    mic_fallback: false,
                    channel_fallback: false,
                    first_signal_age_ms: Some(age),
                }),
            }),
            cx,
        );
        assert_eq!(phase(&fakes, cx), Some(Phase::Listening));
        id
    };
    let begin = |origin, age, cx: &mut TestAppContext| {
        ctl.update(cx, |c, cx| c.start(origin, cx));
        signal(age, cx)
    };
    let shortcut = Origin::Shortcut(HotkeyKind::Toggle);
    let open_languages = |cx: &mut TestAppContext| {
        ctl.update(cx, |c, cx| {
            c.set_languages_open(true, cx);
            assert!(c.session().unwrap().languages_open);
            c.set_languages_open(false, cx);
        });
    };
    ctl.update(cx, |c, cx| c.start(shortcut, cx));
    open_languages(cx);
    signal(Some(0), cx);
    assert!(capture(cx).is_none());
    ctl.update(cx, |c, cx| c.cancel(cx));
    for (origin, signal) in [
        (Origin::Test, Some(0)),
        (Origin::Temporary(state.entity_id()), Some(0)),
        (Origin::Shortcut(HotkeyKind::Hold), Some(0)),
        (shortcut, None),
        (shortcut, Some(u64::MAX)),
    ] {
        begin(origin, signal, cx);
        assert!(capture(cx).is_none());
        ctl.update(cx, |c, cx| c.cancel(cx));
    }
    edit_config(&state, cx, |c| {
        c.dictation.hold_literal = false;
        c.dictation.toggle_literal = true;
    });
    for kind in [HotkeyKind::Hold, HotkeyKind::Toggle] {
        begin(Origin::Shortcut(kind), Some(0), cx);
        assert!(capture(cx).is_none());
        ctl.update(cx, |c, cx| c.cancel(cx));
    }
    begin(Origin::Shortcut(HotkeyKind::AiToggle), Some(0), cx);
    assert!(capture(cx).is_some());
    ctl.update(cx, |c, cx| c.cancel(cx));
    edit_config(&state, cx, |c| c.dictation.toggle_literal = false);
    for invalidate in [
        (|app: &mut TargetApp| app.secure_input = true) as fn(&mut TargetApp),
        |app| app.pid = std::process::id(),
        |app| app.window_id = None,
        |app| app.control = None,
    ] {
        invalidate(&mut fakes.output.target.lock().unwrap());
        begin(shortcut, Some(0), cx);
        assert!(capture(cx).is_none());
        ctl.update(cx, |c, cx| c.cancel(cx));
        *fakes.output.target.lock().unwrap() = crate::test_support::fake_target();
    }
    for end in ["finish", "cancel", "processing", "languages", "disconnect"] {
        let id = begin(shortcut, Some(0), cx);
        let prior = capture(cx).unwrap();
        // The agent still reports a different dictation or none at all.
        let stale = state.update(cx, |s, cx| {
            s.visual_picker(broscribe_platform::visual_context::Purpose::Dictation, cx)
        });
        cx.run_until_parked();
        assert!(futures::executor::block_on(stale).is_none());
        *active.lock().unwrap() = Some(id.clone());
        let picker = state.update(cx, |s, cx| {
            s.visual_picker(broscribe_platform::visual_context::Purpose::Dictation, cx)
        });
        cx.run_until_parked();
        let picker = futures::executor::block_on(picker).unwrap();
        assert!(prior.active() && picker.active());
        match end {
            "finish" => ctl.update(cx, |c, cx| c.finish(cx)),
            "cancel" => ctl.update(cx, |c, cx| c.cancel(cx)),
            "languages" => {
                open_languages(cx);
                assert_eq!(phase(&fakes, cx), Some(Phase::Listening));
                assert!(ctl.read_with(cx, |c, _| c.session().unwrap().can_verify_target()));
            }
            "processing" => send(
                &fakes,
                LinkEvent::Dictation(DictationEvent::Processing { dictation_id: id }),
                cx,
            ),
            _ => send(&fakes, LinkEvent::Closed(None), cx),
        }
        assert!(
            !prior.active() && !picker.active() && capture(cx).is_none(),
            "{end}"
        );
        ctl.update(cx, |c, cx| c.cancel(cx));
    }
}

#[gpui::test]
fn levels_repaint_only_when_their_step_changes(cx: &mut TestAppContext) {
    assert_eq!(quantize(0.0), 0);
    assert_eq!(quantize(0.01), 0);
    assert_eq!(quantize(f32::NAN), 0);
    assert_eq!(quantize(1.0), LEVEL_STEPS);
    let dir = tempfile::tempdir().unwrap();
    let (_, fakes) = setup(cx, dir.path(), quiet);
    fakes.monitor.emit(HotkeyAction::Toggle);
    cx.run_until_parked();
    let id = started(&fakes, cx);
    send(
        &fakes,
        LinkEvent::Dictation(DictationEvent::Level {
            dictation_id: id.clone(),
            level: 0.,
            input: None,
        }),
        cx,
    );
    let notified = std::rc::Rc::new(std::cell::Cell::new(0));
    let _watch = cx.update(|cx| {
        let notified = notified.clone();
        cx.subscribe(&fakes.controller, move |_, _: &LiveInput, _| {
            notified.set(notified.get() + 1)
        })
    });
    for level in [0.5, 0.45, 0.48, 0.9] {
        send(
            &fakes,
            LinkEvent::Dictation(DictationEvent::Level {
                dictation_id: id.clone(),
                level,
                input: None,
            }),
            cx,
        );
    }
    assert_eq!(notified.get(), 2);
}

#[gpui::test]
fn recent_reads_and_removes_the_profile_files(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (state, fakes) = setup(cx, dir.path(), quiet);
    let data_dir = state.read_with(cx, |s, _| s.paths().data_dir.clone());
    let first = entry(&data_dir, "Synthetic first.");
    let second = entry(&data_dir, "Synthetic second.");
    fakes
        .controller
        .update(cx, |ctl, cx| ctl.refresh_recents(cx));
    cx.run_until_parked();
    fakes.controller.read_with(cx, |ctl, _| {
        let texts: Vec<_> = ctl
            .recents()
            .unwrap()
            .iter()
            .map(|e| e.text.clone())
            .collect();
        assert_eq!(texts, ["Synthetic second.", "Synthetic first."]);
    });
    fakes
        .controller
        .update(cx, |ctl, cx| ctl.remove_recent(second.id.clone(), cx));
    cx.run_until_parked();
    let store = DictationStore::new(&data_dir);
    assert_eq!(store.list().unwrap(), vec![first]);
    fakes
        .controller
        .update(cx, |ctl, cx| ctl.clear_recents(false, cx))
        .detach();
    cx.run_until_parked();
    assert!(store.list().unwrap().is_empty());
}

fn completed(fakes: &DictationFakes, data_dir: &std::path::Path, cx: &mut TestAppContext) {
    let saved = entry(data_dir, "Synthetic words.");
    send(
        fakes,
        LinkEvent::Dictation(DictationEvent::Completed {
            speech_detected: false,
            dictation_id: saved.id.clone(),
            entry: Box::new(saved),
        }),
        cx,
    );
}

#[gpui::test]
fn without_a_known_app_in_front_the_text_is_only_copied(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (state, fakes) = setup(cx, dir.path(), |c| {
        quiet(c);
        c.dictation.press_enter = true;
    });
    let data_dir = state.read_with(cx, |s, _| s.paths().data_dir.clone());
    fakes
        .output
        .capture_fails
        .store(true, std::sync::atomic::Ordering::Relaxed);
    // Wayland has no target either, but paste is unsupported in every window.
    use DictationAfterAction::{Copy, Paste};
    let unsupported = Some(CopyReason::Unsupported);
    for (action, fallback, code) in [
        (Paste, None, "target_unknown"),
        (Paste, unsupported, "unsupported"),
        (Copy, unsupported, "copy_only"),
    ] {
        *fakes.output.paste_failure.lock().unwrap() = fallback;
        edit_config(&state, cx, |c| c.dictation.after_action = action);
        fakes.monitor.emit(HotkeyAction::Toggle);
        cx.run_until_parked();
        assert_eq!(
            fakes.link.starts.lock().unwrap().last().unwrap().target_app,
            None
        );
        started(&fakes, cx);
        completed(&fakes, &data_dir, cx);
        let options = fakes.output.take_deliveries().pop().unwrap().options;
        assert!(!options.paste && !options.press_enter && options.expected_target.is_none());
        assert_eq!(phase(&fakes, cx), Some(Phase::Done(Done::Copied(code))));
        cx.executor().advance_clock(Duration::from_secs(2));
        cx.run_until_parked();
    }
}

#[gpui::test]
fn escape_before_a_queued_completion_pastes_nothing_and_stays_quiet(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (state, fakes) = setup(cx, dir.path(), |_| {});
    let data_dir = state.read_with(cx, |s, _| s.paths().data_dir.clone());
    fakes.monitor.emit(HotkeyAction::Toggle);
    cx.run_until_parked();
    started(&fakes, cx);
    assert_eq!(fakes.cues.plays().len(), 1);
    let (events, _) = fakes.link.session();
    assert!(fakes.monitor.emit(HotkeyAction::Cancel));
    // The agent finished before it saw the cancel.
    let saved = entry(&data_dir, "Synthetic words said before Esc.");
    events
        .unbounded_send(LinkEvent::Dictation(DictationEvent::Completed {
            speech_detected: false,
            dictation_id: saved.id.clone(),
            entry: Box::new(saved.clone()),
        }))
        .unwrap();
    events.unbounded_send(LinkEvent::Closed(None)).unwrap();
    cx.run_until_parked();
    assert_eq!(phase(&fakes, cx), None);
    assert!(fakes.output.take_deliveries().is_empty());
    assert_eq!(fakes.cues.plays().len(), 1, "no stop chime");
    assert_eq!(commands(&fakes), [LinkCommand::Cancel]);
    // What the agent saved still shows in Recent.
    fakes.controller.read_with(cx, |ctl, _| {
        assert_eq!(ctl.recents().unwrap()[0].id, saved.id);
    });
    // A new press starts a new dictation; it never finishes the cancelled one.
    fakes.monitor.emit(HotkeyAction::Toggle);
    cx.run_until_parked();
    assert_eq!(fakes.link.starts.lock().unwrap().len(), 2);
    assert_eq!(phase(&fakes, cx), Some(Phase::Arming));
}

#[gpui::test]
fn escape_while_the_agent_is_still_starting_ends_at_once(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (_, fakes) = setup(cx, dir.path(), quiet);
    fakes.monitor.emit(HotkeyAction::Toggle);
    cx.run_until_parked();
    // dictation.start is in flight: no Started yet.
    assert_eq!(fakes.link.starts.lock().unwrap().len(), 1);
    fakes.controller.update(cx, |ctl, cx| ctl.escape(cx));
    cx.run_until_parked();
    assert_eq!(phase(&fakes, cx), None);
    assert_eq!(commands(&fakes), [LinkCommand::Cancel]);
    // The start answering late changes nothing.
    send(&fakes, LinkEvent::Started(DictationId::generate()), cx);
    assert_eq!(phase(&fakes, cx), None);
    assert!(fakes.output.take_deliveries().is_empty());
}

#[gpui::test]
fn once_text_is_being_delivered_escape_and_the_socket_closing_change_nothing(
    cx: &mut TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let (state, fakes) = setup(cx, dir.path(), |_| {});
    let data_dir = state.read_with(cx, |s, _| s.paths().data_dir.clone());
    fakes.monitor.emit(HotkeyAction::Toggle);
    cx.run_until_parked();
    started(&fakes, cx);
    let release = fakes
        .controller
        .update(cx, |ctl, _| ctl.hold_next_delivery());
    completed(&fakes, &data_dir, cx);
    // The paste is committed: Esc is disarmed and Cancel does nothing.
    assert_eq!(
        fakes.monitor.calls().last(),
        Some(&HotkeyCall::CancelActive(false))
    );
    assert!(!fakes.monitor.emit(HotkeyAction::Cancel));
    fakes.controller.update(cx, |ctl, cx| ctl.cancel(cx));
    // The agent closes the connection normally while delivery runs.
    send(&fakes, LinkEvent::Closed(None), cx);
    fakes.controller.read_with(cx, |ctl, cx| {
        let session = ctl.session().unwrap();
        assert_eq!(session.phase, Phase::Writing);
        assert!(session.delivering);
        assert!(!ctl.notices(cx).contains(&Notice::Microphone));
    });
    assert_eq!(fakes.cues.plays().len(), 1);
    release.send(()).unwrap();
    cx.run_until_parked();
    assert_eq!(phase(&fakes, cx), Some(Phase::Done(Done::Pasted)));
    assert_eq!(fakes.output.take_deliveries().len(), 1);
    assert_eq!(fakes.cues.plays().len(), 2, "one stop chime");
    cx.executor().advance_clock(Duration::from_secs(2));
    cx.run_until_parked();
    assert_eq!(phase(&fakes, cx), None);
}

#[gpui::test]
fn another_key_during_a_hold_cancels_even_with_the_list_open(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (_, fakes) = setup(cx, dir.path(), quiet);
    fakes.monitor.emit(HotkeyAction::HoldDown);
    cx.run_until_parked();
    started(&fakes, cx);
    fakes
        .controller
        .update(cx, |ctl, cx| ctl.set_languages_open(true, cx));
    // The Fn monitor reports the other key as Cancel and forgets the hold.
    assert!(fakes.monitor.emit(HotkeyAction::Cancel));
    cx.run_until_parked();
    assert_eq!(phase(&fakes, cx), None);
    assert_eq!(commands(&fakes), [LinkCommand::Cancel]);
}

#[gpui::test]
fn shortcuts_wait_while_settings_records_one(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (_, fakes) = setup(cx, dir.path(), quiet);
    fakes
        .controller
        .update(cx, |ctl, cx| ctl.set_recording_shortcut(true, cx));
    assert!(fakes.monitor.emit(HotkeyAction::Toggle));
    cx.run_until_parked();
    assert!(fakes.link.starts.lock().unwrap().is_empty());
    assert_eq!(phase(&fakes, cx), None);
    fakes
        .controller
        .update(cx, |ctl, cx| ctl.set_recording_shortcut(false, cx));
    fakes.monitor.emit(HotkeyAction::Toggle);
    cx.run_until_parked();
    assert_eq!(fakes.link.starts.lock().unwrap().len(), 1);
    // Starting to record cancels an active session so no release is swallowed.
    fakes
        .controller
        .update(cx, |ctl, cx| ctl.set_recording_shortcut(true, cx));
    cx.run_until_parked();
    assert_eq!(phase(&fakes, cx), None);
}

#[gpui::test]
fn refused_shortcuts_never_count_as_registered(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (state, fakes) = setup(cx, dir.path(), quiet);
    let defaults = fakes.monitor.calls();
    fakes
        .monitor
        .refuse
        .store(true, std::sync::atomic::Ordering::Relaxed);
    edit_config(&state, cx, |c| c.dictation.ai_enabled = true);
    assert_eq!(fakes.monitor.calls(), defaults, "nothing changed");
    fakes.controller.read_with(cx, |ctl, cx| {
        assert!(ctl.notices(cx).contains(&Notice::ShortcutsUnavailable));
    });
    // Back to what the platform holds: nothing to redo, and the notice clears.
    edit_config(&state, cx, |c| c.dictation.ai_enabled = false);
    assert_eq!(fakes.monitor.calls(), defaults);
    fakes.controller.read_with(cx, |ctl, cx| {
        assert!(!ctl.notices(cx).contains(&Notice::ShortcutsUnavailable));
    });
    // The refused set is tried again, and accepted this time.
    fakes
        .monitor
        .refuse
        .store(false, std::sync::atomic::Ordering::Relaxed);
    edit_config(&state, cx, |c| c.dictation.ai_enabled = true);
    assert!(matches!(
        fakes.monitor.calls().last(),
        Some(HotkeyCall::BindingsChanged(bindings)) if bindings.ai.is_some()
    ));
    fakes.controller.read_with(cx, |ctl, cx| {
        assert!(!ctl.notices(cx).contains(&Notice::ShortcutsUnavailable));
    });
}

#[gpui::test]
fn a_language_picked_during_the_chime_goes_with_the_start(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (state, fakes) = setup(cx, dir.path(), |_| {});
    fakes
        .cues
        .hold
        .store(true, std::sync::atomic::Ordering::Relaxed);
    fakes.monitor.emit(HotkeyAction::Toggle);
    cx.run_until_parked();
    assert_eq!(phase(&fakes, cx), Some(Phase::Arming));
    fakes
        .controller
        .update(cx, |ctl, cx| ctl.set_translate(Some("de".into()), cx));
    fakes.cues.finish();
    cx.run_until_parked();
    assert_eq!(
        fakes.link.starts.lock().unwrap()[0].translate_to.as_deref(),
        Some("de")
    );
    assert!(commands(&fakes).is_empty());
    let data_dir = state.read_with(cx, |s, _| s.paths().data_dir.clone());
    assert!(
        Config::load(&data_dir)
            .unwrap()
            .dictation
            .recent_translate_languages
            .is_empty(),
        "MRU waits for startup to succeed"
    );
    // The link is open but has not acknowledged the startup target yet.
    fakes
        .controller
        .update(cx, |ctl, cx| ctl.set_translate(Some("fr".into()), cx));
    started(&fakes, cx);
    send(&fakes, LinkEvent::TranslateRejected(Some("fr".into())), cx);
    fakes.controller.read_with(cx, |ctl, _| {
        assert_eq!(ctl.session().unwrap().translate.as_deref(), Some("de"));
    });
    assert_eq!(
        Config::load(&data_dir)
            .unwrap()
            .dictation
            .recent_translate_languages,
        ["de"]
    );
}

#[gpui::test]
fn accepted_targets_are_saved_in_acknowledgement_order(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (state, fakes) = setup(cx, dir.path(), quiet);
    fakes.monitor.emit(HotkeyAction::Toggle);
    cx.run_until_parked();
    started(&fakes, cx);
    let (events, _) = fakes.link.session();
    for tag in ["fr", "de"] {
        fakes
            .controller
            .update(cx, |ctl, cx| ctl.set_translate(Some(tag.into()), cx));
        events
            .unbounded_send(LinkEvent::TranslateAccepted(Some(tag.into())))
            .unwrap();
    }
    cx.run_until_parked();
    let data_dir = state.read_with(cx, |s, _| s.paths().data_dir.clone());
    let saved = Config::load(&data_dir).unwrap().dictation;
    assert_eq!(saved.last_translate_language.as_deref(), Some("de"));
    assert_eq!(saved.recent_translate_languages, ["de", "fr"]);
}

#[gpui::test]
fn a_refused_retarget_puts_the_previous_language_back(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (state, fakes) = setup(cx, dir.path(), quiet);
    fakes.monitor.emit(HotkeyAction::Toggle);
    cx.run_until_parked();
    started(&fakes, cx);
    let translate = |cx: &mut TestAppContext| {
        fakes
            .controller
            .read_with(cx, |ctl, _| ctl.session().unwrap().translate.clone())
    };
    fakes
        .controller
        .update(cx, |ctl, cx| ctl.set_translate(Some("fr".into()), cx));
    fakes
        .controller
        .update(cx, |ctl, cx| ctl.set_translate(Some("de".into()), cx));
    assert_eq!(translate(cx).as_deref(), Some("de"));
    send(&fakes, LinkEvent::TranslateAccepted(Some("fr".into())), cx);
    // Still waiting on the second answer: the screen keeps the latest pick.
    assert_eq!(translate(cx).as_deref(), Some("de"));
    send(&fakes, LinkEvent::TranslateRejected(Some("de".into())), cx);
    assert_eq!(translate(cx).as_deref(), Some("fr"));
    let data_dir = state.read_with(cx, |s, _| s.paths().data_dir.clone());
    assert_eq!(
        Config::load(&data_dir)
            .unwrap()
            .dictation
            .recent_translate_languages,
        ["fr"],
        "only what BroScribe Agent took is remembered"
    );
    // Once the text is being written, picks are ignored.
    send(
        &fakes,
        LinkEvent::Dictation(DictationEvent::Processing {
            dictation_id: DictationId::generate(),
        }),
        cx,
    );
    fakes
        .controller
        .update(cx, |ctl, cx| ctl.set_translate(None, cx));
    assert_eq!(translate(cx).as_deref(), Some("fr"));
}

fn popup_fakes(
    cx: &mut TestAppContext,
    dir: &std::path::Path,
) -> (Entity<AppState>, DictationFakes) {
    let state = dictation_state(cx, dir, quiet);
    cx.update(crate::ui::theme::init);
    let overlay = std::rc::Rc::new(FakeOverlay {
        panel: true,
        ..FakeOverlay::default()
    });
    let fakes = attach_dictation(&state, overlay, cx);
    (state, fakes)
}

fn popup_window(fakes: &DictationFakes, cx: &mut TestAppContext) -> Option<gpui::AnyWindowHandle> {
    fakes.controller.read_with(cx, |ctl, _| ctl.popup_window())
}

fn window_open(handle: gpui::AnyWindowHandle, cx: &mut TestAppContext) -> bool {
    cx.update(|cx| cx.windows().contains(&handle))
}

#[gpui::test]
fn the_popup_opens_after_the_start_and_its_cancel_closes_it(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (_, fakes) = popup_fakes(cx, dir.path());
    fakes.monitor.emit(HotkeyAction::Toggle);
    cx.run_until_parked();
    let handle = popup_window(&fakes, cx).expect("the popup opened");
    let vcx = &mut gpui::VisualTestContext::from_window(handle, cx);
    started(&fakes, vcx);
    crate::test_support::click_id(vcx, "dictation-popup-cancel");
    assert_eq!(phase(&fakes, vcx), None);
    assert_eq!(commands(&fakes), [LinkCommand::Cancel]);
    assert!(popup_window(&fakes, vcx).is_none());
    assert!(!window_open(handle, vcx), "no orphaned popup window");
}

#[gpui::test]
fn the_popup_closes_after_the_result_and_never_outlives_a_quick_end(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (state, fakes) = popup_fakes(cx, dir.path());
    let data_dir = state.read_with(cx, |s, _| s.paths().data_dir.clone());
    fakes.monitor.emit(HotkeyAction::Toggle);
    cx.run_until_parked();
    let handle = popup_window(&fakes, cx).unwrap();
    started(&fakes, cx);
    completed(&fakes, &data_dir, cx);
    assert_eq!(phase(&fakes, cx), Some(Phase::Done(Done::Pasted)));
    assert!(window_open(handle, cx), "the result shows");
    cx.executor().advance_clock(Duration::from_secs(2));
    cx.run_until_parked();
    assert_eq!(phase(&fakes, cx), None);
    assert!(!window_open(handle, cx));

    // A dictation that ends before the deferred open never shows one.
    let before = cx.update(|cx| cx.windows().len());
    fakes.controller.update(cx, |ctl, cx| {
        ctl.start(Origin::Shortcut(HotkeyKind::Toggle), cx);
        ctl.cancel(cx);
    });
    cx.run_until_parked();
    assert!(popup_window(&fakes, cx).is_none());
    assert_eq!(cx.update(|cx| cx.windows().len()), before);
}

#[gpui::test]
fn global_escape_cancels_during_arming_through_the_monitor(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (_state, fakes) = setup(cx, dir.path(), |c| {
        c.dictation.sound_enabled = true;
    });
    fakes
        .cues
        .hold
        .store(true, std::sync::atomic::Ordering::Relaxed);
    fakes.monitor.emit(HotkeyAction::Toggle);
    cx.run_until_parked();
    assert_eq!(phase(&fakes, cx), Some(Phase::Arming));
    assert_eq!(
        fakes.monitor.calls().last(),
        Some(&HotkeyCall::CancelActive(true))
    );
    assert!(fakes.monitor.emit(HotkeyAction::Cancel));
    cx.run_until_parked();
    assert_eq!(phase(&fakes, cx), None);
    assert_eq!(
        fakes.monitor.calls().last(),
        Some(&HotkeyCall::CancelActive(false))
    );
    assert!(fakes.link.starts.lock().unwrap().is_empty());
}

#[gpui::test]
fn dont_translate_during_arming_overrides_a_configured_default(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (_state, fakes) = setup(cx, dir.path(), |c| {
        c.dictation.sound_enabled = true;
        c.dictation.translate =
            broscribe_core::dictation_config::DictationTranslateMode::Language("pt-BR".into());
    });
    fakes
        .cues
        .hold
        .store(true, std::sync::atomic::Ordering::Relaxed);
    fakes.monitor.emit(HotkeyAction::Toggle);
    cx.run_until_parked();
    assert_eq!(phase(&fakes, cx), Some(Phase::Arming));
    fakes
        .controller
        .update(cx, |ctl, cx| ctl.set_translate(None, cx));
    fakes.cues.finish();
    cx.run_until_parked();
    started(&fakes, cx);
    assert_eq!(commands(&fakes), [LinkCommand::Translate(None)]);
}

#[gpui::test]
fn missing_input_monitoring_does_not_report_a_shortcut_conflict(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (_state, fakes) = setup(cx, dir.path(), quiet);
    fakes.controller.update(cx, |ctl, cx| {
        ctl.capabilities.requires_input_monitoring = true;
        ctl.permissions.input_monitoring = PermissionState::Denied;
        ctl.hotkey_issues = vec![HotkeyRegistrationIssue {
            kind: HotkeyKind::Hold,
            already_in_use: false,
            permission_missing: true,
            message: String::new(),
        }];
        let notices = ctl.notices(cx);
        assert!(notices.contains(&Notice::InputMonitoring));
        assert!(!notices.contains(&Notice::ShortcutTaken(shortcuts::Shortcut::Hold)));
    });
}

fn entry_with_audio(
    data_dir: &std::path::Path,
    text: &str,
) -> broscribe_core::dictation::DictationEntry {
    use broscribe_core::dictation::DictationStore;
    use broscribe_core::dictation_config::DictationAudioRetention;

    Config::update(data_dir, |config| {
        config.dictation.keep_audio = DictationAudioRetention::Days3;
        Ok(())
    })
    .unwrap();
    let store = DictationStore::new(data_dir);
    let entry = crate::test_support::recent_entry(text, Some("Example Notes"), None);
    let saved = store
        .append(
            entry,
            Some(b"synthetic wav"),
            chrono::Local::now().fixed_offset(),
        )
        .unwrap();
    assert!(saved.audio_file.is_some());
    saved
}

#[derive(Debug, PartialEq)]
enum PlaybackEvent {
    Prepare,
    Rate(f32),
    Play(f64),
}

struct PlaybackSpy {
    inner: FakeAudioPlayer,
    events: std::sync::Arc<std::sync::Mutex<Vec<PlaybackEvent>>>,
}
impl AudioPlayer for PlaybackSpy {
    fn can_play_natively(&self, path: &std::path::Path) -> bool {
        self.inner.can_play_natively(path)
    }
    fn prepare(
        &mut self,
        path: &std::path::Path,
    ) -> broscribe_platform::Result<PlaybackPreparation> {
        self.events.lock().unwrap().push(PlaybackEvent::Prepare);
        self.inner.prepare(path)
    }
    fn play_prepared(
        &mut self,
        prepared: PreparedPlayback,
        start_s: f64,
        end_s: Option<f64>,
    ) -> broscribe_platform::Result<()> {
        self.events
            .lock()
            .unwrap()
            .push(PlaybackEvent::Play(start_s));
        self.inner.play_prepared(prepared, start_s, end_s)
    }
    fn set_rate(&mut self, rate: f32) -> broscribe_platform::Result<()> {
        self.events.lock().unwrap().push(PlaybackEvent::Rate(rate));
        self.inner.set_rate(rate)
    }
    fn pause(&mut self) {
        self.inner.pause()
    }
    fn resume(&mut self) -> broscribe_platform::Result<()> {
        self.inner.resume()
    }
    fn stop(&mut self) {
        self.inner.stop()
    }
    fn position_s(&self) -> Option<f64> {
        self.inner.position_s()
    }
    fn ends_clips(&self) -> bool {
        self.inner.ends_clips()
    }
    fn is_playing(&self) -> bool {
        self.inner.is_playing()
    }
    fn poll(&mut self) -> PlayerState {
        self.inner.poll()
    }
}

#[gpui::test]
fn play_recent_resets_player_rate_to_normal_without_changing_meeting_preference(
    cx: &mut TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let (state, fakes) = setup(cx, dir.path(), quiet);
    let data_dir = state.read_with(cx, |s, _| s.paths().data_dir.clone());
    let saved = entry_with_audio(&data_dir, "Synthetic spoken dictation.");
    let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));

    // Simulate MeetingView leaving the shared player at 2.0x speed.
    state.update(cx, |s, _| {
        let mut inner = FakeAudioPlayer::new(30.0);
        inner.set_rate(2.0).unwrap();
        s.playback_rate = 2.0;
        s.set_player(Box::new(PlaybackSpy {
            inner,
            events: events.clone(),
        }));
    });

    fakes
        .controller
        .update(cx, |ctl, cx| ctl.play_recent(&saved, cx));
    cx.run_until_parked();
    assert_eq!(
        fakes
            .controller
            .read_with(cx, |ctl, _| ctl.playing().cloned()),
        Some(saved.id.clone())
    );
    assert_eq!(
        *events.lock().unwrap(),
        vec![
            PlaybackEvent::Prepare,
            PlaybackEvent::Rate(1.0),
            PlaybackEvent::Play(0.0)
        ]
    );
    state.update(cx, |s, _| {
        assert_eq!(
            s.playback_rate, 2.0,
            "saved meeting playback speed must be unchanged"
        );
        assert_eq!(
            s.player_mut().unwrap().poll(),
            PlayerState::Playing { position_s: 0.0 }
        );
    });
}

#[gpui::test]
fn refresh_recents_stops_playing_or_preparing_clip_when_row_or_audio_disappears(
    cx: &mut TestAppContext,
) {
    use broscribe_core::dictation::DictationStore;
    use broscribe_core::dictation_config::DictationAudioRetention;

    let dir = tempfile::tempdir().unwrap();
    let (state, fakes) = setup(cx, dir.path(), quiet);
    let data_dir = state.read_with(cx, |s, _| s.paths().data_dir.clone());
    let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    state.update(cx, |s, _| {
        s.set_player(Box::new(PlaybackSpy {
            inner: FakeAudioPlayer::new(30.0),
            events: events.clone(),
        }));
    });

    // 1) Active playback stops when Recents is cleared externally.
    let clip1 = entry_with_audio(&data_dir, "First clip.");
    fakes
        .controller
        .update(cx, |ctl, cx| ctl.play_recent(&clip1, cx));
    cx.run_until_parked();
    assert_eq!(
        fakes
            .controller
            .read_with(cx, |ctl, _| ctl.playing().cloned()),
        Some(clip1.id.clone())
    );
    DictationStore::new(&data_dir).clear().unwrap();
    fakes
        .controller
        .update(cx, |ctl, cx| ctl.refresh_recents(cx));
    cx.run_until_parked();
    assert_eq!(
        fakes
            .controller
            .read_with(cx, |ctl, _| ctl.playing().cloned()),
        None
    );
    state.update(cx, |s, _| {
        assert_eq!(s.player_mut().unwrap().poll(), PlayerState::Stopped);
    });

    // 2) Active playback stops when retention strips the row's audio_file.
    let clip2 = entry_with_audio(&data_dir, "Second clip.");
    fakes
        .controller
        .update(cx, |ctl, cx| ctl.play_recent(&clip2, cx));
    cx.run_until_parked();
    Config::update(&data_dir, |config| {
        config.dictation.keep_audio = DictationAudioRetention::Never;
        Ok(())
    })
    .unwrap();
    let store = DictationStore::new(&data_dir);
    store
        .prune_retained(chrono::Local::now().fixed_offset())
        .unwrap();
    fakes
        .controller
        .update(cx, |ctl, cx| ctl.refresh_recents(cx));
    cx.run_until_parked();
    assert_eq!(
        fakes
            .controller
            .read_with(cx, |ctl, _| ctl.playing().cloned()),
        None
    );
    state.update(cx, |s, _| {
        assert_eq!(s.player_mut().unwrap().poll(), PlayerState::Stopped);
    });

    // 3) Pending preparation is revoked by refresh_recents before its completion
    //    runs, so the finished preparation never reaches play_prepared.
    let clip3 = entry_with_audio(&data_dir, "Third clip.");
    let clip3_audio = DictationStore::new(&data_dir)
        .audio_path(&clip3)
        .unwrap()
        .unwrap();
    let clip3_bytes = std::fs::read(&clip3_audio).unwrap();
    DictationStore::new(&data_dir).clear().unwrap();
    std::fs::create_dir_all(clip3_audio.parent().unwrap()).unwrap();
    std::fs::write(&clip3_audio, &clip3_bytes).unwrap();
    events.lock().unwrap().clear();
    // Complete refresh_recents' background read first so its foreground handler
    // is queued strictly ahead of play_recent's completion on this session.
    fakes
        .controller
        .update(cx, |ctl, cx| ctl.refresh_recents(cx));
    while cx.dispatcher.tick(true) {}
    fakes.controller.update(cx, |ctl, cx| {
        ctl.play_recent(&clip3, cx);
        assert_eq!(ctl.playing(), Some(&clip3.id));
    });
    assert_eq!(*events.lock().unwrap(), [PlaybackEvent::Prepare]);
    cx.run_until_parked();
    assert_eq!(
        *events.lock().unwrap(),
        [PlaybackEvent::Prepare],
        "revoked preparation must never reach play_prepared"
    );
    assert_eq!(
        fakes
            .controller
            .read_with(cx, |ctl, _| ctl.playing().cloned()),
        None
    );
    state.update(cx, |s, _| {
        assert_eq!(s.player_mut().unwrap().poll(), PlayerState::Stopped);
    });

    // 4) Unreadable Recents hides the list and stops active playback.
    let clip4 = entry_with_audio(&data_dir, "Fourth clip.");
    fakes
        .controller
        .update(cx, |ctl, cx| ctl.play_recent(&clip4, cx));
    cx.run_until_parked();
    std::fs::write(
        data_dir.join("dictation").join("recents.json"),
        b"{not json",
    )
    .unwrap();
    fakes
        .controller
        .update(cx, |ctl, cx| ctl.refresh_recents(cx));
    cx.run_until_parked();
    assert_eq!(
        fakes
            .controller
            .read_with(cx, |ctl, _| ctl.playing().cloned()),
        None
    );
    state.update(cx, |s, _| {
        assert_eq!(s.player_mut().unwrap().poll(), PlayerState::Stopped);
    });
}

#[gpui::test]
fn shortcut_practice_ignores_actions_queued_before_switching_modes(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (state, fakes) = setup(cx, dir.path(), quiet);
    let owner = state.entity_id();
    fakes.controller.update(cx, |ctl, cx| {
        let stale = Instant::now() - Duration::from_secs(1);
        assert!(ctl.begin_practice(owner, cx));
        ctl.hotkey(HotkeyAction::Toggle, stale, cx);
        assert!(!ctl.is_active());
        ctl.hotkey(HotkeyAction::Toggle, Instant::now(), cx);
        assert!(ctl.is_active());
        // A cancelled Fn combination is unrelated to this toggle recording.
        ctl.hotkey(HotkeyAction::Cancel, Instant::now(), cx);
        assert!(ctl.is_active());
        let release = Instant::now();
        ctl.cancel(cx);
        ctl.hotkey(HotkeyAction::Toggle, release, cx);
        assert!(!ctl.is_active(), "a queued stop must not reopen the mic");
        ctl.hotkey(HotkeyAction::HoldDown, Instant::now(), cx);
    });
    started(&fakes, cx);
    fakes.controller.update(cx, |ctl, cx| {
        ctl.hotkey(HotkeyAction::HoldUp, Instant::now(), cx);
        // A new Fn chord cannot cancel work already being transcribed.
        ctl.hotkey(HotkeyAction::Cancel, Instant::now(), cx);
        assert_eq!(ctl.session().map(|s| s.phase), Some(Phase::Writing));
        let during_practice = Instant::now();
        ctl.leave_practice(owner, cx);
        ctl.hotkey(HotkeyAction::Toggle, during_practice, cx);
        assert!(!ctl.is_active());
    });
    assert_eq!(fakes.link.starts.lock().unwrap().len(), 2);
}
