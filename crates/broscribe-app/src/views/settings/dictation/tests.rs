use broscribe_core::config::{Config, ProviderConfig};
use broscribe_core::dictation::DictationStore;
use gpui::{Modifiers, TestAppContext, VisualTestContext};

use std::rc::Rc;

use super::*;
use crate::test_support::{FakeOverlay, attach_dictation, click_id, save_recent};
use crate::views::settings::tests::{draw_twice, settings_root_window_with};

fn open<'a>(
    cx: &'a mut TestAppContext,
    dir: &std::path::Path,
    config: Config,
    overlay: Rc<FakeOverlay>,
) -> (
    Entity<AppState>,
    Entity<SettingsView>,
    &'a mut VisualTestContext,
    crate::test_support::DictationFakes,
) {
    let (state, view, visual) =
        settings_root_window_with(cx, dir, config, dir.join("synthetic-cli"));
    let fakes = attach_dictation(&state, overlay, visual);
    // Tall enough that every control is on screen to click.
    visual.simulate_resize(gpui::size(gpui::px(1280.), gpui::px(6000.)));
    visual.update(|window, cx| {
        view.update(cx, |view, cx| {
            view.set_page(SettingsPage::Dictation, window, cx)
        });
    });
    visual.run_until_parked();
    draw_twice(visual);
    (state, view, visual, fakes)
}

fn text(visual: &mut VisualTestContext, id: &str) -> String {
    visual.update(|window, cx| {
        let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
        tree.read(tree.find(id)).1.to_owned()
    })
}

fn has(visual: &mut VisualTestContext, id: &str) -> bool {
    visual.update(|window, cx| {
        !crate::ui::a11y_tree::draw_and_read(window, cx)
            .all(id)
            .is_empty()
    })
}

/// Saves a synthetic dictation and its audio, with a policy that keeps it.
fn save_with_audio(
    data_dir: &std::path::Path,
) -> (
    broscribe_core::dictation::DictationEntry,
    std::path::PathBuf,
) {
    Config::update(data_dir, |config| {
        config.dictation.keep_audio = DictationAudioRetention::Months3;
        Ok(())
    })
    .unwrap();
    let store = DictationStore::new(data_dir);
    let mut entry = save_recent(data_dir, "Synthetic one.", None, None);
    store.remove(&entry.id).unwrap();
    entry.id = broscribe_core::dictation::DictationId::generate();
    let now = chrono::Local::now().fixed_offset();
    let entry = store.append(entry, Some(b"RIFF synthetic"), now).unwrap();
    let audio = store.audio_path(&entry).unwrap().unwrap();
    (entry, audio)
}

fn saved(state: &Entity<AppState>, visual: &mut VisualTestContext) -> Config {
    let data_dir = state.read_with(visual, |s, _| s.paths().data_dir.clone());
    Config::load(&data_dir).unwrap()
}

fn radio_enabled(visual: &mut VisualTestContext, label: &str) -> bool {
    visual.update(|window, cx| {
        window.draw(cx).clear(cx);
        gpui::base::test_support::snapshots(window)
            .into_iter()
            .find(|node| node.role() == Some(Role::RadioButton) && node.label() == Some(label))
            .unwrap_or_else(|| panic!("missing option {label}"))
            .disabled()
            != Some(true)
    })
}

#[gpui::test]
fn permission_bar_requires_a_bundle_and_can_be_dismissed_without_a_grant(cx: &mut TestAppContext) {
    use broscribe_platform::PermissionState;
    let dir = tempfile::tempdir().unwrap();
    let (_, _, visual, fakes) = open(
        cx,
        dir.path(),
        Config::default(),
        Rc::new(FakeOverlay {
            panel: true,
            ..Default::default()
        }),
    );
    fakes.privacy.permissions.lock().unwrap().accessibility = PermissionState::Denied;
    fakes
        .controller
        .update(visual, |ctl, cx| ctl.refresh_permissions(cx));
    visual.run_until_parked();
    assert!(has(visual, "settings-dictation-notice-open-0"));
    assert!(!has(visual, "settings-dictation-platform-note"));
    let before = visual.update(|_, cx| cx.windows());
    click_id(visual, "settings-dictation-notice-open-0");
    assert_eq!(visual.update(|_, cx| cx.windows()), before);

    *fakes.privacy.app.lock().unwrap() = Some(dir.path().join("BroScribe.app"));
    visual.update(|_, cx| crate::i18n::apply_locale(Locale::PtBr, cx));
    visual.run_until_parked();
    assert!(!has(visual, "dictation-permission-help"));
    assert_eq!(visual.update(|_, cx| cx.windows()), before);
    click_id(visual, "settings-dictation-notice-open-0");
    let handle = visual.update(|_, cx| {
        cx.windows()
            .into_iter()
            .find(|w| !before.contains(w))
            .unwrap()
    });
    let bar = &mut VisualTestContext::from_window(handle, visual);
    assert_eq!(
        text(bar, "dictation-permission-reveal"),
        "Mostrar no Finder"
    );
    assert!(text(bar, "dictation-permission-help").contains("Acessibilidade"));
    assert_eq!(text(bar, "dictation-permission-close"), "Fechar");
    click_id(bar, "dictation-permission-close");
    assert_eq!(visual.update(|_, cx| cx.windows()), before);
    assert!(has(visual, "settings-dictation-notice-open-0"));
    assert_eq!(fakes.privacy.requests.lock().unwrap().len(), 2);
    visual.update(|_, cx| crate::i18n::apply_locale(Locale::EnUs, cx));
}

#[gpui::test]
fn shortcuts_toggle_record_refuse_conflicts_and_warn_when_all_are_off(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (state, _, visual, _fakes) = open(
        cx,
        dir.path(),
        Config::default(),
        Rc::new(FakeOverlay::default()),
    );
    assert_eq!(text(visual, "settings-dictation-key-0"), "Fn");
    assert_eq!(text(visual, "settings-dictation-key-1"), "⌥ Space");
    assert_eq!(text(visual, "settings-dictation-cancel-key"), "Esc");

    click_id(visual, "settings-dictation-shortcut-2");
    assert!(saved(&state, visual).dictation.ai_enabled);

    // The toggle shortcut can't take the AI shortcut's keys.
    click_id(visual, "settings-dictation-change-1");
    visual.simulate_keystrokes("alt-shift-space");
    visual.run_until_parked();
    assert_eq!(
        text(visual, "settings-dictation-refusal-1"),
        "Dictate and rewrite with AI already uses those keys."
    );
    visual.simulate_keystrokes("k");
    visual.run_until_parked();
    assert_eq!(
        text(visual, "settings-dictation-refusal-1"),
        "Add Control, Option or Command so typing never sets it off."
    );
    assert_eq!(saved(&state, visual).dictation.toggle_key, None);
    visual.simulate_keystrokes("ctrl-shift-d");
    visual.run_until_parked();
    assert_eq!(
        saved(&state, visual).dictation.toggle_key.as_deref(),
        Some("Ctrl+Shift+D")
    );
    assert_eq!(text(visual, "settings-dictation-key-1"), "⌃ ⇧ D");

    // Esc keeps the current keys and stays in Settings.
    click_id(visual, "settings-dictation-change-2");
    visual.simulate_keystrokes("escape");
    visual.run_until_parked();
    assert!(has(visual, "settings-dictation-key-2"));
    assert_eq!(saved(&state, visual).dictation.ai_key, None);
    // Hold-to-talk keeps the platform's own key: there is nothing to record.
    assert!(!has(visual, "settings-dictation-change-0"));

    click_id(visual, "settings-dictation-default-1");
    assert_eq!(saved(&state, visual).dictation.toggle_key, None);

    assert!(!has(visual, "settings-dictation-all-off"));
    for index in 0..3 {
        click_id(visual, &format!("settings-dictation-shortcut-{index}"));
    }
    let config = saved(&state, visual).dictation;
    assert!(!config.hold_enabled && !config.toggle_enabled && !config.ai_enabled);
    assert!(has(visual, "settings-dictation-all-off"));
}

#[gpui::test]
fn the_popup_choices_gate_the_notch_and_say_when_there_is_no_popup(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let overlay = Rc::new(FakeOverlay {
        panel: true,
        ..FakeOverlay::default()
    });
    let (state, view, visual, _) = open(cx, dir.path(), Config::default(), overlay.clone());
    assert!(!has(visual, "settings-dictation-popup-unsupported"));
    assert!(radio_enabled(visual, "Top"));
    assert!(!radio_enabled(visual, "In the notch"));
    assert!(has(visual, "settings-dictation-no-notch"));
    assert!(has(visual, "settings-dictation-preview"));

    overlay.notch.set(true);
    view.update(visual, |_, cx| cx.notify());
    visual.run_until_parked();
    assert!(radio_enabled(visual, "In the notch"));
    assert!(!has(visual, "settings-dictation-no-notch"));
    let center = visual.update(|window, cx| {
        window.draw(cx).clear(cx);
        gpui::base::test_support::snapshots(window)
            .into_iter()
            .find(|node| {
                node.role() == Some(Role::RadioButton) && node.label() == Some("In the notch")
            })
            .unwrap()
            .bounds()
            .center()
    });
    visual.simulate_click(center, Modifiers::none());
    visual.run_until_parked();
    assert_eq!(
        saved(&state, visual).dictation.position,
        DictationPopupPosition::Notch
    );
    assert_eq!(
        text(visual, "settings-dictation-position-note"),
        "Grows out of the camera notch, in black. On a screen without a notch it sits at the top."
    );
}

#[gpui::test]
fn a_computer_without_a_floating_popup_says_so(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (_, _, visual, _) = open(
        cx,
        dir.path(),
        Config::default(),
        Rc::new(FakeOverlay::default()),
    );
    assert!(has(visual, "settings-dictation-popup-unsupported"));
    assert!(!radio_enabled(visual, "Minimal"));
    // No preview of a popup this computer never shows.
    assert!(!has(visual, "settings-dictation-preview"));
}

#[gpui::test]
fn try_now_cancels_with_esc_even_with_every_shortcut_off(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    config.dictation.sound_enabled = false;
    config.dictation.hold_enabled = false;
    config.dictation.toggle_enabled = false;
    let (_, _, visual, fakes) = open(cx, dir.path(), config, Rc::new(FakeOverlay::default()));
    click_id(visual, "settings-dictation-try");
    fakes
        .link
        .session()
        .0
        .unbounded_send(crate::dictation::link::LinkEvent::Started(
            broscribe_core::dictation::DictationId::generate(),
        ))
        .unwrap();
    visual.run_until_parked();
    visual.simulate_keystrokes("escape");
    visual.run_until_parked();
    assert_eq!(
        fakes.link.session().1,
        [crate::dictation::link::LinkCommand::Cancel]
    );
    assert!(
        fakes
            .controller
            .read_with(visual, |ctl, _| ctl.session().is_none())
    );
}

#[gpui::test]
fn literal_preferences_save_independently_for_each_shortcut(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (state, _, visual, _) = open(
        cx,
        dir.path(),
        Config::default(),
        Rc::new(FakeOverlay::default()),
    );
    for (control, expected) in [
        ("settings-dictation-literal-toggle", (false, true)),
        ("settings-dictation-literal-hold", (true, true)),
        ("settings-dictation-literal-toggle", (true, false)),
    ] {
        click_id(visual, control);
        let config = saved(&state, visual).dictation;
        assert_eq!((config.hold_literal, config.toggle_literal), expected);
    }
}

#[gpui::test]
fn muting_is_described_truthfully(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (state, _, visual, _) = open(
        cx,
        dir.path(),
        Config::default(),
        Rc::new(FakeOverlay::default()),
    );
    assert_eq!(
        text(visual, "settings-dictation-mute-note"),
        "Mutes system audio while dictating and restores it after."
    );
    for entry in crate::i18n::ALL_ENTRIES {
        let lower = entry.text.to_lowercase();
        assert!(
            !(entry.key.contains("dictation") && lower.contains("pause")),
            "{}: dictation never pauses media",
            entry.key
        );
    }
    click_id(visual, "settings-dictation-mute-switch");
    assert!(saved(&state, visual).dictation.mute_system);
}

#[gpui::test]
fn translation_without_a_consented_ai_shows_where_to_turn_one_on(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    config.dictation.translate = DictationTranslateMode::Language("fr".into());
    let (state, view, visual, _) = open(cx, dir.path(), config, Rc::new(FakeOverlay::default()));
    assert_eq!(
        text(visual, "settings-dictation-ai-notice"),
        "Translation and rewriting use your default AI in Summaries and AI, and none is turned on."
    );
    assert_eq!(
        text(visual, "settings-dictation-translate-note"),
        "Translate into Français · French when BroScribe can verify the destination field."
    );
    let data_dir = state.read_with(visual, |s, _| s.paths().data_dir.clone());
    let mut consented = Config::load(&data_dir).unwrap();
    consented.providers.insert(
        "ollama".into(),
        ProviderConfig {
            enabled: true,
            consented_at: Some(chrono::Local::now().fixed_offset()),
            ..ProviderConfig::default()
        },
    );
    state.update(visual, |state, cx| state.set_config(consented, cx));
    view.update(visual, |_, cx| cx.notify());
    visual.run_until_parked();
    assert!(!has(visual, "settings-dictation-ai-notice"));
}

#[gpui::test]
fn the_word_list_is_the_one_speech_and_voices_uses(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    config.hotwords.push("Synthetic Acorn".into());
    let (state, view, visual, _) = open(cx, dir.path(), config, Rc::new(FakeOverlay::default()));
    assert_eq!(text(visual, "settings-saved-word-0"), "Synthetic Acorn");
    visual.update(|window, cx| {
        view.update(cx, |view, cx| {
            view.set_page(SettingsPage::SpeechAndVoices, window, cx)
        });
    });
    visual.run_until_parked();
    assert_eq!(text(visual, "settings-saved-word-0"), "Synthetic Acorn");
    visual.update(|window, cx| {
        view.update(cx, |view, cx| {
            view.set_page(SettingsPage::Dictation, window, cx)
        });
    });
    visual.run_until_parked();
    click_id(visual, "settings-remove-word-0");
    assert!(saved(&state, visual).hotwords.is_empty());
    assert!(!has(visual, "settings-saved-word-0"));
}

#[gpui::test]
fn clearing_recent_asks_first_then_empties_it(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (state, view, visual, fakes) = open(
        cx,
        dir.path(),
        Config::default(),
        Rc::new(FakeOverlay::default()),
    );
    let data_dir = state.read_with(visual, |s, _| s.paths().data_dir.clone());
    save_recent(&data_dir, "Synthetic one.", Some("Example Notes"), None);
    save_recent(&data_dir, "Synthetic two.", Some("Example Notes"), None);
    fakes
        .controller
        .update(visual, |ctl, cx| ctl.refresh_recents(cx));
    visual.run_until_parked();
    view.update(visual, |_, cx| cx.notify());
    assert_eq!(
        text(visual, "settings-dictation-clear-count"),
        "2 in the list now"
    );
    click_id(visual, "settings-dictation-clear");
    visual.update(|window, cx| {
        use gpui::component::WindowExt as _;
        assert!(window.has_active_dialog(cx));
    });
    // Nothing goes until the dialog is confirmed.
    assert_eq!(DictationStore::new(&data_dir).list().unwrap().len(), 2);
    click_id(visual, "dictation-clear-confirm");
    visual.run_until_parked();
    assert!(DictationStore::new(&data_dir).list().unwrap().is_empty());
    assert_eq!(text(visual, "status-dictation-recent"), "Recent cleared.");
}

#[gpui::test]
fn the_page_relabels_when_the_app_language_changes(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (_, _, visual, _) = open(
        cx,
        dir.path(),
        Config::default(),
        Rc::new(FakeOverlay::default()),
    );
    assert_eq!(
        text(visual, "settings-dictation-shortcuts-heading"),
        "Shortcuts"
    );
    visual.update(|_, cx| crate::i18n::apply_locale(Locale::FrFr, cx));
    visual.run_until_parked();
    assert_eq!(
        text(visual, "settings-dictation-shortcuts-heading"),
        "Raccourcis"
    );
    assert_eq!(
        text(visual, "settings-dictation-shortcut-name-0"),
        "Maintenir pour parler"
    );
    visual.update(|_, cx| crate::i18n::apply_locale(Locale::EnUs, cx));
}

#[gpui::test]
fn the_recorder_pauses_shortcuts_and_ends_when_focus_or_the_page_moves(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (state, view, visual, fakes) = open(
        cx,
        dir.path(),
        Config::default(),
        Rc::new(FakeOverlay::default()),
    );
    // Focus events reach only an active window, as a real one is.
    visual.update(|window, _| window.activate_window());
    visual.run_until_parked();
    let recording =
        |visual: &mut VisualTestContext| view.read_with(visual, |view, _| view.dictation.recording);
    click_id(visual, "settings-dictation-change-1");
    draw_twice(visual);
    assert_eq!(recording(visual), Some(Shortcut::Toggle));
    // A global shortcut does nothing while its keys are being recorded.
    assert!(fakes.monitor.emit(broscribe_platform::HotkeyAction::Toggle));
    visual.run_until_parked();
    assert!(fakes.link.starts.lock().unwrap().is_empty());

    // Tab moves on instead of being refused, which ends recording.
    visual.simulate_keystrokes("tab");
    // Focus events go out with the next frame.
    draw_twice(visual);
    visual.run_until_parked();
    assert_eq!(recording(visual), None);
    assert!(!has(visual, "settings-dictation-refusal-1"));
    assert_eq!(saved(&state, visual).dictation.toggle_key, None);
    fakes.monitor.emit(broscribe_platform::HotkeyAction::Toggle);
    visual.run_until_parked();
    assert_eq!(
        fakes.link.starts.lock().unwrap().len(),
        1,
        "shortcuts work again"
    );
    fakes.controller.update(visual, |ctl, cx| ctl.cancel(cx));
    visual.run_until_parked();

    // Focus moving elsewhere ends it too.
    click_id(visual, "settings-dictation-change-2");
    draw_twice(visual);
    assert_eq!(recording(visual), Some(Shortcut::Ai));
    visual.update(|window, cx| window.blur(cx));
    draw_twice(visual);
    visual.run_until_parked();
    assert_eq!(recording(visual), None);

    // So does leaving the page.
    click_id(visual, "settings-dictation-change-2");
    draw_twice(visual);
    visual.update(|window, cx| {
        view.update(cx, |view, cx| {
            view.set_page(SettingsPage::General, window, cx)
        })
    });
    visual.run_until_parked();
    assert_eq!(recording(visual), None);
    fakes.monitor.emit(broscribe_platform::HotkeyAction::Toggle);
    visual.run_until_parked();
    assert_eq!(fakes.link.starts.lock().unwrap().len(), 2);
}

#[gpui::test]
fn a_damaged_history_is_not_an_empty_one_and_can_be_cleared(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (state, view, visual, fakes) = open(
        cx,
        dir.path(),
        Config::default(),
        Rc::new(FakeOverlay::default()),
    );
    let data_dir = state.read_with(visual, |s, _| s.paths().data_dir.clone());
    save_recent(&data_dir, "Synthetic one.", Some("Example Notes"), None);
    let recents = data_dir.join("dictation/recents.json");
    std::fs::write(&recents, b"[{").unwrap();
    fakes
        .controller
        .update(visual, |ctl, cx| ctl.refresh_recents(cx));
    visual.run_until_parked();
    view.update(visual, |_, cx| cx.notify());
    let damaged = "The dictation history can't be read. It is damaged or from a newer BroScribe. Only temporary dictation works until you clear it or update.";
    assert_eq!(text(visual, "settings-dictation-clear-count"), damaged);
    click_id(visual, "settings-dictation-clear");
    click_id(visual, "dictation-clear-cancel");
    visual.run_until_parked();
    assert_eq!(std::fs::read(&recents).unwrap(), b"[{", "cancel keeps it");
    click_id(visual, "settings-dictation-clear");
    click_id(visual, "dictation-clear-confirm");
    visual.run_until_parked();
    assert!(DictationStore::new(&data_dir).list().unwrap().is_empty());
    view.update(visual, |_, cx| cx.notify());
    assert_eq!(
        text(visual, "settings-dictation-clear-count"),
        "0 in the list now"
    );
}

#[gpui::test]
fn a_history_that_cannot_be_read_now_offers_to_read_it_again(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (state, _, visual, fakes) = open(
        cx,
        dir.path(),
        Config::default(),
        Rc::new(FakeOverlay::default()),
    );
    let data_dir = state.read_with(visual, |s, _| s.paths().data_dir.clone());
    save_recent(&data_dir, "Synthetic one.", None, None);
    let refresh = |visual: &mut VisualTestContext| {
        fakes
            .controller
            .update(visual, |ctl, cx| ctl.refresh_recents(cx));
        visual.run_until_parked();
    };
    refresh(visual);
    assert!(has(visual, "settings-dictation-clear"));
    let recents = data_dir.join("dictation/recents.json");
    let saved = std::fs::read(&recents).unwrap();
    std::fs::remove_file(&recents).unwrap();
    std::fs::create_dir(&recents).unwrap();
    refresh(visual);
    assert_eq!(
        text(visual, "settings-dictation-clear-count"),
        "Couldn't read recent dictations."
    );
    assert!(!has(visual, "settings-dictation-clear"));
    std::fs::remove_dir(&recents).unwrap();
    std::fs::write(&recents, saved).unwrap();
    click_id(visual, "settings-dictation-read-again");
    visual.run_until_parked();
    assert_eq!(
        text(visual, "settings-dictation-clear-count"),
        "1 in the list now"
    );
}

#[gpui::test]
fn clearing_a_damaged_history_that_was_repaired_meanwhile_keeps_it(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (state, _, visual, fakes) = open(
        cx,
        dir.path(),
        Config::default(),
        Rc::new(FakeOverlay::default()),
    );
    let data_dir = state.read_with(visual, |s, _| s.paths().data_dir.clone());
    let entry = save_recent(&data_dir, "Synthetic one.", None, None);
    let recents = data_dir.join("dictation/recents.json");
    let saved = std::fs::read(&recents).unwrap();
    std::fs::write(&recents, b"[{").unwrap();
    fakes
        .controller
        .update(visual, |ctl, cx| ctl.refresh_recents(cx));
    visual.run_until_parked();
    click_id(visual, "settings-dictation-clear");
    std::fs::write(&recents, saved).unwrap();
    click_id(visual, "dictation-clear-confirm");
    visual.run_until_parked();
    assert_eq!(DictationStore::new(&data_dir).list().unwrap(), [entry]);
    assert_eq!(
        text(visual, "status-dictation-recent"),
        "The dictation history can be read again, so nothing was cleared."
    );
    assert_eq!(
        text(visual, "settings-dictation-clear-count"),
        "1 in the list now"
    );
}

#[cfg(unix)]
#[gpui::test]
fn a_clear_that_leaves_audio_offers_a_cleanup_that_keeps_every_dictation(cx: &mut TestAppContext) {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    let (state, _, visual, fakes) = open(
        cx,
        dir.path(),
        Config::default(),
        Rc::new(FakeOverlay::default()),
    );
    let data_dir = state.read_with(visual, |s, _| s.paths().data_dir.clone());
    let (entries, clips): (Vec<_>, Vec<_>) = (0..6).map(|_| save_with_audio(&data_dir)).unzip();
    let recents = data_dir.join("dictation/recents.json");
    let saved = std::fs::read(&recents).unwrap();
    let orphan = clips[0].with_file_name("d-0123456789abcdef.wav");
    std::fs::write(&orphan, b"RIFF synthetic").unwrap();
    fakes
        .controller
        .update(visual, |ctl, cx| ctl.refresh_recents(cx));
    visual.run_until_parked();
    let folder = |mode| {
        let permissions = std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(orphan.parent().unwrap(), permissions).unwrap();
    };
    folder(0o500);
    click_id(visual, "settings-dictation-clear");
    click_id(visual, "dictation-clear-confirm");
    visual.run_until_parked();
    folder(0o700);
    let notice = text(visual, "status-dictation-recent");
    assert!(
        notice.starts_with("Recent cleared, but some audio may still be on this computer."),
        "{notice}"
    );
    // Six dictations are back, over a limit that is now five.
    std::fs::write(&recents, saved).unwrap();
    Config::update(&data_dir, |config| {
        config.dictation.history_max = 5;
        Ok(())
    })
    .unwrap();
    assert!(orphan.exists());
    click_id(visual, "status-dictation-recent-retry");
    visual.run_until_parked();
    assert!(!orphan.exists());
    assert!(clips.iter().all(|clip| clip.exists()));
    let kept = DictationStore::new(&data_dir).list().unwrap();
    assert!(kept.iter().eq(entries.iter().rev()));
    assert!(!has(visual, "status-dictation-recent"));
}

#[gpui::test]
fn a_retention_choice_says_when_kept_audio_could_not_be_removed(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (state, view, visual, _) = open(
        cx,
        dir.path(),
        Config::default(),
        Rc::new(FakeOverlay::default()),
    );
    let data_dir = state.read_with(visual, |s, _| s.paths().data_dir.clone());
    let (entry, audio) = save_with_audio(&data_dir);
    // Something other than a file under the audio's name: it cannot be removed.
    std::fs::remove_file(&audio).unwrap();
    std::fs::create_dir(&audio).unwrap();

    view.update(visual, |view, cx| {
        view.save_retention(|c| c.keep_audio = DictationAudioRetention::Never, cx)
    });
    visual.run_until_parked();
    assert_eq!(
        saved(&state, visual).dictation.keep_audio,
        DictationAudioRetention::Never
    );
    let notice = text(visual, "status-dictation-recent");
    assert!(
        notice.starts_with(
            "Setting saved, but older dictations or audio may still be on this computer."
        ),
        "{notice}"
    );
    assert!(!notice.contains(entry.id.as_str()), "{notice}");
    assert!(!notice.contains("dictation/"), "{notice}");

    std::fs::remove_dir(&audio).unwrap();
    std::fs::write(&audio, b"RIFF synthetic").unwrap();
    click_id(visual, "status-dictation-recent-retry");
    visual.run_until_parked();
    assert!(!audio.exists());
    assert!(!has(visual, "status-dictation-recent"));
}

fn combo_value(visual: &mut VisualTestContext, label: &str) -> String {
    visual.update(|window, cx| {
        crate::ui::a11y_tree::draw_and_read(window, cx);
        gpui::base::test_support::snapshots(window)
            .into_iter()
            .find(|node| node.role() == Some(Role::ComboBox) && node.label() == Some(label))
            .unwrap_or_else(|| panic!("missing combobox {label}"))
            .value()
            .unwrap_or_default()
            .to_owned()
    })
}

#[gpui::test]
fn dictation_model_picker_lists_supported_custom_asr_rows_and_preserves_override(
    cx: &mut TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    config.profile.asr = "meeting-asr".into();
    config.dictation.asr_model = Some("unsupported-override".into());
    let (state, _, visual, _) = open(cx, dir.path(), config, Rc::new(FakeOverlay::default()));

    let catalog = state.read_with(visual, |s, _| s.model_catalog().clone());
    catalog.update(visual, |c, cx| {
        *c.list_mut_for_tests() = crate::model_catalog::parse_models_list(&serde_json::json!({
            "models": [
                {
                    "id": "meeting-asr",
                    "display_name": "Meeting ASR",
                    "roles": ["asr"],
                    "license": "MIT",
                    "license_verified": true,
                    "bytes": 100,
                    "state": "installed",
                    "platform_supported": true
                },
                {
                    "id": "custom-models-toml-asr",
                    "display_name": "Custom Local ASR",
                    "roles": ["asr"],
                    "license": "MIT",
                    "license_verified": true,
                    "bytes": 200,
                    "state": "installed",
                    "platform_supported": true
                },
                {
                    "id": "unsupported-asr",
                    "display_name": "Unsupported Platform ASR",
                    "roles": ["asr"],
                    "license": "MIT",
                    "license_verified": true,
                    "bytes": 200,
                    "state": "missing",
                    "platform_supported": false
                },
                {
                    "id": "unsupported-override",
                    "display_name": "Saved Override ASR",
                    "roles": ["asr"],
                    "license": "MIT",
                    "license_verified": true,
                    "bytes": 200,
                    "state": "missing",
                    "platform_supported": false
                },
                {
                    "id": "vad-only",
                    "display_name": "VAD Only",
                    "roles": ["vad"],
                    "license": "MIT",
                    "license_verified": true,
                    "bytes": 50,
                    "state": "installed",
                    "platform_supported": true
                }
            ],
            "profiles": []
        }));
        cx.notify();
    });
    visual.run_until_parked();
    draw_twice(visual);

    let model_label = "Speech model for dictation";
    let selected = combo_value(visual, model_label);
    assert!(
        selected.contains("Saved Override ASR"),
        "expected saved override in combobox value, got {selected:?}"
    );
    click_id(visual, "settings-dictation-model");
    visual.run_until_parked();
    let options: Vec<String> = visual.update(|window, cx| {
        let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
        let list_ix = tree
            .nodes
            .iter()
            .position(|node| node.role == "List" && node.name == model_label)
            .expect("open dictation model list");
        tree.subtree(list_ix)
            .into_iter()
            .filter(|&ix| tree.nodes[ix].role == "ListItem")
            .map(|ix| tree.nodes[ix].name.clone())
            .collect()
    });
    assert!(
        options.iter().any(|n| n.contains("Custom Local ASR")),
        "custom models.toml ASR row must appear: {options:?}"
    );
    assert!(
        options.iter().any(|n| n.contains("Saved Override ASR")),
        "saved unsupported override must remain selectable: {options:?}"
    );
    assert!(
        !options
            .iter()
            .any(|n| n.contains("Unsupported Platform ASR")),
        "platform-unsupported ASR row must be filtered out: {options:?}"
    );
    assert!(
        !options.iter().any(|n| n.contains("VAD Only")),
        "non-ASR rows must not appear: {options:?}"
    );
    let meeting_rows: Vec<_> = options
        .iter()
        .filter(|n| n.contains("Meeting ASR"))
        .map(String::as_str)
        .collect();
    assert_eq!(
        meeting_rows,
        ["Same as meetings (Meeting ASR)"],
        "{options:?}"
    );
}

#[gpui::test]
fn dictation_translate_picker_displays_active_regional_tag_outside_preferred_and_recents(
    cx: &mut TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    config.set_preferred_languages(["en", "fr"]).unwrap();
    config.dictation.recent_translate_languages = vec!["de".into(), "es".into(), "it".into()];
    config.dictation.translate = DictationTranslateMode::Language("pt-BR".into());
    let (_, _, visual, _) = open(cx, dir.path(), config, Rc::new(FakeOverlay::default()));

    let translate_label = "Translate dictation";
    let shown = combo_value(visual, translate_label);
    assert!(
        shown.contains("Portuguese (Brazil)") || shown.contains("pt-BR"),
        "active regional tag must be selected in picker, got {shown:?}"
    );

    // Case-insensitive match against an existing preferred tag still selects the exact option.
    let dir2 = tempfile::tempdir().unwrap();
    let mut config2 = Config::default();
    config2.set_preferred_languages(["pt-BR"]).unwrap();
    config2.dictation.translate = DictationTranslateMode::Language("PT-br".into());
    let (_, _, visual2, _) = open(cx, dir2.path(), config2, Rc::new(FakeOverlay::default()));
    let shown2 = combo_value(visual2, translate_label);
    assert!(
        shown2.contains("Portuguese (Brazil)"),
        "case-insensitive active tag must map to the matching option, got {shown2:?}"
    );

    // Off and LastUsed stay distinct.
    let dir3 = tempfile::tempdir().unwrap();
    let mut config3 = Config::default();
    config3.dictation.translate = DictationTranslateMode::Off;
    let (_, _, visual3, _) = open(cx, dir3.path(), config3, Rc::new(FakeOverlay::default()));
    assert_eq!(combo_value(visual3, translate_label), "Don't translate");

    let dir4 = tempfile::tempdir().unwrap();
    let mut config4 = Config::default();
    config4.dictation.translate = DictationTranslateMode::LastUsed;
    let (_, _, visual4, _) = open(cx, dir4.path(), config4, Rc::new(FakeOverlay::default()));
    assert_eq!(combo_value(visual4, translate_label), "Last used");
}

#[gpui::test]
fn shortcut_practice_routes_all_three_keys_privately_and_discards_on_leave(
    cx: &mut TestAppContext,
) {
    use crate::dictation::link::{LinkCommand, LinkEvent};
    use broscribe_core::dictation::DictationId;
    use broscribe_ipc::dictation::{DictationEvent, DictationInput, DictationMode, DictationText};
    use broscribe_platform::HotkeyAction::{AiToggle, HoldDown, HoldUp, Toggle};
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    config.set_preferred_languages(["en", "fr", "ja"]).unwrap();
    config.dictation.sound_enabled = false;
    config.dictation.ai_enabled = true;
    config.dictation.translate = DictationTranslateMode::Language("fr".into());
    let (state, view, v, fakes) = open(cx, dir.path(), config, Rc::new(FakeOverlay::default()));
    v.update(|window, _| window.activate_window());
    v.run_until_parked();
    click_id(v, "settings-practice");
    let catalog = state.read_with(v, |s, _| s.model_catalog().clone());
    catalog.update(v, |c, cx| {
        c.set_list_for_tests(crate::model_catalog::parse_models_list(&serde_json::json!({
            "models": [
                {"id":"warm", "display_name":"Local Example", "roles":["asr"], "state":"installed",
                 "platform_supported":true,"languages":["en","fr"],"language_scores":{"en":4}},
                {"id":"other","roles":["asr"],"state":"installed","platform_supported":true}
            ]
        })),cx);
    });
    draw_twice(v);
    assert!(has(v, "practice-hint"));
    assert!(has(v, "practice-missing"));
    let coverage = text(v, "practice-coverage-0");
    for expected in ["EN 4/5", "FR unmeasured", "JA not supported"] {
        assert!(coverage.contains(expected), "{coverage}");
    }
    for (down, up, fallback, signal) in [
        (HoldDown, HoldUp, true, Some(0)),
        (HoldDown, HoldUp, false, None),
        (HoldDown, HoldUp, false, Some(0)),
        (Toggle, Toggle, false, Some(0)),
        (AiToggle, AiToggle, false, Some(0)),
    ] {
        assert!(fakes.monitor.emit(down));
        v.run_until_parked();
        let start = fakes.link.starts.lock().unwrap().last().unwrap().clone();
        assert!(
            fakes
                .link
                .temporary
                .load(std::sync::atomic::Ordering::Relaxed)
        );
        assert_eq!(start.mode, DictationMode::Literal);
        assert!(
            start.target_app.is_none()
                && start.translate_to.is_none()
                && !start.emit_partials
                && !start.ai_rewrite
        );
        let id = DictationId::generate();
        let events = fakes.link.session().0;
        events
            .unbounded_send(LinkEvent::Started(id.clone()))
            .unwrap();
        events
            .unbounded_send(LinkEvent::Dictation(DictationEvent::Level {
                dictation_id: id.clone(),
                level: 0.25,
                input: Some(DictationInput {
                    first_signal_age_ms: signal,
                    channel_fallback: fallback,
                    ..Default::default()
                }),
            }))
            .unwrap();
        v.run_until_parked();
        fakes.monitor.emit(up);
        v.run_until_parked();
        assert_eq!(
            fakes.link.session().1,
            [LinkCommand::Finish {
                check_speech: false
            }]
        );
        // The window owns Escape. Practice never arms the global shortcut.
        assert!(!fakes.monitor.emit(broscribe_platform::HotkeyAction::Cancel));
        events
            .unbounded_send(LinkEvent::Dictation(DictationEvent::TemporaryResult {
                dictation_id: id,
                result: Box::new(DictationText {
                    asr_model: Some("warm".into()),
                    text: "Synthetic sample".into(),
                    original_text: None,
                    source_language: None,
                    target_language: None,
                    ai_rewritten: false,
                }),
                incomplete_reason: None,
                rewrite_review: None,
            }))
            .unwrap();
        v.run_until_parked();
        draw_twice(v);
        assert_eq!(text(v, "practice-text"), "Synthetic sample");
        assert!(text(v, "practice-time").contains("Local Example"));
        assert_eq!(has(v, "practice-fallback"), fallback);
        if fallback || signal.is_none() {
            assert!(text(v, "practice-stats-0").contains("0/3"));
        }
    }
    assert!(text(v, "practice-stats-0").contains("Median"));
    assert!(text(v, "practice-stats-1").contains("0/3"));
    click_id(v, "practice-use-1");
    v.run_until_parked();
    assert_eq!(
        saved(&state, v).dictation.asr_model.as_deref(),
        Some("other")
    );
    assert!(fakes.output.take_deliveries().is_empty());
    assert!(fakes.link.calls.lock().unwrap().is_empty());
    fakes.monitor.emit(Toggle);
    v.run_until_parked();
    v.update(|window, cx| {
        view.update(cx, |view, cx| {
            view.set_page(SettingsPage::General, window, cx)
        })
    });
    v.run_until_parked();
    assert_eq!(fakes.link.session().1, [LinkCommand::Cancel]);
    assert!(view.read_with(v, |view, _| view.dictation.practice.is_none()));
    fakes.monitor.emit(Toggle);
    v.run_until_parked();
    assert!(
        !fakes
            .link
            .temporary
            .load(std::sync::atomic::Ordering::Relaxed)
    );
}

#[gpui::test]
fn shortcut_practice_early_release_and_escape_withdraw_pending_starts(cx: &mut TestAppContext) {
    use broscribe_platform::HotkeyAction::{HoldDown, HoldUp};
    let dir = tempfile::tempdir().unwrap();
    let state =
        crate::test_support::dictation_state(cx, dir.path(), |c| c.dictation.sound_enabled = false);
    let fakes = attach_dictation(&state, Rc::new(FakeOverlay::default()), cx);
    let (main, v) = crate::ui::u56_tests::root_shell(&state, cx);
    v.simulate_resize(gpui::size(gpui::px(1280.), gpui::px(1000.)));
    let view = v.update(|window, cx| {
        main.update(cx, |main, cx| {
            main.open_settings_with_follow_up(
                Some(SettingsPage::Dictation),
                true,
                crate::views::settings::SettingsPageFollowUp::None,
                window,
                cx,
            );
            main.settings_entity().unwrap()
        })
    });
    v.run_until_parked();
    draw_twice(v);
    click_id(v, "settings-dictation-change-1");
    click_id(v, "settings-practice");
    assert!(!view.read_with(v, |view, _| view.dictation.is_recording()));
    fakes.monitor.emit(HoldDown);
    fakes.monitor.emit(HoldUp);
    v.run_until_parked();
    assert!(has(v, "practice-short"));
    fakes.monitor.emit(HoldDown);
    v.run_until_parked();
    assert!(!has(v, "practice-short"));
    v.simulate_keystrokes("shift-f6");
    v.run_until_parked();
    assert!(v.update(|window, cx| main.read(cx).settings_list_focus().is_focused(window)));
    let escape =
        v.update(|_, cx| gpui::Keystroke::parse_with_os("escape", cx.platform_info().os).unwrap());
    let press = |is_held| gpui::KeyDownEvent {
        keystroke: escape.clone(),
        is_held,
        prefer_character_input: false,
    };
    v.simulate_event(press(false));
    v.run_until_parked();
    assert!(
        has(v, "practice-hint"),
        "Esc from the sidebar should only cancel this attempt"
    );
    assert_eq!(
        fakes.link.session().1,
        [crate::dictation::link::LinkCommand::Cancel]
    );
    // X11 may repeat the down event without marking it as held.
    v.simulate_event(press(true));
    v.simulate_event(press(false));
    v.simulate_event(gpui::KeyUpEvent {
        keystroke: escape.clone(),
    });
    v.run_until_parked();
    assert!(
        has(v, "practice-hint"),
        "holding Esc must preserve the comparison"
    );
    // RightCtrl+Esc cancels through the hold monitor. Release Ctrl first.
    fakes.monitor.emit(HoldDown);
    v.run_until_parked();
    assert!(fakes.controller.read_with(v, |ctl, _| ctl.is_active()));
    let mut chord = press(false);
    chord.keystroke.modifiers.control = true;
    v.simulate_event(chord);
    fakes.controller.update(v, |ctl, cx| ctl.cancel(cx));
    v.simulate_event(press(false));
    v.simulate_event(gpui::KeyUpEvent { keystroke: escape });
    v.run_until_parked();
    assert!(
        has(v, "practice-hint"),
        "releasing Ctrl must not exit practice"
    );
    v.simulate_keystrokes("escape");
    v.run_until_parked();
    assert!(!has(v, "practice-hint"));
    assert!(main.read_with(v, |main, _| main.is_settings_open()));
    assert!(v.update(|window, cx| view.read(cx).dictation.try_focus.is_focused(window)));
}

#[gpui::test]
fn shortcut_practice_all_off_supports_sample_and_heading_navigation(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    config.dictation.hold_enabled = false;
    config.dictation.toggle_enabled = false;
    config.dictation.ai_enabled = false;
    let (_state, view, v, _fakes) = open(cx, dir.path(), config, Rc::new(FakeOverlay::default()));
    v.update(|window, _| window.activate_window());
    v.run_until_parked();
    click_id(v, "settings-practice");
    assert!(has(v, "practice-example"));
    assert_eq!(text(v, "practice-hint"), "All dictation shortcuts are off");
    v.update(|window, cx| {
        view.update(cx, |view, cx| {
            view.focus_heading(Some("settings-dictation-shortcuts-heading"), window, cx);
        })
    });
    v.run_until_parked();
    assert!(has(v, "settings-dictation-all-off"));
    assert!(!has(v, "practice-example"));
}
