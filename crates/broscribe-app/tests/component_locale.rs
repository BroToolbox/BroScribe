//! Isolated integration test binary verifying `i18n::apply_locale` updates
//! `gpui-component`'s process-wide locale without interfering with parallel
//! GPUI unit tests inside the main test binary.

use broscribe_app::i18n::{self, Locale};

#[gpui::test]
fn apply_locale_syncs_gpui_component_locale_across_switches(cx: &mut gpui::TestAppContext) {
    cx.update(|cx| {
        assert_eq!(i18n::locale(cx), Locale::EnUs);

        assert!(i18n::apply_locale(Locale::PtBr, cx));
        assert_eq!(i18n::locale(cx), Locale::PtBr);
        assert_eq!(&*gpui::component::locale(), "pt-BR");

        assert!(!i18n::apply_locale(Locale::PtBr, cx));
        assert_eq!(&*gpui::component::locale(), "pt-BR");

        assert!(i18n::apply_locale(Locale::FrFr, cx));
        assert_eq!(i18n::locale(cx), Locale::FrFr);
        assert_eq!(&*gpui::component::locale(), "fr");

        assert!(i18n::apply_locale(Locale::EnUs, cx));
        assert_eq!(i18n::locale(cx), Locale::EnUs);
        assert_eq!(&*gpui::component::locale(), "en");
    });
}
