//! Isolated integration test binary verifying `i18n::apply_locale` updates
//! `gpui-component`'s process-wide locale without interfering with parallel
//! GPUI unit tests inside the main test binary.

use broscribe_app::i18n::{self, Locale};
use gpui::component;

fn widget_label(key: &str) -> String {
    component::_rust_i18n_translate(&component::locale(), key).into_owned()
}

// Query the extension directly too. Normal widget lookups silently fall back
// to English, and a few correct translations (e.g. "OK") match English.
fn check_french_widget_catalog() {
    let upstream = component::_rust_i18n_backend()
        .messages_for_locale("en")
        .unwrap();
    let french = broscribe_app::_rust_i18n_backend()
        .messages_for_locale("fr")
        .unwrap();
    assert_eq!(french.len(), upstream.len());
    let placeholders = |text: &str| {
        let mut names = text
            .split("%{")
            .skip(1)
            .map(|part| part.split_once('}').unwrap().0.to_owned())
            .collect::<Vec<_>>();
        names.sort();
        names
    };
    for (key, source) in upstream {
        let translated = broscribe_app::_rust_i18n_backend()
            .translate("fr", &format!("component.{key}"))
            .unwrap_or_else(|| panic!("missing French widget translation for {key}"));
        assert!(!translated.trim().is_empty(), "{key}");
        assert_eq!(placeholders(&source), placeholders(&translated), "{key}");
        assert_eq!(widget_label(&key), translated, "{key}");
    }
}

#[gpui::test]
fn apply_locale_syncs_gpui_component_locale_across_switches(cx: &mut gpui::TestAppContext) {
    cx.update(|cx| {
        assert_eq!(i18n::locale(cx), Locale::EnUs);

        assert!(i18n::apply_locale(Locale::PtBr, cx));
        assert_eq!(i18n::locale(cx), Locale::PtBr);
        assert_eq!(&*gpui::component::locale(), "pt-BR");
        assert_eq!(widget_label("Input.Cut"), "Recortar");

        assert!(!i18n::apply_locale(Locale::PtBr, cx));
        assert_eq!(&*gpui::component::locale(), "pt-BR");

        assert!(i18n::apply_locale(Locale::FrFr, cx));
        assert_eq!(i18n::locale(cx), Locale::FrFr);
        assert_eq!(&*gpui::component::locale(), "fr");
        assert_eq!(widget_label("Input.Cut"), "Couper");
        assert_eq!(widget_label("Input.Select All"), "Tout sélectionner");
        assert_eq!(widget_label("Input.Clear"), "Effacer");
        assert_eq!(widget_label("Input.Increment"), "Augmenter");
        assert_eq!(widget_label("Select.placeholder"), "Sélectionner");
        check_french_widget_catalog();

        assert!(i18n::apply_locale(Locale::EnUs, cx));
        assert_eq!(i18n::locale(cx), Locale::EnUs);
        assert_eq!(&*gpui::component::locale(), "en");
        assert_eq!(widget_label("Input.Cut"), "Cut");
    });
}
