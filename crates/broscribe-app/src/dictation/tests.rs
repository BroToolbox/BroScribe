use std::time::Duration;

use broscribe_core::config::Config;
use broscribe_core::dictation::{DictationDeliveryRecord, DictationId};
use broscribe_core::dictation_config::DictationAfterAction;
use broscribe_ipc::IpcError;
use broscribe_ipc::dictation::{DictationEvent, DictationMode};
use broscribe_platform::fakes::HotkeyCall;
use broscribe_platform::{HotkeyAction, HotkeyBindings, parse_hotkey};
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

    started(&fakes, cx);
    assert_eq!(phase(&fakes, cx), Some(Phase::Listening));
    assert_eq!(
        fakes.monitor.calls().last(),
        Some(&HotkeyCall::CancelActive(true))
    );

    send(
        &fakes,
        LinkEvent::Dictation(DictationEvent::Partial {
            dictation_id: DictationId::generate(),
            text: "Synthetic words so far".into(),
        }),
        cx,
    );
    fakes.controller.read_with(cx, |ctl, _| {
        assert_eq!(ctl.session().unwrap().partial, "Synthetic words so far")
    });

    assert!(fakes.monitor.emit(HotkeyAction::Toggle));
    cx.run_until_parked();
    assert_eq!(commands(&fakes), [LinkCommand::Finish]);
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
    assert_eq!(commands(&fakes), [LinkCommand::Finish]);
    let saved = save_recent(&data_dir, "Synthetic test.", Some(TEST_TARGET), None);
    send(
        &fakes,
        LinkEvent::Dictation(DictationEvent::Completed {
            dictation_id: saved.id.clone(),
            entry: Box::new(saved),
        }),
        cx,
    );
    assert!(fakes.output.take_deliveries().is_empty());
    assert_eq!(phase(&fakes, cx), Some(Phase::Done(Done::Saved)));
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
        started(&fakes, cx);
        let saved = entry(&data_dir, "Synthetic copy.");
        send(
            &fakes,
            LinkEvent::Dictation(DictationEvent::Completed {
                dictation_id: saved.id.clone(),
                entry: Box::new(saved),
            }),
            cx,
        );
        let delivery = fakes.output.take_deliveries().pop().unwrap();
        assert!(!delivery.options.paste, "own window: {own}");
        assert!(!delivery.options.press_enter, "own window: {own}");
        assert_eq!(phase(&fakes, cx), Some(Phase::Done(Done::Copied)));
        cx.executor().advance_clock(Duration::from_secs(2));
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
    // While the list is open, Esc belongs to it, not to the global shortcut.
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
    let cases: Vec<(LinkEvent, Failure)> = vec![
        (
            LinkEvent::Dictation(DictationEvent::Completed {
                dictation_id: kept.id.clone(),
                entry: Box::new(kept),
            }),
            Failure::KeptInRecent,
        ),
        (
            LinkEvent::Dictation(DictationEvent::Cancelled {
                dictation_id: DictationId::generate(),
            }),
            Failure::NoSound,
        ),
        (
            LinkEvent::Dictation(DictationEvent::Preempted {
                dictation_id: DictationId::generate(),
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
    fakes.monitor.emit(HotkeyAction::HoldDown);
    cx.run_until_parked();
    assert_eq!(fakes.cues.plays().len(), 1);
    // The agent (which mutes system audio) hears nothing until the chime ends.
    assert!(fakes.link.starts.lock().unwrap().is_empty());
    cx.executor().advance_clock(Duration::from_millis(400));
    cx.run_until_parked();
    assert_eq!(
        fakes.link.starts.lock().unwrap()[0].mode,
        DictationMode::Hold
    );
    started(&fakes, cx);
    fakes.monitor.emit(HotkeyAction::HoldUp);
    cx.run_until_parked();
    assert_eq!(commands(&fakes), [LinkCommand::Finish]);
    let saved = entry(&data_dir, "Synthetic hold.");
    send(
        &fakes,
        LinkEvent::Dictation(DictationEvent::Completed {
            dictation_id: saved.id.clone(),
            entry: Box::new(saved),
        }),
        cx,
    );
    assert_eq!(fakes.cues.plays().len(), 2);

    // Without sound output, dictation still starts at once.
    cx.executor().advance_clock(Duration::from_secs(2));
    cx.run_until_parked();
    fakes
        .cues
        .unavailable
        .store(true, std::sync::atomic::Ordering::Relaxed);
    fakes.monitor.emit(HotkeyAction::Toggle);
    cx.run_until_parked();
    assert_eq!(fakes.link.starts.lock().unwrap().len(), 2);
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
fn levels_repaint_only_when_their_step_changes(cx: &mut TestAppContext) {
    assert_eq!(quantize(0.0), 0);
    assert_eq!(quantize(0.01), 0);
    assert_eq!(quantize(f32::NAN), 0);
    assert_eq!(quantize(1.0), LEVEL_STEPS);
    let dir = tempfile::tempdir().unwrap();
    let (_, fakes) = setup(cx, dir.path(), quiet);
    fakes.monitor.emit(HotkeyAction::Toggle);
    cx.run_until_parked();
    started(&fakes, cx);
    let notified = std::rc::Rc::new(std::cell::Cell::new(0));
    let _watch = cx.update(|cx| {
        let notified = notified.clone();
        cx.observe(&fakes.controller, move |_, _| {
            notified.set(notified.get() + 1)
        })
    });
    for level in [0.5, 0.45, 0.48, 0.9] {
        send(
            &fakes,
            LinkEvent::Dictation(DictationEvent::Level {
                dictation_id: DictationId::generate(),
                level,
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
        .update(cx, |ctl, cx| ctl.clear_recents(cx))
        .detach();
    cx.run_until_parked();
    assert!(store.list().unwrap().is_empty());
}
