//! Compile-time checked UI translation catalogue and active GPUI locale state.

pub use broscribe_core::config::Locale;

/// Grammatical plural form selected for a cardinal count in a locale.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PluralForm {
    One,
    Other,
}

/// Returns the cardinal plural category for integer count `n`.
///
/// `en-US` and `pt-BR` use `One` only for `n == 1`; `fr-FR` uses `One` for `n <= 1`.
pub const fn plural_form(locale: Locale, n: u64) -> PluralForm {
    match locale {
        Locale::EnUs | Locale::PtBr => {
            if n == 1 {
                PluralForm::One
            } else {
                PluralForm::Other
            }
        }
        Locale::FrFr => {
            if n <= 1 {
                PluralForm::One
            } else {
                PluralForm::Other
            }
        }
    }
}

include!(concat!(env!("OUT_DIR"), "/i18n_catalog.rs"));

/// Active desktop UI locale stored as a GPUI per-`App` global.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ActiveLocale(pub Locale);

impl gpui::Global for ActiveLocale {}

/// Ordered OS preferred UI language tags captured early on launch.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SystemLocales(pub Vec<String>);

impl gpui::Global for SystemLocales {}

/// Stores cached OS preferred locales in this GPUI `App`.
pub fn set_system_locales(locales: Vec<String>, cx: &mut gpui::App) {
    cx.set_global(SystemLocales(locales));
}

/// Returns cached OS preferred locales for this GPUI `App` (empty if unset).
pub fn system_locales(cx: &gpui::App) -> &[String] {
    cx.try_global::<SystemLocales>()
        .map_or(&[], |locales| locales.0.as_slice())
}

/// Resolves an `[app] language` setting against cached OS preferred locales.
pub fn resolve_app_language(
    language: &broscribe_core::config::AppLanguage,
    cx: &gpui::App,
) -> Locale {
    language.resolve(system_locales(cx))
}

/// Reads the active locale for this GPUI `App` (defaults to `en-US` if unset).
pub fn locale(cx: &gpui::App) -> Locale {
    cx.try_global::<ActiveLocale>()
        .map_or(Locale::EnUs, |active| active.0)
}

/// Maps BroScribe's UI locale to the locale tag expected by `gpui-component`.
pub const fn component_tag(locale: Locale) -> &'static str {
    match locale {
        Locale::EnUs => "en",
        Locale::PtBr => "pt-BR",
        Locale::FrFr => "fr",
    }
}

/// Synchronizes `gpui-component`'s process-wide translation locale.
pub fn sync_component_locale(locale: Locale) {
    use gpui::component;
    static INSTALL: std::sync::Once = std::sync::Once::new();
    INSTALL.call_once(|| rust_i18n::extend!(component));
    component::set_locale(component_tag(locale));
}

/// Updates the per-`App` `ActiveLocale` global (returning `true` when it changed
/// or was initialized), syncs `gpui-component` outside unit tests, and refreshes
/// open windows.
pub fn apply_locale(locale: Locale, cx: &mut gpui::App) -> bool {
    let unchanged = cx
        .try_global::<ActiveLocale>()
        .is_some_and(|active| active.0 == locale);
    if unchanged {
        return false;
    }
    cx.set_global(ActiveLocale(locale));
    #[cfg(not(test))]
    sync_component_locale(locale);
    cx.refresh_windows();
    true
}

/// Looks up a plain translated string in the active `App` locale.
pub fn t(key: Key, cx: &gpui::App) -> &'static str {
    t_in(locale(cx), key)
}

/// Looks up a host-cased menu label in the active `App` locale.
pub fn t_menu(key: MenuKey, mac_title_case: bool, cx: &gpui::App) -> &'static str {
    t_menu_in(locale(cx), key, mac_title_case)
}

/// Formats a host-cased label with the same placeholder rules as a plain key.
pub(crate) fn fmt_menu_in(
    locale: Locale,
    key: MenuKey,
    mac_title_case: bool,
    args: &[(&str, &str)],
) -> String {
    fmt_template(t_menu_in(locale, key, mac_title_case), args, None, false)
}

/// Formats a plural string with automatic `{n}` substitution in `locale`.
pub fn plural_in(locale: Locale, key: PluralKey, n: u64) -> String {
    fmt_plural_in(locale, key, n, &[])
}

/// Formats a plural string with automatic `{n}` substitution in the active `App` locale.
pub fn plural(key: PluralKey, n: u64, cx: &gpui::App) -> String {
    plural_in(locale(cx), key, n)
}

/// Formats a plain key template with single-pass named placeholder substitution.
pub fn fmt_in(locale: Locale, key: Key, args: &[(&str, &str)]) -> String {
    let template = t_in(locale, key);
    fmt_template(template, args, None, false)
}

/// Formats a plain key template in the active `App` locale.
pub fn fmt(key: Key, args: &[(&str, &str)], cx: &gpui::App) -> String {
    fmt_in(locale(cx), key, args)
}

/// Formats a plural template in `locale`, automatically providing `{n}` plus `args`.
pub fn fmt_plural_in(locale: Locale, key: PluralKey, n: u64, args: &[(&str, &str)]) -> String {
    let form = plural_form(locale, n);
    let template = plural_template_in(locale, key, form);
    let n_text = crate::ui::format::count_in(locale, n);
    fmt_template(template, args, Some(&n_text), form == PluralForm::One)
}

/// Formats a plural template in the active `App` locale.
pub fn fmt_plural(key: PluralKey, n: u64, args: &[(&str, &str)], cx: &gpui::App) -> String {
    fmt_plural_in(locale(cx), key, n, args)
}

/// Localized `"System · <resolved autonym>"` label for the App language picker.
pub fn system_language_label_in(locale: Locale, resolved: Locale) -> String {
    fmt_in(
        locale,
        Key::SettingsAppLanguageSystem,
        &[("language", resolved.autonym())],
    )
}

/// Localized reveal-in-file-manager action label for `host` in `locale`.
pub fn reveal_label_in(locale: Locale, host: broscribe_platform::HostPlatform) -> &'static str {
    use broscribe_platform::HostPlatform;
    match host {
        HostPlatform::MacOs => t_in(locale, Key::PlatformRevealMacos),
        HostPlatform::Windows => t_in(locale, Key::PlatformRevealWindows),
        HostPlatform::Linux => t_in(locale, Key::PlatformRevealLinux),
    }
}

/// Localized reveal-in-file-manager action label for `host` in the active `App` locale.
pub fn reveal_label(host: broscribe_platform::HostPlatform, cx: &gpui::App) -> &'static str {
    reveal_label_in(locale(cx), host)
}

pub(crate) fn secret_store_name_in(
    locale: Locale,
    host: broscribe_platform::HostPlatform,
) -> &'static str {
    use broscribe_platform::HostPlatform;
    t_in(
        locale,
        match host {
            HostPlatform::MacOs => Key::PlatformSecretStoreMacos,
            HostPlatform::Windows => Key::PlatformSecretStoreWindows,
            HostPlatform::Linux => Key::PlatformSecretStoreLinux,
        },
    )
}

pub(crate) fn reveal_recording_in(
    locale: Locale,
    host: broscribe_platform::HostPlatform,
) -> &'static str {
    use broscribe_platform::HostPlatform;
    t_in(
        locale,
        match host {
            HostPlatform::MacOs => Key::PlatformRevealRecordingMacos,
            HostPlatform::Windows => Key::PlatformRevealRecordingWindows,
            HostPlatform::Linux => Key::PlatformRevealRecordingLinux,
        },
    )
}

pub(crate) fn reveal_folder_in(
    locale: Locale,
    host: broscribe_platform::HostPlatform,
) -> &'static str {
    use broscribe_platform::HostPlatform;
    t_in(
        locale,
        match host {
            HostPlatform::MacOs => Key::PlatformRevealFolderMacos,
            HostPlatform::Windows => Key::PlatformRevealFolderWindows,
            HostPlatform::Linux => Key::PlatformRevealFolderLinux,
        },
    )
}

fn fmt_template(
    template: &str,
    args: &[(&str, &str)],
    auto_n: Option<&str>,
    #[allow(unused_variables)] allow_unused_args: bool,
) -> String {
    #[cfg(debug_assertions)]
    {
        for (idx, (k, _)) in args.iter().enumerate() {
            let duplicate = args[idx + 1..].iter().any(|(other, _)| other == k);
            debug_assert!(!duplicate, "duplicate placeholder argument '{k}'");
        }
    }

    #[cfg(debug_assertions)]
    let mut used = vec![false; args.len()];
    let mut out = String::with_capacity(template.len());
    let mut chars = template.char_indices().peekable();
    while let Some((_, ch)) = chars.next() {
        match ch {
            '{' => {
                if chars.peek().is_some_and(|&(_, next)| next == '{') {
                    chars.next();
                    out.push('{');
                    continue;
                }
                let Some((start, _)) = chars.peek().copied() else {
                    debug_assert!(false, "unclosed '{{' in template '{template}'");
                    out.push('{');
                    break;
                };
                let mut end = None;
                for (pos, inner) in chars.by_ref() {
                    if inner == '}' {
                        end = Some(pos);
                        break;
                    }
                }
                let Some(end) = end else {
                    debug_assert!(false, "unclosed '{{' in template '{template}'");
                    out.push('{');
                    out.push_str(&template[start..]);
                    break;
                };
                let name = &template[start..end];
                if let Some(pos) = args.iter().position(|(k, _)| *k == name) {
                    #[cfg(debug_assertions)]
                    {
                        used[pos] = true;
                    }
                    out.push_str(args[pos].1);
                } else if name == "n"
                    && let Some(n_text) = auto_n
                {
                    out.push_str(n_text);
                } else {
                    debug_assert!(
                        false,
                        "missing placeholder argument {{{name}}} for template '{template}'"
                    );
                    out.push('{');
                    out.push_str(name);
                    out.push('}');
                }
            }
            '}' => {
                if chars.peek().is_some_and(|&(_, next)| next == '}') {
                    chars.next();
                    out.push('}');
                } else {
                    debug_assert!(false, "stray '}}' in template '{template}'");
                    out.push('}');
                }
            }
            other => out.push(other),
        }
    }

    #[cfg(debug_assertions)]
    if !allow_unused_args {
        for (idx, (k, _)) in args.iter().enumerate() {
            debug_assert!(
                used[idx],
                "unused i18n argument '{k}' for template '{template}'"
            );
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plural_rules_follow_en_pt_and_french_zero_as_one() {
        for n in [0u64, 2, 5] {
            assert_eq!(plural_form(Locale::EnUs, n), PluralForm::Other);
            assert_eq!(plural_form(Locale::PtBr, n), PluralForm::Other);
        }
        assert_eq!(plural_form(Locale::EnUs, 1), PluralForm::One);
        assert_eq!(plural_form(Locale::PtBr, 1), PluralForm::One);

        assert_eq!(plural_form(Locale::FrFr, 0), PluralForm::One);
        assert_eq!(plural_form(Locale::FrFr, 1), PluralForm::One);
        assert_eq!(plural_form(Locale::FrFr, 2), PluralForm::Other);
    }

    #[test]
    fn plural_counts_use_locale_grouping_without_changing_the_plural_form() {
        assert_eq!(
            plural_in(Locale::EnUs, PluralKey::FormatSeconds, 1_000),
            "1,000 seconds"
        );
        assert_eq!(
            plural_in(Locale::PtBr, PluralKey::FormatSeconds, 1_000),
            "1.000 segundos"
        );
        assert_eq!(
            plural_in(Locale::FrFr, PluralKey::FormatSeconds, 1_000),
            "1\u{00a0}000 secondes"
        );
    }

    #[test]
    fn component_tags_and_generated_lookups_match_all_locales() {
        assert_eq!(component_tag(Locale::EnUs), "en");
        assert_eq!(component_tag(Locale::PtBr), "pt-BR");
        assert_eq!(component_tag(Locale::FrFr), "fr");

        assert_eq!(t_in(Locale::EnUs, Key::CommonCancel), "Cancel");
        assert_eq!(t_in(Locale::PtBr, Key::CommonCancel), "Cancelar");
        assert_eq!(t_in(Locale::FrFr, Key::CommonCancel), "Annuler");

        assert_eq!(
            t_menu_in(Locale::EnUs, MenuKey::MenuThirdPartyLicenses, true),
            "Third-Party Licenses"
        );
        assert_eq!(
            t_menu_in(Locale::EnUs, MenuKey::MenuThirdPartyLicenses, false),
            "Third-party licenses"
        );
        assert_eq!(
            t_menu_in(Locale::PtBr, MenuKey::MenuThirdPartyLicenses, true),
            "Licenças de terceiros"
        );
        assert_eq!(
            t_menu_in(Locale::FrFr, MenuKey::MenuThirdPartyLicenses, false),
            "Licences tierces"
        );

        assert_eq!(
            plural_in(Locale::FrFr, PluralKey::FormatSeconds, 0),
            "0 seconde"
        );
        assert_eq!(
            plural_in(Locale::EnUs, PluralKey::FormatSeconds, 0),
            "0 seconds"
        );
        assert_eq!(
            plural_in(Locale::PtBr, PluralKey::FormatSeconds, 2),
            "2 segundos"
        );
        assert_eq!(
            system_language_label_in(Locale::PtBr, Locale::PtBr),
            "Sistema · Português (Brasil)"
        );
    }

    #[test]
    fn each_system_gets_its_own_names() {
        use broscribe_platform::HostPlatform::{Linux, MacOs, Windows};
        for (host, store, files) in [
            (MacOs, "Keychain", "Finder"),
            (Windows, "Windows Credential Manager", "File Explorer"),
            (Linux, "system keyring", "file manager"),
        ] {
            let en = Locale::EnUs;
            assert_eq!(secret_store_name_in(en, host), store);
            assert_eq!(reveal_label_in(en, host), format!("Show in {files}"));
            assert_eq!(
                reveal_recording_in(en, host),
                format!("Show recording in {files}")
            );
            assert_eq!(
                reveal_folder_in(en, host),
                format!("Show folder in {files}")
            );
        }
    }

    #[test]
    fn formatter_is_single_pass_and_handles_escaped_braces() {
        // A substituted value containing another placeholder token is never re-interpolated.
        let rendered = fmt_in(
            Locale::EnUs,
            Key::FormatDateAtTime,
            &[("date", "{time}"), ("time", "NOPE")],
        );
        assert_eq!(rendered, "{time} at NOPE");

        assert_eq!(
            fmt_template("{{literal}} {value} %%", &[("value", "ok")], None, false),
            "{literal} ok %%"
        );
    }

    #[gpui::test]
    fn active_locale_defaults_and_notifies_per_app_observers(cx: &mut gpui::TestAppContext) {
        let notifications = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let count = notifications.clone();

        let _sub = cx.update(|cx| {
            assert_eq!(locale(cx), Locale::EnUs);
            cx.observe_global::<ActiveLocale>(move |_| {
                count.set(count.get() + 1);
            })
        });

        cx.update(|cx| {
            assert!(apply_locale(Locale::PtBr, cx));
            assert_eq!(locale(cx), Locale::PtBr);
        });
        cx.run_until_parked();
        assert_eq!(notifications.get(), 1);

        cx.update(|cx| {
            assert!(!apply_locale(Locale::PtBr, cx));
        });
        cx.run_until_parked();
        assert_eq!(notifications.get(), 1);

        cx.update(|cx| {
            assert!(apply_locale(Locale::FrFr, cx));
            assert_eq!(locale(cx), Locale::FrFr);
        });
        cx.run_until_parked();
        assert_eq!(notifications.get(), 2);
    }
}
