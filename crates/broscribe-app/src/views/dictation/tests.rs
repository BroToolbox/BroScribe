use std::rc::Rc;
use std::time::Duration;

use broscribe_core::config::{Config, Locale};
use broscribe_core::dictation::{DictationId, DictationStore};
use broscribe_ipc::dictation::DictationEvent;
use gpui::component::{Root, Theme, ThemeMode};
use gpui::{TestAppContext, VisualTestContext, px, size};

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
    cx.update(|cx| {
        crate::ui::theme::init(cx);
        cx.bind_keys(crate::menu::key_bindings(cx));
    });
    let state = state.clone();
    let (_, vcx) = cx.add_window_view(move |window, cx| {
        let view = cx.new(|cx| DictationView::new(state, cx));
        Root::new(view, window, cx)
    });
    vcx.simulate_resize(size(px(1280.), px(800.)));
    vcx.run_until_parked();
    vcx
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
        "Nothing dictated yet. Use a shortcut in any app or click Try it."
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
        "With every shortcut off, dictation starts only from Try it."
    );
}

#[gpui::test]
fn try_it_tests_in_the_app_without_pasting_and_lists_the_result(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let state = dictation_state(cx, dir.path(), quiet);
    let fakes = attach_dictation(&state, Rc::new(FakeOverlay::default()), cx);
    let vcx = mount(&state, cx);
    click_id(vcx, "dictation-try");
    assert_eq!(
        fakes.link.starts.lock().unwrap()[0].target_app.as_deref(),
        Some(crate::dictation::TEST_TARGET)
    );
    send(&fakes, LinkEvent::Started(DictationId::generate()), vcx);
    assert_eq!(text(vcx, "dictation-try"), "Finish test");
    click_id(vcx, "dictation-try");
    assert_eq!(fakes.link.session().1, [LinkCommand::Finish]);
    let saved = save_recent(
        &data_dir(&state, vcx),
        "Synthetic test words.",
        Some(crate::dictation::TEST_TARGET),
        None,
    );
    send(
        &fakes,
        LinkEvent::Dictation(DictationEvent::Completed {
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
    let vcx = mount(&state, cx);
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
    assert_eq!(DictationStore::new(&data).list().unwrap().len(), 1);
    click_id(vcx, "dictation-recent-remove-0");
    assert!(DictationStore::new(&data).list().unwrap().is_empty());
    assert!(has(vcx, "dictation-recent-empty"));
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
    let slot = Rc::new(std::cell::RefCell::new(None));
    let (_, vcx) = cx.add_window_view({
        let slot = slot.clone();
        move |window, cx| {
            let view = cx.new(|cx| DictationPopup::new(controller, notch, window, cx));
            *slot.borrow_mut() = Some(view.clone());
            Root::new(view, window, cx)
        }
    });
    vcx.simulate_resize(size(px(400.), px(400.)));
    vcx.run_until_parked();
    let view = slot.borrow_mut().take().unwrap();
    (view, vcx)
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
    assert_eq!(text(vcx, "dictation-popup-bar"), "Getting the mic ready…");
    send(&fakes, LinkEvent::Started(DictationId::generate()), vcx);
    assert_eq!(text(vcx, "dictation-popup-bar"), "Listening");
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
    assert_eq!(text(vcx, "dictation-popup-bar"), "No sound from the mic");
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
    fakes.controller.update(cx, |ctl, cx| ctl.try_it(cx));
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
