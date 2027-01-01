use std::rc::Rc;
use std::time::Duration;

use broscribe_core::config::{Config, Locale};
use broscribe_core::dictation::{DictationId, DictationStore};
use broscribe_ipc::dictation::DictationEvent;
use gpui::component::{Root, Theme, ThemeMode};
use gpui::{AppContext as _, TestAppContext, VisualTestContext, px, size};

use super::popup::{DictationPopup, LanguageRow, Palette, language_rows};
use super::*;
use crate::dictation::link::{LinkCommand, LinkEvent};
use crate::test_support::{
    DictationFakes, FakeOverlay, attach_dictation, bounds_of, click_id, dictation_state,
    save_recent,
};

fn quiet(config: &mut Config) {
    config.dictation.sound_enabled = false;
}

fn mount<'a>(state: &Entity<AppState>, cx: &'a mut TestAppContext) -> &'a mut VisualTestContext {
    mount_view(state, cx).1
}

fn mount_view<'a>(
    state: &Entity<AppState>,
    cx: &'a mut TestAppContext,
) -> (Entity<DictationView>, &'a mut VisualTestContext) {
    cx.update(|cx| {
        crate::ui::theme::init(cx);
        cx.bind_keys(crate::menu::key_bindings(cx));
    });
    let view = cx.new(|cx| DictationView::new(state.clone(), cx));
    let (_, vcx) = cx.add_window_view({
        let view = view.clone();
        move |window, cx| Root::new(view, window, cx)
    });
    vcx.simulate_resize(size(px(1280.), px(800.)));
    vcx.run_until_parked();
    (view, vcx)
}

fn text(vcx: &mut VisualTestContext, id: &str) -> String {
    vcx.update(|window, cx| {
        let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
        tree.read(tree.find(id)).1.to_owned()
    })
}

fn has(vcx: &mut VisualTestContext, id: &str) -> bool {
    vcx.update(|window, cx| {
        !crate::ui::a11y_tree::draw_and_read(window, cx)
            .all(id)
            .is_empty()
    })
}

fn send(fakes: &DictationFakes, event: LinkEvent, vcx: &mut VisualTestContext) {
    fakes.link.session().0.unbounded_send(event).unwrap();
    vcx.run_until_parked();
}

fn data_dir(state: &Entity<AppState>, vcx: &mut VisualTestContext) -> std::path::PathBuf {
    state.read_with(vcx, |s, _| s.paths().data_dir.clone())
}

#[gpui::test]
fn permission_buttons_show_one_bottom_bar_only_after_a_click(cx: &mut TestAppContext) {
    use broscribe_platform::{
        HotkeyPermissions, PermissionState, overlay::DictationOverlayPlacement,
    };
    use gpui::{Modifiers, MouseButton, point};

    let dir = tempfile::tempdir().unwrap();
    let state = dictation_state(cx, dir.path(), quiet);
    let overlay = Rc::new(FakeOverlay {
        panel: true,
        ..Default::default()
    });
    let fakes = attach_dictation(&state, overlay.clone(), cx);
    *fakes.privacy.app.lock().unwrap() = Some(dir.path().join("My Copy.app"));
    *fakes.privacy.permissions.lock().unwrap() = HotkeyPermissions {
        input_monitoring: PermissionState::NotDetermined,
        accessibility: PermissionState::Denied,
    };
    let vcx = mount(&state, cx);
    let main = vcx.update(|window, _| window.window_handle());
    let bars = |cx: &mut TestAppContext| {
        cx.update(|cx| {
            cx.windows()
                .into_iter()
                .filter(|w| *w != main)
                .collect::<Vec<_>>()
        })
    };
    assert!(fakes.privacy.requests.lock().unwrap().is_empty());
    assert_eq!(
        text(vcx, "dictation-status-heading"),
        "Review dictation permissions"
    );
    assert!(!has(vcx, "dictation-permission-help"));
    assert!(bars(vcx).is_empty());

    // Both panels use the bottom of the display. Keep Cancel reachable.
    click_id(vcx, "dictation-try");
    send(&fakes, LinkEvent::Started(DictationId::generate()), vcx);
    let popup = fakes
        .controller
        .read_with(vcx, |ctl, _| ctl.popup_window().unwrap());
    click_id(vcx, "dictation-notice-open-0");
    click_id(vcx, "dictation-notice-open-1");
    assert_eq!(bars(vcx), [popup]);
    assert!(fakes.privacy.requests.lock().unwrap().is_empty());
    click_id(
        &mut VisualTestContext::from_window(popup, vcx),
        "dictation-popup-cancel",
    );
    assert!(bars(vcx).is_empty());

    click_id(vcx, "dictation-notice-open-0");
    assert_eq!(
        overlay.placement.get(),
        Some(DictationOverlayPlacement::Bottom)
    );
    let [first] = bars(vcx)[..] else {
        panic!("expected one permission bar")
    };
    assert!(
        text(
            &mut VisualTestContext::from_window(first, vcx),
            "dictation-permission-help"
        )
        .contains("Input Monitoring")
    );
    click_id(vcx, "dictation-notice-open-1");
    assert!(!has(vcx, "dictation-permission-help"));
    assert_eq!(
        *fakes.privacy.requests.lock().unwrap(),
        [SettingsPane::InputMonitoring, SettingsPane::Accessibility]
    );

    vcx.deactivate_window();
    vcx.executor().advance_clock(Duration::from_secs(5));
    vcx.run_until_parked();
    let [second] = bars(vcx)[..] else {
        panic!("expected one permission bar")
    };
    let bar = &mut VisualTestContext::from_window(second, vcx);
    assert!(text(bar, "dictation-permission-help").contains("Accessibility"));
    assert_eq!(text(bar, "dictation-permission-reveal"), "Show in Finder");
    let app = bar.debug_bounds("dictation-permission-app").unwrap();
    let start = point(app.left() + px(26.), app.center().y);
    bar.simulate_mouse_down(start, MouseButton::Left, Modifiers::none());
    bar.simulate_mouse_move(
        start + point(px(10.), px(0.)),
        MouseButton::Left,
        Modifiers::none(),
    );
    assert!(bar.update(|_, cx| cx.has_active_drag()));
    bar.simulate_mouse_up(start, MouseButton::Left, Modifiers::none());

    // A grant can arrive with System Settings still frontmost. The other
    // missing permission must not leave the bar open or prompt again.
    fakes.privacy.permissions.lock().unwrap().accessibility = PermissionState::Allowed;
    vcx.executor().advance_clock(Duration::from_secs(2));
    vcx.run_until_parked();
    assert!(bars(vcx).is_empty());
    assert_eq!(
        text(vcx, "dictation-notice-open-0"),
        "Open Input Monitoring"
    );
    assert_eq!(fakes.privacy.requests.lock().unwrap().len(), 2);
    fakes.privacy.permissions.lock().unwrap().input_monitoring = PermissionState::Allowed;
    fakes
        .controller
        .update(vcx, |ctl, cx| ctl.refresh_permissions(cx));
    vcx.run_until_parked();
    assert_eq!(
        text(vcx, "dictation-status-heading"),
        "Ready to dictate in any app"
    );
}

#[gpui::test]
fn the_tab_shows_readiness_with_the_hosts_shortcuts_or_says_they_are_off(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let state = dictation_state(cx, dir.path(), quiet);
    attach_dictation(&state, Rc::new(FakeOverlay::default()), cx);
    let vcx = mount(&state, cx);
    assert_eq!(
        text(vcx, "dictation-status-heading"),
        "Ready to dictate in any app"
    );
    assert_eq!(text(vcx, "dictation-shortcut-0"), "hold Fn");
    assert_eq!(text(vcx, "dictation-shortcut-1"), "or press ⌥ Space");
    assert!(!has(vcx, "dictation-shortcut-2"));
    assert_eq!(text(vcx, "dictation-recent-count"), "0 of up to 10");
    assert_eq!(
        text(vcx, "dictation-recent-empty"),
        "No saved dictations yet. Temporary dictations never appear here."
    );
    assert!(!has(vcx, "dictation-off-notice"));

    let dir_path = data_dir(&state, vcx);
    let mut config = Config::load(&dir_path).unwrap();
    config.dictation.hold_enabled = false;
    config.dictation.toggle_enabled = false;
    config.save(&dir_path).unwrap();
    state.update(vcx, |state, cx| state.set_config(config, cx));
    vcx.run_until_parked();
    assert_eq!(
        text(vcx, "dictation-status-heading"),
        "All dictation shortcuts are off"
    );
    assert_eq!(
        text(vcx, "dictation-off-notice"),
        "Tests are saved in Recent. To dictate without history, start a temporary dictation on the Dictation tab."
    );
}

#[gpui::test]
fn desktop_shortcuts_show_the_assignment_and_offer_stop_without_a_release(cx: &mut TestAppContext) {
    use broscribe_platform::HotkeyAction;
    let dir = tempfile::tempdir().unwrap();
    let state = dictation_state(cx, dir.path(), quiet);
    let fakes = attach_dictation(&state, Rc::new(FakeOverlay::default()), cx);
    *fakes.monitor.desktop_shortcuts.lock().unwrap() = Some(DesktopShortcuts::Pending);
    let vcx = mount(&state, cx);
    assert_eq!(
        text(vcx, "dictation-status-heading"),
        "Waiting for the desktop"
    );
    *fakes.monitor.desktop_shortcuts.lock().unwrap() = Some(DesktopShortcuts::Active(vec![(
        HotkeyKind::Hold,
        Some("Super+K".into()),
    )]));
    fakes.monitor.emit(HotkeyAction::RegistrationChanged);
    vcx.run_until_parked();
    assert_eq!(text(vcx, "dictation-shortcut-0"), "Hold to talk Super+K");
    assert_eq!(
        text(vcx, "dictation-shortcut-1"),
        "Press to start and stop Not assigned"
    );
    fakes.monitor.emit(HotkeyAction::HoldDown);
    vcx.run_until_parked();
    send(&fakes, LinkEvent::Started(DictationId::generate()), vcx);
    assert_eq!(text(vcx, "dictation-try"), "Stop");
    click_id(vcx, "dictation-try");
    fakes.monitor.emit(HotkeyAction::HoldUp);
    vcx.run_until_parked();
    assert_eq!(
        fakes.link.session().1,
        [LinkCommand::Finish {
            check_speech: false
        }]
    );
}

#[gpui::test]
fn try_it_tests_in_the_app_without_pasting_and_lists_the_result(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let state = dictation_state(cx, dir.path(), quiet);
    let fakes = attach_dictation(&state, Rc::new(FakeOverlay::default()), cx);
    let vcx = mount(&state, cx);
    click_id(vcx, "dictation-try");
    assert!(!fakes.link.starts.lock().unwrap()[0].verify_target);
    assert_eq!(
        fakes.link.starts.lock().unwrap()[0].target_app.as_deref(),
        Some(crate::dictation::TEST_TARGET)
    );
    send(&fakes, LinkEvent::Started(DictationId::generate()), vcx);
    assert_eq!(text(vcx, "dictation-try"), "Finish test");
    click_id(vcx, "dictation-try");
    assert_eq!(
        fakes.link.session().1,
        [LinkCommand::Finish {
            check_speech: false
        }]
    );
    let saved = save_recent(
        &data_dir(&state, vcx),
        "Synthetic test words.",
        Some(crate::dictation::TEST_TARGET),
        None,
    );
    send(
        &fakes,
        LinkEvent::Dictation(DictationEvent::Completed {
            speech_detected: false,
            dictation_id: saved.id.clone(),
            entry: Box::new(saved),
        }),
        vcx,
    );
    assert!(fakes.output.take_deliveries().is_empty());
    assert_eq!(
        text(vcx, "dictation-recent-text-0"),
        "Synthetic test words."
    );
    assert_eq!(text(vcx, "dictation-recent-count"), "1 of up to 10");
}

fn temporary_result(dictation_id: DictationId, interrupted: bool) -> LinkEvent {
    LinkEvent::Dictation(DictationEvent::TemporaryResult {
        dictation_id,
        result: Box::new(broscribe_ipc::dictation::DictationText {
            asr_model: None,
            text: "Synthetic words.".into(),
            original_text: Some("Palavras sintéticas.".into()),
            source_language: Some("pt".into()),
            target_language: Some("en".into()),
            ai_rewritten: false,
        }),
        rewrite_review: None,
        incomplete_reason: interrupted.then(|| "meeting_started".into()),
    })
}

#[gpui::test]
fn temporary_text_stays_out_of_recent_and_requires_explicit_copy(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let state = dictation_state(cx, dir.path(), |config| {
        quiet(config);
        config.dictation.hold_enabled = false;
        config.dictation.toggle_enabled = false;
        config.dictation.ai_enabled = false;
    });
    let data = state.read_with(cx, |s, _| s.paths().data_dir.clone());
    save_recent(&data, "Earlier note.", None, None);
    let fakes = attach_dictation(&state, Rc::new(FakeOverlay::default()), cx);
    let vcx = mount(&state, cx);
    let clipboard = |vcx: &mut VisualTestContext| {
        vcx.update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text()))
    };
    vcx.update(|_, cx| cx.write_to_clipboard(gpui::ClipboardItem::new_string("Before".into())));
    click_id(vcx, "dictation-temporary-start");
    assert!(
        fakes
            .link
            .temporary
            .load(std::sync::atomic::Ordering::Relaxed)
    );
    assert!(fakes.link.starts.lock().unwrap()[0].target_app.is_none());
    assert!(!fakes.link.starts.lock().unwrap()[0].verify_target);
    let id = DictationId::generate();
    send(&fakes, LinkEvent::Started(id.clone()), vcx);
    click_id(vcx, "dictation-temporary-start");
    assert_eq!(
        fakes.link.session().1,
        [LinkCommand::Finish {
            check_speech: false
        }]
    );
    send(&fakes, temporary_result(id, false), vcx);
    vcx.executor().advance_clock(Duration::from_secs(2));
    vcx.run_until_parked();
    assert_eq!(text(vcx, "dictation-temporary-text"), "Synthetic words.");
    assert_eq!(text(vcx, "dictation-recent-text-0"), "Earlier note.");
    assert_eq!(clipboard(vcx).as_deref(), Some("Before"));
    assert!(fakes.output.take_deliveries().is_empty());
    click_id(vcx, "dictation-temporary-copy");
    assert_eq!(clipboard(vcx).as_deref(), Some("Synthetic words."));
    click_id(vcx, "dictation-temporary-copy-original");
    assert_eq!(clipboard(vcx).as_deref(), Some("Palavras sintéticas."));
    click_id(vcx, "dictation-temporary-discard");
    assert!(!has(vcx, "dictation-temporary-text"));
    assert!(has(vcx, "dictation-temporary-start"));
}

#[gpui::test]
fn temporary_translation_without_an_editor_stays_local_and_is_not_a_password_warning(
    cx: &mut TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let state = dictation_state(cx, dir.path(), |config| {
        quiet(config);
        config.dictation.translate =
            broscribe_core::dictation_config::DictationTranslateMode::Language("fr".into());
    });
    let fakes = attach_dictation(&state, Rc::new(FakeOverlay::default()), cx);
    let vcx = mount(&state, cx);
    click_id(vcx, "dictation-temporary-start");
    let start = fakes.link.starts.lock().unwrap()[0].clone();
    assert_eq!(start.translate_to.as_deref(), Some("fr"));
    assert!(!start.verify_target && start.target_app.is_none());
    let id = DictationId::generate();
    send(&fakes, LinkEvent::Started(id.clone()), vcx);
    click_id(vcx, "dictation-temporary-start");
    send(
        &fakes,
        LinkEvent::Dictation(DictationEvent::TemporaryResult {
            dictation_id: id,
            result: Box::new(broscribe_ipc::dictation::DictationText {
                asr_model: None,
                text: "Synthetic words.".into(),
                original_text: Some("Synthetic words.".into()),
                source_language: Some("en".into()),
                target_language: None,
                ai_rewritten: false,
            }),
            rewrite_review: None,
            incomplete_reason: Some(broscribe_core::dictation::DICTATION_TARGET_BLOCKED.into()),
        }),
        vcx,
    );
    assert_eq!(
        fakes
            .controller
            .read_with(vcx, |ctl, _| ctl.session().unwrap().phase),
        Phase::Done(crate::dictation::Done::Temporary)
    );
    assert!(text(vcx, "dictation-temporary-status").contains("no destination field"));
    assert_eq!(text(vcx, "dictation-temporary-text"), "Synthetic words.");
    assert!(fakes.output.take_deliveries().is_empty());
    assert!(vcx.update(|_, cx| cx.read_from_clipboard().is_none()));
    assert!(
        DictationStore::new(&data_dir(&state, vcx))
            .list()
            .unwrap()
            .is_empty()
    );
}

#[gpui::test]
fn temporary_recovery_stays_with_its_session_and_library(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let state = dictation_state(cx, dir.path(), quiet);
    let fakes = attach_dictation(&state, Rc::new(FakeOverlay::default()), cx);
    let vcx = mount(&state, cx);
    click_id(vcx, "dictation-temporary-start");
    let old = DictationId::generate();
    send(&fakes, LinkEvent::Started(old.clone()), vcx);
    click_id(vcx, "dictation-temporary-cancel");
    let (sender, commands) = fakes.link.session();
    assert_eq!(commands, [LinkCommand::Cancel]);
    click_id(vcx, "dictation-temporary-start");
    let current = DictationId::generate();
    send(&fakes, LinkEvent::Started(current.clone()), vcx);
    sender.unbounded_send(temporary_result(old, false)).unwrap();
    vcx.run_until_parked();
    assert!(!has(vcx, "dictation-temporary-text"));
    send(&fakes, temporary_result(current, true), vcx);
    assert!(text(vcx, "dictation-temporary-status").contains("recovered"));
    assert!(has(vcx, "dictation-temporary-copy"));
    assert!(fakes.output.take_deliveries().is_empty());
    state.update(vcx, |state, cx| {
        let mut config = state.config().clone();
        config.library = Some(dir.path().join("another"));
        state.set_config(config, cx);
    });
    vcx.run_until_parked();
    assert!(!has(vcx, "dictation-temporary-text"));
}

#[gpui::test]
fn closing_the_owning_window_cancels_temporary_capture(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let state = dictation_state(cx, dir.path(), quiet);
    let fakes = attach_dictation(&state, Rc::new(FakeOverlay::default()), cx);
    let vcx = mount(&state, cx);
    click_id(vcx, "dictation-temporary-start");
    send(&fakes, LinkEvent::Started(DictationId::generate()), vcx);
    vcx.update(crate::ui::windows::close_window_checked);
    cx.run_until_parked();
    assert_eq!(fakes.link.session().1, [LinkCommand::Cancel]);
    assert!(!fakes.controller.read_with(cx, |ctl, _| ctl.is_active()));
}

fn retry_fixture(
    dir: &std::path::Path,
    cx: &mut TestAppContext,
) -> (Entity<AppState>, DictationStore, DictationEntry) {
    use crate::test_support::{app_init_fake, recent_entry, test_paths};
    use broscribe_core::dictation::DictationStage;
    let paths = test_paths(dir);
    let mut config = Config::default();
    config
        .setup
        .completed_steps
        .push(crate::views::setup::ASSISTANT_DONE.into());
    quiet(&mut config);
    config.providers.insert(
        "openai-http".into(),
        broscribe_core::config::ProviderConfig {
            enabled: true,
            consented_at: Some(broscribe_core::schema::now()),
            base_url: Some("http://127.0.0.1:9/v1".into()),
            model: Some("synthetic".into()),
            ..Default::default()
        },
    );
    config.save(&paths.data_dir).unwrap();
    let store = DictationStore::new(&paths.data_dir);
    save_recent(&paths.data_dir, "Older note.", None, None);
    let mut entry = recent_entry("A short note.", Some(INTERNAL_TARGET), None);
    entry.stage = Some(DictationStage::AwaitingTranslation {
        target_language: "fr-CA".into(),
        rewrite_after: true,
    });
    entry.original_text = Some(entry.text.clone());
    entry.outcome = DictationDeliveryRecord::SavedOnly {
        reason: Some("Interrupted".into()),
    };
    let entry = store
        .append(entry, None, chrono::Local::now().fixed_offset())
        .unwrap();
    let data = paths.data_dir.clone();
    let reader = DictationStore::new(&data);
    let id = entry.id.clone();
    let library = broscribe_core::Library::open(dir.join("lib")).unwrap();
    let init = app_init_fake(paths, config, library, move |req, _| {
        let plan = broscribe_pipeline::dictation::retry_plan(&data, &id)
            .map_err(|e| crate::jobs::CliError::answered(e.code(), e.to_string()))?;
        if req.words() == ["dictate", "recents", "retry", id.as_str(), "--plan"] {
            assert!(req.stdin.is_none());
            return Ok(serde_json::to_value(plan).unwrap());
        }
        assert_eq!(
            req.words(),
            [
                "dictate",
                "recents",
                "retry",
                id.as_str(),
                "--expect-revision",
                "--plan-stdin",
            ]
        );
        let input = reader.retry_input(&id).unwrap();
        assert_eq!(plan.revision, reader.retry_revision(&input).unwrap());
        let mut line = serde_json::to_vec(&plan).unwrap();
        line.push(b'\n');
        assert_eq!(req.stdin.unwrap(), line);
        let text = if input.stage == Some(DictationStage::AwaitingRewrite) {
            "Une note concise."
        } else {
            "Une courte note."
        };
        Ok(serde_json::to_value(reader.preview_retry(&input, text).unwrap()).unwrap())
    });
    let state = cx.new(|cx| AppState::new(init, cx));
    attach_dictation(&state, Rc::new(FakeOverlay::default()), cx);
    state.update(cx, |s, cx| s.navigate(Route::Dictation, cx));
    (state, store, entry)
}

fn retry_preview(vcx: &mut VisualTestContext) {
    click_id(vcx, "dictation-retry-0");
    assert!(text(vcx, "dictation-retry-recipients-0").contains("127.0.0.1:9"));
    assert!(!has(vcx, "dictation-retry-after-0"));
    click_id(vcx, "dictation-retry-confirm-0");
}

#[gpui::test]
fn retry_reports_a_step_completed_elsewhere_before_planning(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (state, store, mut input) = retry_fixture(dir.path(), cx);
    let vcx = mount(&state, cx);
    for after in ["Translated.", "Rewritten."] {
        let preview = store.preview_retry(&input, after).unwrap();
        input = store.apply_retry(&input.id, &preview).unwrap();
    }
    assert!(!input.can_retry_text());
    click_id(vcx, "dictation-retry-0");
    assert!(text(vcx, "dictation-retry-issue").contains("changed"));
    assert_eq!(text(vcx, "dictation-recent-text-0"), "Rewritten.");
    assert!(!has(vcx, "dictation-retry-confirm-0"));
}

#[gpui::test]
fn retry_can_be_cancelled_before_sending_or_when_the_row_is_removed(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (state, store, input) = retry_fixture(dir.path(), cx);
    let vcx = mount(&state, cx);
    click_id(vcx, "dictation-retry-0");
    assert!(text(vcx, "dictation-retry-step-0").contains("fr-CA"));
    assert!(has(vcx, "dictation-retry-confirm-0"));
    click_id(vcx, "dictation-retry-cancel-0");
    assert_eq!(store.get(&input.id).unwrap().as_ref(), Some(&input));
    assert!(!has(vcx, "dictation-retry-confirm-0"));
    retry_preview(vcx);
    assert!(has(vcx, "dictation-retry-apply-0"));
    click_id(vcx, "dictation-recent-remove-0");
    assert!(!has(vcx, "dictation-retry-apply-0"));
    assert_eq!(text(vcx, "dictation-recent-text-0"), "Older note.");
    assert!(store.get(&input.id).unwrap().is_none());
    assert!(vcx.update(|_, cx| cx.read_from_clipboard().is_none()));
}

#[gpui::test]
fn a_press_on_one_revision_cannot_act_on_a_replacement(cx: &mut TestAppContext) {
    use gpui::{Modifiers, MouseButton};
    let dir = tempfile::tempdir().unwrap();
    let (state, store, mut entry) = retry_fixture(dir.path(), cx);
    let controller = state.read_with(cx, |s, _| s.dictation().unwrap().clone());
    let vcx = mount(&state, cx);
    for (button, replacement) in [
        ("dictation-retry-0", "A new note."),
        ("dictation-recent-copy-0", "Copy this."),
        ("dictation-recent-remove-0", "Keep this."),
    ] {
        let press = bounds_of(vcx, button).unwrap().center();
        vcx.simulate_mouse_down(press, MouseButton::Left, Modifiers::none());
        store.remove(&entry.id).unwrap();
        entry.text = replacement.into();
        entry.original_text = Some(entry.text.clone());
        store
            .append(entry.clone(), None, chrono::Local::now().fixed_offset())
            .unwrap();
        controller.update(vcx, |ctl, cx| ctl.refresh_recents(cx));
        vcx.run_until_parked();
        assert_eq!(text(vcx, "dictation-recent-text-0"), replacement);
        assert_eq!(bounds_of(vcx, button).unwrap().center(), press);
        vcx.simulate_mouse_up(press, MouseButton::Left, Modifiers::none());
        vcx.run_until_parked();
        assert!(has(vcx, "dictation-retry-0"));
        assert!(vcx.update(|_, cx| cx.read_from_clipboard().is_none()));
        assert!(store.get(&entry.id).unwrap().is_some());
    }
}

#[gpui::test]
fn held_rewrite_can_be_compared_and_saved_without_sending_or_pasting(cx: &mut TestAppContext) {
    use broscribe_core::dictation::{DictationStage, RewriteReview, RewriteWarning};
    let dir = tempfile::tempdir().unwrap();
    let state = dictation_state(cx, dir.path(), quiet);
    let data = state.read_with(cx, |s, _| s.paths().data_dir.clone());
    let store = DictationStore::new(&data);
    let mut entry = crate::test_support::recent_entry("Only 15.", None, None);
    entry.stage = Some(DictationStage::AwaitingRewrite);
    entry.original_text = Some(entry.text.clone());
    entry.outcome = DictationDeliveryRecord::SavedOnly {
        reason: Some("review_rewrite".into()),
    };
    entry.rewrite_review = Some(RewriteReview {
        warning: RewriteWarning::Numbers,
        suggestion: "Only 50.".into(),
    });
    let entry = store
        .append(entry, None, chrono::Local::now().fixed_offset())
        .unwrap();
    let fakes = attach_dictation(&state, Rc::new(FakeOverlay::default()), cx);
    let vcx = mount(&state, cx);
    assert_eq!(text(vcx, "dictation-retry-0"), "Review rewrite");
    assert!(text(vcx, "dictation-retry-send-0").contains("number"));
    click_id(vcx, "dictation-retry-0");
    assert_eq!(text(vcx, "dictation-recent-text-0"), "Only 15.");
    assert_eq!(text(vcx, "dictation-retry-after-0"), "Only 50.");
    assert!(!has(vcx, "dictation-retry-confirm-0"));
    click_id(vcx, "dictation-retry-cancel-0");
    assert_eq!(store.get(&entry.id).unwrap().as_ref(), Some(&entry));
    click_id(vcx, "dictation-retry-0");
    click_id(vcx, "dictation-retry-apply-0");
    assert_eq!(text(vcx, "dictation-recent-text-0"), "Only 50.");
    click_id(vcx, "dictation-recent-toggle-original-0");
    assert_eq!(text(vcx, "dictation-recent-original-0"), "Only 15.");
    assert!(!has(vcx, "dictation-retry-0"));
    assert!(vcx.update(|_, cx| cx.read_from_clipboard().is_none()));
    assert!(fakes.output.take_deliveries().is_empty());
}

#[gpui::test]
fn recent_retries_review_each_step_before_replacing_saved_text(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (state, store, input) = retry_fixture(dir.path(), cx);
    let vcx = mount(&state, cx);
    assert!(!has(vcx, "dictation-retry-1"));
    retry_preview(vcx);
    assert_eq!(text(vcx, "dictation-recent-text-0"), input.text);
    assert_eq!(text(vcx, "dictation-retry-after-0"), "Une courte note.");
    assert_eq!(store.get(&input.id).unwrap().as_ref(), Some(&input));
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    assert!(!has(vcx, "dictation-retry-after-0"));
    assert!(text(vcx, "dictation-retry-0").contains("fr-CA"));
    assert_eq!(store.get(&input.id).unwrap().as_ref(), Some(&input));
    retry_preview(vcx);
    click_id(vcx, "dictation-retry-apply-0");
    assert_eq!(text(vcx, "dictation-recent-text-0"), "Une courte note.");
    assert_eq!(text(vcx, "dictation-retry-0"), "Retry rewrite");
    assert!(!has(vcx, "dictation-retry-apply-0"));
    retry_preview(vcx);
    assert_eq!(text(vcx, "dictation-retry-after-0"), "Une note concise.");
    click_id(vcx, "dictation-retry-apply-0");
    assert_eq!(text(vcx, "dictation-recent-text-0"), "Une note concise.");
    assert_eq!(text(vcx, "dictation-recent-app-0"), "BroScribe");
    assert_eq!(text(vcx, "dictation-recent-original-0"), input.text);
    assert!(!has(vcx, "dictation-retry-0"));
    assert!(vcx.update(|_, cx| cx.read_from_clipboard().is_none()));
}

#[gpui::test]
fn leaving_dictation_drops_the_review_but_keeps_the_saved_input(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (state, store, input) = retry_fixture(dir.path(), cx);
    let vcx = mount(&state, cx);
    vcx.update(|_, cx| crate::i18n::apply_locale(Locale::FrFr, cx));
    vcx.simulate_resize(size(px(880.), px(900.)));
    vcx.run_until_parked();
    retry_preview(vcx);
    let page = vcx.debug_bounds("dictation-page").unwrap();
    for id in ["dictation-retry-apply-0", "dictation-retry-cancel-0"] {
        let bounds = bounds_of(vcx, id).unwrap_or_else(|| panic!("{id} not painted"));
        assert!(bounds.right() <= page.right() && bounds.left() >= page.left());
    }
    state.update(vcx, |s, cx| s.navigate(Route::Today, cx));
    vcx.run_until_parked();
    state.update(vcx, |s, cx| s.navigate(Route::Dictation, cx));
    vcx.run_until_parked();
    assert!(!has(vcx, "dictation-retry-after-0"));
    assert!(has(vcx, "dictation-retry-0"));
    assert_eq!(store.get(&input.id).unwrap().as_ref(), Some(&input));
}

#[gpui::test]
fn a_review_cannot_recreate_a_removed_dictation(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (state, store, input) = retry_fixture(dir.path(), cx);
    let vcx = mount(&state, cx);
    retry_preview(vcx);
    assert!(store.remove(&input.id).unwrap());
    // Leave after confirming but before the background save can report failure.
    let position = bounds_of(vcx, "dictation-retry-apply-0").unwrap().center();
    vcx.simulate_mouse_down(position, gpui::MouseButton::Left, gpui::Modifiers::none());
    vcx.update(|window, cx| {
        window.dispatch_event(
            gpui::PlatformInput::MouseUp(gpui::MouseUpEvent {
                position,
                button: gpui::MouseButton::Left,
                click_count: 1,
                modifiers: Default::default(),
            }),
            cx,
        );
        state.update(cx, |s, cx| s.navigate(Route::Today, cx));
    });
    vcx.run_until_parked();
    state.update(vcx, |s, cx| s.navigate(Route::Dictation, cx));
    vcx.run_until_parked();
    assert!(!has(vcx, "dictation-retry-after-0"));
    assert_eq!(text(vcx, "dictation-recent-text-0"), "Older note.");
    assert!(store.get(&input.id).unwrap().is_none());
    assert!(text(vcx, "dictation-retry-issue").contains("changed"));
    click_id(vcx, "dictation-retry-dismiss");
    assert!(!has(vcx, "dictation-retry-issue"));
}

#[gpui::test]
fn retry_requires_a_known_complete_step_and_never_invents_a_missing_original(
    cx: &mut TestAppContext,
) {
    use broscribe_core::dictation::DictationStage;
    let dir = tempfile::tempdir().unwrap();
    let state = dictation_state(cx, dir.path(), quiet);
    let data = state.read_with(cx, |s, _| s.paths().data_dir.clone());
    let store = DictationStore::new(&data);
    for stage in [
        None,
        Some(DictationStage::Preview),
        Some(DictationStage::Finished),
        Some(DictationStage::AwaitingRewrite),
    ] {
        let mut entry = crate::test_support::recent_entry("Sample", None, None);
        if matches!(stage, Some(DictationStage::AwaitingRewrite)) {
            entry.target_language = Some("fr".into());
        }
        entry.stage = stage;
        entry.outcome = DictationDeliveryRecord::SavedOnly {
            reason: Some("Interrupted".into()),
        };
        store
            .append(entry, None, broscribe_core::schema::now())
            .unwrap();
    }
    attach_dictation(&state, Rc::new(FakeOverlay::default()), cx);
    let vcx = mount(&state, cx);
    vcx.simulate_resize(size(px(1280.), px(1400.)));
    vcx.run_until_parked();
    assert!(has(vcx, "dictation-retry-0"));
    assert!(text(vcx, "dictation-recovery-note-0").contains("original"));
    assert!(has(vcx, "dictation-recovery-note-2"));
    assert!(has(vcx, "dictation-recovery-note-3"));
    assert!(!has(vcx, "dictation-recent-copy-original-0"));
    for row in 1..4 {
        assert!(!has(vcx, &format!("dictation-retry-{row}")));
    }
}

#[gpui::test]
fn glossary_preview_cancels_then_approves_only_a_selected_line_and_undoes_it(
    cx: &mut TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let state = dictation_state(cx, dir.path(), quiet);
    attach_dictation(&state, Rc::new(FakeOverlay::default()), cx);
    let store = state.read_with(cx, |s, _| DictationStore::new(&s.paths().data_dir));
    let path = dir.path().join("glossary.tsv");
    std::fs::write(
        &path,
        "preferred\tvariant\nTestTerm\ttest term\nOther\tother\nOther\tother",
    )
    .unwrap();
    let vcx = mount(&state, cx);
    vcx.simulate_resize(size(px(1280.), px(1400.)));
    vcx.run_until_parked();
    click_id(vcx, "dictation-spellings");
    for cancel in [true, false] {
        click_id(vcx, "glossary-choose");
        let chosen = path.clone();
        vcx.simulate_path_prompt_response(move |_| Some(vec![chosen]));
        vcx.run_until_parked();
        assert!(text(vcx, "glossary-approve").contains("(0)"));
        assert!(has(vcx, "glossary-skip-4"));
        assert!(!has(vcx, "glossary-line-4"));
        click_id(vcx, "glossary-line-2");
        assert!(text(vcx, "glossary-approve").contains("(1)"));
        assert!(store.spellings().unwrap().is_empty());
        if cancel {
            click_id(vcx, "glossary-cancel");
            assert!(store.spellings().unwrap().is_empty());
        } else {
            click_id(vcx, "glossary-approve");
        }
    }
    assert_eq!(
        store.plain_text("test term other", None, false),
        "TestTerm other"
    );
    std::fs::write(&path, "preferred,variant\nwrong,file").unwrap();
    click_id(vcx, "glossary-choose");
    vcx.simulate_path_prompt_response(move |_| Some(vec![path]));
    vcx.run_until_parked();
    assert!(has(vcx, "dictation-spellings-status"));
    assert!(has(vcx, "dictation-spelling-remove-0"));
    click_id(vcx, "glossary-undo-0");
    assert!(store.spellings().unwrap().is_empty());
}

#[gpui::test]
fn local_spellings_are_private_until_opened_and_can_be_removed(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let state = dictation_state(cx, dir.path(), quiet);
    attach_dictation(&state, Rc::new(FakeOverlay::default()), cx);
    let store = state.read_with(cx, |s, _| DictationStore::new(&s.paths().data_dir));
    store
        .set_spelling(
            &broscribe_core::dictation::Spelling {
                heard: "synthetic phrase".into(),
                written: "SyntheticPhrase".into(),
            },
            true,
        )
        .unwrap();
    let vcx = mount(&state, cx);
    assert!(!has(vcx, "dictation-spelling-remove-0"));
    click_id(vcx, "dictation-spellings");
    assert!(text(vcx, "dictation-spelling-remove-0").contains("SyntheticPhrase"));
    click_id(vcx, "dictation-spelling-remove-0");
    assert!(store.spellings().unwrap().is_empty());
    assert!(has(vcx, "dictation-spellings-status"));
}

#[gpui::test]
fn recent_rows_copy_copy_the_original_and_remove(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let state = dictation_state(cx, dir.path(), quiet);
    let data = state.read_with(cx, |s, _| s.paths().data_dir.clone());
    save_recent(&data, "Synthetic plain note.", Some("Example Notes"), None);
    save_recent(
        &data,
        "Synthetic translated note.",
        Some("Example Chat"),
        Some(("Nota sintética traduzida.", "pt", "en")),
    );
    attach_dictation(&state, Rc::new(FakeOverlay::default()), cx);
    let (view, vcx) = mount_view(&state, cx);
    assert_eq!(
        text(vcx, "dictation-recent-text-0"),
        "Synthetic translated note."
    );
    assert_eq!(
        text(vcx, "dictation-recent-original-0"),
        "Nota sintética traduzida."
    );
    assert_eq!(
        text(vcx, "dictation-recent-target-0"),
        "Translated into English"
    );
    assert!(!has(vcx, "dictation-recent-original-1"));

    click_id(vcx, "dictation-recent-copy-0");
    let clipboard = vcx.update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text()));
    assert_eq!(clipboard.as_deref(), Some("Synthetic translated note."));
    assert_eq!(text(vcx, "dictation-recent-copy-0"), "Copied");
    click_id(vcx, "dictation-recent-copy-original-0");
    let clipboard = vcx.update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text()));
    assert_eq!(clipboard.as_deref(), Some("Nota sintética traduzida."));
    assert_eq!(text(vcx, "dictation-recent-copy-original-0"), "Copied");
    vcx.executor().advance_clock(Duration::from_secs(2));
    vcx.run_until_parked();
    assert_eq!(
        text(vcx, "dictation-recent-copy-original-0"),
        "Copy original"
    );

    click_id(vcx, "dictation-recent-remove-1");
    assert!(vcx.update(|window, cx| view.read(cx).focus.is_focused(window)));
    assert_eq!(DictationStore::new(&data).list().unwrap().len(), 1);
    click_id(vcx, "dictation-recent-remove-0");
    assert!(DictationStore::new(&data).list().unwrap().is_empty());
    assert!(has(vcx, "dictation-recent-empty"));
}

#[gpui::test]
fn original_is_available_without_translation_and_follows_the_entry(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let state = dictation_state(cx, dir.path(), quiet);
    let data = state.read_with(cx, |s, _| s.paths().data_dir.clone());
    let store = DictationStore::new(&data);
    let plain = save_recent(&data, "Unchanged.", None, None);
    for (text, original, ai_rewritten) in [
        ("Unchanged.", "Unchanged.", true),
        ("A short note.", "A short, um, note.", false),
        ("Please call.", "please call", true),
    ] {
        let entry = DictationEntry {
            id: DictationId::generate(),
            text: text.into(),
            original_text: Some(original.into()),
            ai_rewritten,
            ..plain.clone()
        };
        store.append(entry, None, plain.created_at).unwrap();
    }
    attach_dictation(&state, Rc::new(FakeOverlay::default()), cx);
    let vcx = mount(&state, cx);
    assert!(!has(vcx, "dictation-recent-copy-original-2"));
    assert!(!has(vcx, "dictation-recent-original-0"));
    // Buttons need the complete key press, including the release.
    let activate = |vcx: &mut VisualTestContext, label: &str| {
        assert!(kit::tab_to(vcx, label));
        let keystroke = gpui::Keystroke::parse("enter").unwrap();
        vcx.simulate_event(gpui::KeyDownEvent {
            keystroke: keystroke.clone(),
            is_held: false,
            prefer_character_input: false,
        });
        vcx.simulate_event(gpui::KeyUpEvent { keystroke });
        vcx.run_until_parked();
    };
    activate(vcx, "Show original");
    assert_eq!(text(vcx, "dictation-recent-original-0"), "please call");
    assert!(!has(vcx, "dictation-recent-target-0"));
    activate(vcx, "Copy original");
    let copied = vcx.update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text()));
    assert_eq!(copied.as_deref(), Some("please call"));
    click_id(vcx, "dictation-recent-remove-0");
    assert!(!has(vcx, "dictation-recent-original-0"));
    click_id(vcx, "dictation-recent-toggle-original-0");
    assert_eq!(
        text(vcx, "dictation-recent-original-0"),
        "A short, um, note."
    );
    click_id(vcx, "dictation-recent-toggle-original-0");
    assert!(!has(vcx, "dictation-recent-original-0"));
}

#[gpui::test]
fn a_saved_permission_fallback_offers_settings_only_on_request(cx: &mut TestAppContext) {
    use broscribe_platform::PermissionState;
    let dir = tempfile::tempdir().unwrap();
    let state = dictation_state(cx, dir.path(), quiet);
    let data = state.read_with(cx, |s, _| s.paths().data_dir.clone());
    for reason in [None, Some("unrecognized"), Some("permission_missing")] {
        let entry = save_recent(&data, "Synthetic note.", None, None);
        DictationStore::new(&data)
            .record_delivery(
                &entry.id,
                DictationDeliveryRecord::Copied {
                    reason: reason.map(str::to_owned),
                },
            )
            .unwrap();
    }
    let fakes = attach_dictation(&state, Rc::new(FakeOverlay::default()), cx);
    fakes.privacy.permissions.lock().unwrap().accessibility = PermissionState::Denied;
    let vcx = mount(&state, cx);
    assert_eq!(
        text(vcx, "dictation-recent-outcome-0"),
        "Copied · Paste needs permission"
    );
    for index in [1, 2] {
        assert_eq!(
            text(vcx, &format!("dictation-recent-outcome-{index}")),
            "Copied"
        );
        assert!(!has(vcx, &format!("dictation-recent-permission-{index}")));
    }
    assert!(fakes.privacy.requests.lock().unwrap().is_empty());
    click_id(vcx, "dictation-recent-permission-0");
    assert_eq!(
        *fakes.privacy.requests.lock().unwrap(),
        [SettingsPane::Accessibility]
    );
    fakes.privacy.permissions.lock().unwrap().accessibility = PermissionState::Allowed;
    fakes
        .controller
        .update(vcx, |ctl, cx| ctl.refresh_permissions(cx));
    vcx.run_until_parked();
    assert!(!has(vcx, "dictation-recent-permission-0"));
    assert!(has(vcx, "dictation-recent-outcome-0"));
}

/// Scroll-region coverage for the tab, and French at 880 px: every action
/// stays inside the page.
#[gpui::test]
fn dictation_tab_reveals_its_controls_and_fits_french_at_880(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let state = dictation_state(cx, dir.path(), |c| {
        quiet(c);
        c.dictation.ai_enabled = true;
    });
    let data = state.read_with(cx, |s, _| s.paths().data_dir.clone());
    for n in 0..6 {
        save_recent(
            &data,
            &format!("Synthetic dictation number {n} with enough words to wrap."),
            Some("Example Chat"),
            Some(("Texto sintético de origem.", "pt", "fr")),
        );
    }
    attach_dictation(&state, Rc::new(FakeOverlay::default()), cx);
    let vcx = mount(&state, cx);
    vcx.simulate_resize(size(px(760.), px(560.)));
    vcx.run_until_parked();
    crate::ui::kit::assert_tab_region(
        vcx,
        "Dictation",
        "dictation-page",
        &[
            "Try it",
            "Configure dictation",
            "Start temporary dictation",
            "Change limit",
            "Copy original",
        ],
    );

    vcx.update(|_, cx| crate::i18n::apply_locale(Locale::FrFr, cx));
    vcx.simulate_resize(size(px(880.), px(720.)));
    vcx.run_until_parked();
    let page = vcx.debug_bounds("dictation-page").unwrap();
    for id in [
        "dictation-try",
        "dictation-configure",
        "dictation-temporary-start",
        "dictation-change-limit",
        "dictation-recent-copy-original-0",
        "dictation-recent-copy-0",
        "dictation-recent-remove-0",
    ] {
        let bounds = bounds_of(vcx, id).unwrap_or_else(|| panic!("{id} not painted"));
        assert!(
            bounds.right() <= page.right() && bounds.left() >= page.left(),
            "{id} leaves the page in French at 880 px"
        );
    }
    let keys = vcx.debug_bounds("dictation-shortcuts").unwrap();
    assert!(
        keys.right() <= page.right(),
        "the shortcut line wraps inside the page"
    );
    assert_eq!(text(vcx, "dictation-shortcut-2"), "avec l’IA ⌥ ⇧ Space");
    assert_eq!(text(vcx, "dictation-try"), "Essayer");
    vcx.update(|_, cx| crate::i18n::apply_locale(Locale::EnUs, cx));
}

fn popup<'a>(
    fakes: &DictationFakes,
    notch: bool,
    cx: &'a mut TestAppContext,
) -> (Entity<DictationPopup>, &'a mut VisualTestContext) {
    let controller = fakes.controller.clone();
    let mut popup = None;
    let (_, vcx) = cx.add_window_view(|window, cx| {
        let view = cx.new(|cx| DictationPopup::new(controller, notch, window, cx));
        popup = Some(view.clone());
        Root::new(view, window, cx)
    });
    vcx.simulate_resize(size(px(400.), px(400.)));
    vcx.run_until_parked();
    (popup.unwrap(), vcx)
}

#[gpui::test]
fn popup_says_each_state_and_keeps_the_notch_black_in_both_themes(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let state = dictation_state(cx, dir.path(), quiet);
    let fakes = attach_dictation(&state, Rc::new(FakeOverlay::default()), cx);
    cx.update(crate::ui::theme::init);
    let notch_ground = |cx: &mut TestAppContext, mode| {
        cx.update(|cx| {
            Theme::change(mode, None, cx);
            (
                Palette::new(true, cx).ground,
                Palette::new(false, cx).ground,
                crate::ui::brand::brand(cx).visor,
            )
        })
    };
    let (notch_light, pill_light, visor_light) = notch_ground(cx, ThemeMode::Light);
    let (notch_dark, pill_dark, visor_dark) = notch_ground(cx, ThemeMode::Dark);
    assert_eq!(notch_light, gpui::rgb(0x000000).into());
    assert_eq!(notch_light, notch_dark);
    assert_eq!((pill_light, pill_dark), (visor_light, visor_dark));
    assert_ne!(pill_light, pill_dark);
    cx.update(|cx| Theme::change(ThemeMode::Light, None, cx));

    fakes.controller.update(cx, |ctl, cx| ctl.try_it(cx));
    cx.run_until_parked();
    let (_, vcx) = popup(&fakes, false, cx);
    assert!(!has(vcx, "dictation-popup-translate"));
    assert_eq!(text(vcx, "dictation-popup-bar"), "Getting the mic ready…");
    let id = DictationId::generate();
    send(&fakes, LinkEvent::Started(id.clone()), vcx);
    assert_eq!(text(vcx, "dictation-popup-bar"), "Getting the mic ready…");
    send(
        &fakes,
        LinkEvent::Dictation(DictationEvent::Level {
            dictation_id: id,
            level: 0.,
            input: Some(broscribe_ipc::dictation::DictationInput {
                first_signal_age_ms: Some(0),
                mic_fallback: true,
                channel_fallback: false,
            }),
        }),
        vcx,
    );
    assert_eq!(text(vcx, "dictation-popup-bar"), "Speak now · default mic");
    send(
        &fakes,
        LinkEvent::Dictation(DictationEvent::Processing {
            dictation_id: DictationId::generate(),
        }),
        vcx,
    );
    assert_eq!(text(vcx, "dictation-popup-bar"), "Writing…");
    assert!(!has(vcx, "dictation-popup-translate"));
    send(
        &fakes,
        LinkEvent::Dictation(DictationEvent::Cancelled {
            dictation_id: DictationId::generate(),
        }),
        vcx,
    );
    assert_eq!(text(vcx, "dictation-popup-bar"), "No text from dictation");
}

#[gpui::test]
fn literal_toggle_popup_shows_its_mode_instead_of_a_language_picker(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let state = dictation_state(cx, dir.path(), |c| {
        quiet(c);
        c.dictation.toggle_literal = true;
    });
    let fakes = attach_dictation(&state, Rc::new(FakeOverlay::default()), cx);
    cx.update(crate::ui::theme::init);
    fakes.monitor.emit(broscribe_platform::HotkeyAction::Toggle);
    cx.run_until_parked();
    let (_, vcx) = popup(&fakes, true, cx);
    send(&fakes, LinkEvent::Started(DictationId::generate()), vcx);
    assert_eq!(text(vcx, "dictation-popup-literal"), "Literal");
    assert!(!has(vcx, "dictation-popup-translate"));
}

#[gpui::test]
fn the_translate_chip_searches_languages_and_escape_closes_the_list_first(cx: &mut TestAppContext) {
    let rows = language_rows(&["pt-BR".into()], &["fr".into()], "", Locale::EnUs, 9);
    assert_eq!(rows[0], LanguageRow::DontTranslate);
    assert!(rows.contains(&LanguageRow::Language("pt-BR".into())));
    assert!(rows.contains(&LanguageRow::Language("fr".into())));
    let found = language_rows(&[], &[], "germ", Locale::EnUs, 9);
    assert!(
        found.contains(&LanguageRow::Language("de".into())),
        "German is found by its name"
    );
    assert!(!found.contains(&LanguageRow::DontTranslate));

    let dir = tempfile::tempdir().unwrap();
    let state = dictation_state(cx, dir.path(), quiet);
    let fakes = attach_dictation(&state, Rc::new(FakeOverlay::default()), cx);
    cx.update(crate::ui::theme::init);
    assert!(fakes.monitor.emit(broscribe_platform::HotkeyAction::Toggle));
    cx.run_until_parked();
    let (_, vcx) = popup(&fakes, true, cx);
    send(&fakes, LinkEvent::Started(DictationId::generate()), vcx);
    assert_eq!(
        text(vcx, "dictation-popup-translate"),
        "Translation: Original"
    );
    click_id(vcx, "dictation-popup-translate");
    assert!(has(vcx, "dictation-popup-languages"));
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    assert!(!has(vcx, "dictation-popup-languages"));
    assert!(
        fakes.link.session().1.is_empty(),
        "Esc closed the list only"
    );

    click_id(vcx, "dictation-popup-translate");
    vcx.simulate_input("germ");
    vcx.run_until_parked();
    vcx.simulate_keystrokes("enter");
    vcx.run_until_parked();
    assert_eq!(
        fakes.link.session().1,
        [LinkCommand::Translate(Some("de".into()))]
    );
    assert_eq!(text(vcx, "dictation-popup-translate"), "Translation: DE");
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    assert_eq!(fakes.link.session().1, [LinkCommand::Cancel]);
}

#[gpui::test]
fn a_silent_popup_asks_for_no_frames(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let state = dictation_state(cx, dir.path(), quiet);
    let fakes = attach_dictation(&state, Rc::new(FakeOverlay::default()), cx);
    cx.update(crate::ui::theme::init);
    fakes.controller.update(cx, |ctl, cx| ctl.try_it(cx));
    cx.run_until_parked();
    let (view, vcx) = popup(&fakes, false, cx);
    send(&fakes, LinkEvent::Started(DictationId::generate()), vcx);
    vcx.update(|window, cx| window.draw(cx).clear(cx));
    let notified = Rc::new(std::cell::Cell::new(0));
    let _watch = vcx.update(|_, cx| {
        let notified = notified.clone();
        cx.observe(&view, move |_, _| notified.set(notified.get() + 1))
    });
    vcx.executor().advance_clock(Duration::from_secs(30));
    vcx.run_until_parked();
    assert_eq!(
        notified.get(),
        0,
        "nothing repaints while the level is silent"
    );
}

fn popup_with(
    focus: Option<broscribe_platform::overlay::OverlayFocus>,
    cx: &mut TestAppContext,
) -> (
    tempfile::TempDir,
    Rc<FakeOverlay>,
    DictationFakes,
    Entity<DictationPopup>,
    &mut VisualTestContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let state = dictation_state(cx, dir.path(), quiet);
    let overlay = Rc::new(FakeOverlay::default());
    overlay.focus.set(focus);
    let fakes = attach_dictation(&state, overlay.clone(), cx);
    cx.update(crate::ui::theme::init);
    fakes.controller.update(cx, |ctl, cx| {
        ctl.start(
            crate::dictation::Origin::Shortcut(broscribe_platform::HotkeyKind::Toggle),
            cx,
        )
    });
    cx.run_until_parked();
    let (view, vcx) = popup(&fakes, false, cx);
    send(&fakes, LinkEvent::Started(DictationId::generate()), vcx);
    (dir, overlay, fakes, view, vcx)
}

fn last_cancel(fakes: &DictationFakes) -> Option<bool> {
    fakes
        .monitor
        .calls()
        .into_iter()
        .rev()
        .find_map(|call| match call {
            broscribe_platform::fakes::HotkeyCall::CancelActive(on) => Some(on),
            _ => None,
        })
}

#[gpui::test]
fn without_the_keyboard_the_list_is_picked_by_pointer_and_esc_still_cancels(
    cx: &mut TestAppContext,
) {
    let (_dir, overlay, fakes, view, vcx) =
        popup_with(Some(broscribe_platform::overlay::OverlayFocus::Ignored), cx);
    click_id(vcx, "dictation-popup-translate");
    assert!(has(vcx, "dictation-popup-languages"));
    assert_eq!(
        last_cancel(&fakes),
        Some(true),
        "the global Esc stays armed"
    );
    assert!(
        !view.read_with(vcx, |view, _| view.searching()),
        "no search field that typing could never reach"
    );
    click_id(vcx, "dictation-popup-language-0");
    assert_eq!(fakes.link.session().1, [LinkCommand::Translate(None)]);
    assert!(!has(vcx, "dictation-popup-languages"));
    assert_eq!(overlay.returned.get(), 0, "nothing to hand back");
}

#[gpui::test]
fn a_row_click_hands_the_keyboard_back_and_rearms_esc(cx: &mut TestAppContext) {
    let (_dir, overlay, fakes, view, vcx) = popup_with(None, cx);
    click_id(vcx, "dictation-popup-translate");
    assert!(view.read_with(vcx, |view, _| view.searching()));
    assert_eq!(last_cancel(&fakes), Some(false), "Esc is the list's");
    // The click moves focus off the search before the list closes.
    click_id(vcx, "dictation-popup-language-0");
    assert!(!has(vcx, "dictation-popup-languages"));
    assert_eq!(overlay.returned.get(), 1);
    assert_eq!(last_cancel(&fakes), Some(true));
}

#[gpui::test]
fn arrows_move_through_the_list_and_enter_picks(cx: &mut TestAppContext) {
    let (_dir, _overlay, fakes, _view, vcx) = popup_with(None, cx);
    click_id(vcx, "dictation-popup-translate");
    // Don't translate, then the first of Your languages.
    vcx.simulate_keystrokes("down down up");
    vcx.run_until_parked();
    vcx.simulate_keystrokes("enter");
    vcx.run_until_parked();
    let picked = fakes.link.session().1;
    let preferred = fakes.controller.read_with(vcx, |ctl, cx| {
        ctl.app_config(cx).effective_preferred_languages()[0].clone()
    });
    assert_eq!(picked, [LinkCommand::Translate(Some(preferred))]);

    // The list scrolls through every language rather than stopping at a few
    // rows, and the search's keys reach both ends.
    let rows = language_rows(&[], &[], "", Locale::EnUs, usize::MAX);
    assert!(rows.len() > 20);
    click_id(vcx, "dictation-popup-translate");
    let downs = vec!["down"; rows.len()];
    let ups = vec!["up"; rows.len()];
    crate::ui::kit::assert_owned_region(
        vcx,
        "Language list",
        "dictation-popup-language-rows",
        "Search languages",
        &downs,
        &ups,
    );
}

#[test]
fn only_the_last_two_words_are_tentative() {
    let (shown, tail) = super::popup::preview_text("  Synthetic words so far ");
    assert_eq!(shown, "Synthetic words so far");
    assert_eq!(&shown[tail], "so far");
    let (shown, tail) = super::popup::preview_text("Hello");
    assert_eq!(
        &shown[tail], "Hello",
        "no leading space when nothing is committed"
    );
    let (shown, tail) = super::popup::preview_text("");
    assert!(shown.is_empty() && tail.is_empty());
    let long = "word ".repeat(60);
    let (shown, tail) = super::popup::preview_text(&long);
    assert!(shown.starts_with('…'));
    assert_eq!(&shown[tail], "word word");
}

#[gpui::test]
fn the_tab_says_what_a_dictation_is_doing_and_esc_cancels_a_test(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let state = dictation_state(cx, dir.path(), |c| {
        quiet(c);
        // Every shortcut off: no global Escape exists.
        c.dictation.hold_enabled = false;
        c.dictation.toggle_enabled = false;
    });
    let fakes = attach_dictation(&state, Rc::new(FakeOverlay::default()), cx);
    let vcx = mount(&state, cx);
    assert!(!has(vcx, "dictation-live-state"));
    // Nothing can start a dictation from a shortcut, so nothing loads ahead.
    assert!(
        !fakes
            .link
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|call| matches!(call, broscribe_ipc::Call::DictationWarmup))
    );
    click_id(vcx, "dictation-try");
    assert_eq!(text(vcx, "dictation-live-state"), "Getting the mic ready…");
    let id = DictationId::generate();
    send(&fakes, LinkEvent::Started(id.clone()), vcx);
    send(
        &fakes,
        LinkEvent::Dictation(DictationEvent::Level {
            dictation_id: id,
            level: 0.,
            input: Some(broscribe_ipc::dictation::DictationInput {
                first_signal_age_ms: Some(0),
                mic_fallback: false,
                channel_fallback: true,
            }),
        }),
        vcx,
    );
    assert!(text(vcx, "dictation-live-state").starts_with("Speak now · mix only · First signal"));
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    assert_eq!(fakes.link.session().1, [LinkCommand::Cancel]);
    assert!(!has(vcx, "dictation-live-state"));

    // A meeting that took the mic before any words were saved says so.
    click_id(vcx, "dictation-try");
    send(&fakes, LinkEvent::Started(DictationId::generate()), vcx);
    send(
        &fakes,
        LinkEvent::Dictation(DictationEvent::Preempted {
            dictation_id: DictationId::generate(),
            reason: "A meeting recording started.".into(),
        }),
        vcx,
    );
    assert_eq!(
        text(vcx, "dictation-live-state"),
        "A meeting started · dictation stopped"
    );
}

#[gpui::test]
fn the_tab_loads_the_model_ahead_only_when_a_shortcut_is_on(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let state = dictation_state(cx, dir.path(), quiet);
    let fakes = attach_dictation(&state, Rc::new(FakeOverlay::default()), cx);
    let _vcx = mount(&state, cx);
    assert!(
        fakes
            .link
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|call| matches!(call, broscribe_ipc::Call::DictationWarmup))
    );
}

#[gpui::test]
fn replay_is_local_and_replaces_text_only_after_review(cx: &mut TestAppContext) {
    use crate::test_support::{app_init_fake, recent_entry, test_paths};
    let dir = tempfile::tempdir().unwrap();
    let paths = test_paths(dir.path());
    let mut config = Config::default();
    quiet(&mut config);
    config
        .setup
        .completed_steps
        .push(crate::views::setup::ASSISTANT_DONE.into());
    config.dictation.keep_audio = broscribe_core::dictation_config::DictationAudioRetention::Days3;
    config.save(&paths.data_dir).unwrap();
    let store = DictationStore::new(&paths.data_dir);
    let mut wav = broscribe_core::audio::float_wav_header(4, 16_000).to_vec();
    wav.extend_from_slice(&0.25f32.to_le_bytes());
    save_recent(&paths.data_dir, "No audio.", None, None);
    let entry = recent_entry("Old text.", None, None);
    let saved = store
        .append(entry, Some(&wav), chrono::Local::now().fixed_offset())
        .unwrap();
    let newer = recent_entry("Another recording.", None, None);
    store
        .append(newer, Some(&wav), chrono::Local::now().fixed_offset())
        .unwrap();
    let reader = store.clone();
    let input = saved.clone();
    let library = broscribe_core::Library::open(dir.path().join("lib")).unwrap();
    let init = app_init_fake(paths, config, library, move |req, _| {
        assert_eq!(
            req.words(),
            [
                "dictate",
                "recents",
                "retranscribe",
                input.id.as_str(),
                "--expect-revision"
            ]
        );
        assert_eq!(
            req.stdin.unwrap(),
            reader.retry_revision(&input).unwrap().as_bytes()
        );
        Ok(serde_json::to_value(
            reader
                .preview_recognition(&input.id, "New text.", None)
                .unwrap(),
        )
        .unwrap())
    });
    let state = cx.new(|cx| AppState::new(init, cx));
    attach_dictation(&state, Rc::new(FakeOverlay::default()), cx);
    state.update(cx, |s, cx| s.navigate(Route::Dictation, cx));
    let vcx = mount(&state, cx);
    assert_eq!(text(vcx, "dictation-retry-1"), "Transcribe again");
    assert!(!has(vcx, "dictation-retry-2"));
    assert!(text(vcx, "dictation-retry-send-1").contains("on this device"));
    let above = bounds_of(vcx, "dictation-retry-0").unwrap();
    click_id(vcx, "dictation-retry-1");
    assert_eq!(bounds_of(vcx, "dictation-retry-0"), Some(above));
    click_id(vcx, "dictation-retry-0");
    assert_eq!(text(vcx, "dictation-retry-after-1"), "New text.");
    click_id(vcx, "dictation-retry-cancel-1");
    assert_eq!(store.get(&saved.id).unwrap().as_ref(), Some(&saved));
    click_id(vcx, "dictation-retry-1");
    click_id(vcx, "dictation-retry-apply-1");
    assert_eq!(text(vcx, "dictation-recent-text-1"), "New text.");
    let updated = store.get(&saved.id).unwrap().unwrap();
    assert_eq!(updated.audio_expires_at, saved.audio_expires_at);
    assert_eq!(updated.text, "New text.");
    assert!(vcx.update(|_, cx| cx.read_from_clipboard().is_none()));
}

#[gpui::test]
fn playing_audio_that_is_gone_says_so(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let state = dictation_state(cx, dir.path(), |config| {
        quiet(config);
        config.dictation.keep_audio =
            broscribe_core::dictation_config::DictationAudioRetention::Days3;
    });
    let data = state.read_with(cx, |s, _| s.paths().data_dir.clone());
    let now = chrono::Local::now().fixed_offset();
    let mut entry = save_recent(&data, "Synthetic kept audio.", None, None);
    let store = DictationStore::new(&data);
    store.remove(&entry.id).unwrap();
    entry.id = DictationId::generate();
    let saved = store.append(entry, Some(b"RIFF synthetic"), now).unwrap();
    std::fs::remove_file(store.audio_path(&saved).unwrap().unwrap()).unwrap();
    attach_dictation(&state, Rc::new(FakeOverlay::default()), cx);
    let vcx = mount(&state, cx);
    assert!(!has(vcx, "dictation-retry-0"));
    assert_eq!(text(vcx, "dictation-recent-play-0"), "Play");
    click_id(vcx, "dictation-recent-play-0");
    assert_eq!(
        text(vcx, "dictation-recent-issue"),
        "Couldn't play that dictation's audio. It may have expired."
    );
    assert_eq!(text(vcx, "dictation-recent-play-0"), "Play");
}

#[gpui::test]
fn an_unread_history_is_never_called_empty(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let state = dictation_state(cx, dir.path(), quiet);
    let data = state.read_with(cx, |s, _| s.paths().data_dir.clone());
    save_recent(&data, "Synthetic one.", None, None);
    let recents = data.join("dictation/recents.json");
    let fakes = attach_dictation(&state, Rc::new(FakeOverlay::default()), cx);
    let vcx = mount(&state, cx);
    assert!(has(vcx, "dictation-recent-text-0"));
    std::fs::write(&recents, b"[{").unwrap();
    fakes
        .controller
        .update(vcx, |ctl, cx| ctl.refresh_recents(cx));
    vcx.run_until_parked();
    assert!(
        !has(vcx, "dictation-recent-text-0"),
        "no rows of an earlier read"
    );
    let retry = "dictation-recent-failed-retry";
    let shown = |vcx: &mut VisualTestContext| {
        [
            "dictation-recent-count",
            "dictation-recent-empty",
            "dictation-recent-clear",
            retry,
        ]
        .map(|id| has(vcx, id))
    };
    // Damaged: reading again cannot help, clearing does.
    assert_eq!(shown(vcx), [false, false, true, false]);
    // Any other failure may pass.
    std::fs::remove_file(&recents).unwrap();
    std::fs::create_dir(&recents).unwrap();
    fakes
        .controller
        .update(vcx, |ctl, cx| ctl.refresh_recents(cx));
    vcx.run_until_parked();
    assert_eq!(shown(vcx), [false, false, false, true]);
    std::fs::remove_dir(&recents).unwrap();
    click_id(vcx, retry);
    assert_eq!(shown(vcx), [true, true, false, false]);
}

#[gpui::test]
fn the_meter_and_preview_redraw_the_popup_and_not_the_tab(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let state = dictation_state(cx, dir.path(), quiet);
    let fakes = attach_dictation(&state, Rc::new(FakeOverlay::default()), cx);
    let (tab, vcx) = mount_view(&state, cx);
    fakes.controller.update(vcx, |ctl, cx| ctl.try_it(cx));
    vcx.run_until_parked();
    let (popup, vcx) = popup(&fakes, false, vcx);
    let id = DictationId::generate();
    send(&fakes, LinkEvent::Started(id.clone()), vcx);
    send(
        &fakes,
        LinkEvent::Dictation(DictationEvent::Level {
            dictation_id: id.clone(),
            level: 0.,
            input: None,
        }),
        vcx,
    );
    assert_eq!(text(vcx, "dictation-popup-bar"), "Listening");
    let redraws = [0, 0].map(|n| Rc::new(std::cell::Cell::new(n)));
    let _watch = vcx.update(|_, cx| {
        let [on_tab, on_popup] = redraws.clone();
        (
            cx.observe(&tab, move |_, _| on_tab.set(on_tab.get() + 1)),
            cx.observe(&popup, move |_, _| on_popup.set(on_popup.get() + 1)),
        )
    });
    for level in [0.2, 0.9].repeat(6) {
        send(
            &fakes,
            LinkEvent::Dictation(DictationEvent::Level {
                dictation_id: id.clone(),
                level,
                input: None,
            }),
            vcx,
        );
    }
    send(
        &fakes,
        LinkEvent::Dictation(DictationEvent::Partial {
            dictation_id: id,
            text: "Synthetic words so far".into(),
        }),
        vcx,
    );
    assert_eq!(redraws.map(|n| n.get()), [0, 13], "[tab, popup]");
}

#[gpui::test]
fn the_popup_keeps_its_notch_look_until_it_moves(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let state = dictation_state(cx, dir.path(), |config| {
        quiet(config);
        config.dictation.position = broscribe_core::dictation_config::DictationPopupPosition::Notch;
    });
    let overlay = Rc::new(FakeOverlay::default());
    overlay.notch.set(true);
    let fakes = attach_dictation(&state, overlay.clone(), cx);
    cx.update(crate::ui::theme::init);
    fakes.controller.update(cx, |ctl, cx| ctl.try_it(cx));
    cx.run_until_parked();
    let (view, vcx) = popup(&fakes, true, cx);
    let id = DictationId::generate();
    send(&fakes, LinkEvent::Started(id.clone()), vcx);
    // The pointer goes to a display without a notch; the popup stays.
    overlay.notch.set(false);
    send(
        &fakes,
        LinkEvent::Dictation(DictationEvent::Level {
            dictation_id: id,
            level: 0.5,
            input: None,
        }),
        vcx,
    );
    assert!(view.read_with(vcx, |view, _| view.in_notch()));
    // A new size places it again, now on the pointer's display.
    fakes
        .controller
        .update(vcx, |ctl, cx| ctl.set_languages_open(true, cx));
    vcx.run_until_parked();
    assert!(!view.read_with(vcx, |view, _| view.in_notch()));
}
