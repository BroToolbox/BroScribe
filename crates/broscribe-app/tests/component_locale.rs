//! Isolated integration test binary verifying `i18n::apply_locale` updates
//! `gpui-component`'s process-wide locale without interfering with parallel
//! GPUI unit tests inside the main test binary.

use broscribe_app::i18n::{self, Locale};
use gpui::component;

fn widget_label(key: &str) -> String {
    component::_rust_i18n_translate(&component::locale(), key).into_owned()
}

// Query the component catalog directly. Normal widget lookups silently fall back
// to English, and a few correct translations (e.g. "OK") match English.
fn check_widget_catalog(locale: &str) {
    let backend = component::_rust_i18n_backend();
    let english = backend.messages_for_locale("en").unwrap();
    let placeholders = |text: &str| {
        let mut names = text
            .split("%{")
            .skip(1)
            .map(|part| part.split_once('}').unwrap().0.to_owned())
            .collect::<Vec<_>>();
        names.sort();
        names
    };
    for (key, source) in english {
        // This is a layout flag, not display text. Both locales use the
        // default month-before-year heading.
        if key == "Calendar.year_first" {
            assert_eq!(widget_label(&key), "false", "{locale} {key}");
            continue;
        }
        let translated = backend
            .translate(locale, &key)
            .unwrap_or_else(|| panic!("missing {locale} widget translation for {key}"));
        assert!(!translated.trim().is_empty(), "{locale} {key}");
        assert_eq!(
            placeholders(&source),
            placeholders(&translated),
            "{locale} {key}"
        );
        assert_eq!(widget_label(&key), translated, "{locale} {key}");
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
        check_widget_catalog("pt-BR");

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
        check_widget_catalog("fr");

        assert!(i18n::apply_locale(Locale::EnUs, cx));
        assert_eq!(i18n::locale(cx), Locale::EnUs);
        assert_eq!(&*gpui::component::locale(), "en");
        assert_eq!(widget_label("Input.Cut"), "Cut");
    });
}
