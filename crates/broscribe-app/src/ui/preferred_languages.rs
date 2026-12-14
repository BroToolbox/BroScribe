//! Ordered chips editor and state transition helper for `Config::preferred_languages`.

use broscribe_core::config::{Config, MAX_PREFERRED_LANGUAGES};
use gpui::component::button::ButtonVariants as _;
use gpui::component::{ActiveTheme as _, Sizable as _};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    Context, Div, InteractiveElement as _, ParentElement as _, Role, SharedString, Stateful,
    StatefulInteractiveElement as _, Styled as _, Window, div,
};

use super::Spoken as _;
use super::format::language_display_name;
use super::kit::{self, Button};
use super::select::Picker;
use super::type_scale::{TextRole, TextRoleExt as _};
use crate::i18n::{self, Key};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PreferredLanguageAction {
    Add(String),
    MoveEarlier(String),
    Remove(String),
}

/// Applies one user action to `config.preferred_languages`, starting from the
/// currently visible `effective_preferred_languages()` so adding a second
/// language keeps the visible fallback first. Leaves `default_language` and
/// `setup.completed_steps` untouched.
pub(crate) fn apply_preferred_language_action(
    config: &mut Config,
    action: &PreferredLanguageAction,
) -> broscribe_core::Result<bool> {
    let mut next = config.effective_preferred_languages();
    match action {
        PreferredLanguageAction::Add(raw) => {
            let Some(canonical) = broscribe_core::config::validate_preferred_languages([raw])?
                .into_iter()
                .next()
            else {
                return Ok(false);
            };
            if next
                .iter()
                .any(|existing| existing.eq_ignore_ascii_case(&canonical))
            {
                return Ok(false);
            }
            next.push(canonical);
            config.set_preferred_languages(next)?;
            Ok(true)
        }
        PreferredLanguageAction::MoveEarlier(code) => {
            let Some(idx) = next
                .iter()
                .position(|existing| existing.eq_ignore_ascii_case(code))
            else {
                return Ok(false);
            };
            if idx == 0 {
                return Ok(false);
            }
            next.swap(idx - 1, idx);
            config.set_preferred_languages(next)?;
            Ok(true)
        }
        PreferredLanguageAction::Remove(code) => {
            if next.len() <= 1 {
                return Ok(false);
            }
            let Some(idx) = next
                .iter()
                .position(|existing| existing.eq_ignore_ascii_case(code))
            else {
                return Ok(false);
            };
            next.remove(idx);
            config.set_preferred_languages(next)?;
            Ok(true)
        }
    }
}

/// Ordered chips (`<`, `×`) plus an inline searchable `Add a language…` picker.
pub(crate) struct PreferredLanguagesEditor<'a> {
    id_prefix: &'static str,
    aria_label: Option<SharedString>,
    languages: &'a [String],
    saving: bool,
}

impl<'a> PreferredLanguagesEditor<'a> {
    pub(crate) fn new(id_prefix: &'static str, languages: &'a [String], saving: bool) -> Self {
        Self {
            id_prefix,
            aria_label: None,
            languages,
            saving,
        }
    }

    pub(crate) fn aria_label(mut self, aria_label: impl Into<SharedString>) -> Self {
        self.aria_label = Some(aria_label.into());
        self
    }

    pub(crate) fn render<V: 'static>(
        self,
        cx: &Context<V>,
        on_action: impl Fn(&mut V, PreferredLanguageAction, &mut Window, &mut Context<V>)
        + Clone
        + 'static,
    ) -> Stateful<Div> {
        let locale = i18n::locale(cx);
        let theme = cx.theme();
        let prefix = self.id_prefix;
        let single_language = self.languages.len() <= 1;
        let at_limit = self.languages.len() >= MAX_PREFERRED_LANGUAGES;
        let saving_reason = i18n::t_in(locale, Key::PreferredLanguagesSaving);
        let first_reason = i18n::t_in(locale, Key::PreferredLanguagesAlreadyFirst);
        let keep_one_reason = i18n::t_in(locale, Key::PreferredLanguagesKeepOne);

        let mut row = div()
            .id(format!("{prefix}-chips"))
            .debug_selector(move || format!("{prefix}-chips"))
            .role(Role::Group)
            .when_some(self.aria_label, |el, label| el.aria_label(label))
            .w_full()
            .min_w_0()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_1p5();

        for (index, tag) in self.languages.iter().enumerate() {
            let code = tag.to_ascii_uppercase();
            let name = language_display_name(tag);
            let bare_code = name.eq_ignore_ascii_case(&code);
            let move_disabled = index == 0 || self.saving;
            let move_reason = if self.saving {
                saving_reason
            } else {
                first_reason
            };
            let remove_disabled = single_language || self.saving;
            let remove_reason = if self.saving {
                saving_reason
            } else {
                keep_one_reason
            };

            let move_tag = tag.clone();
            let remove_tag = tag.clone();
            let on_move = on_action.clone();
            let on_remove = on_action.clone();

            let label = div()
                .id(format!("{prefix}-chip-{tag}"))
                .spoken(
                    Role::Label,
                    if bare_code {
                        name.clone()
                    } else {
                        format!("{code} · {name}")
                    },
                )
                .flex()
                .flex_shrink(1.)
                .items_center()
                .gap_1p5()
                .min_w_0()
                .map(|el| {
                    if bare_code {
                        el.child(
                            div()
                                .min_w_0()
                                .max_w_full()
                                .truncate()
                                .text_role(TextRole::Caption)
                                .font_family(theme.mono_font_family.clone())
                                .text_color(theme.foreground)
                                .child(code),
                        )
                    } else {
                        el.child(
                            div()
                                .min_w_0()
                                .max_w(gpui::rems(7.))
                                .truncate()
                                .text_role(TextRole::Caption)
                                .font_family(theme.mono_font_family.clone())
                                .text_color(theme.muted_foreground)
                                .child(code),
                        )
                        .child(div().min_w_0().truncate().child(name.clone()))
                    }
                });

            let move_label = i18n::fmt_in(
                locale,
                Key::PreferredLanguagesMoveEarlier,
                &[("language", &name)],
            );
            let remove_label = i18n::fmt_in(
                locale,
                Key::PreferredLanguagesRemove,
                &[("language", &name)],
            );

            let move_btn = Button::new(format!("{prefix}-move-{tag}"))
                .ghost()
                .xsmall()
                .flex_none()
                .icon(super::icons::MOVE_EARLIER)
                .accessibility_label(move_label.clone())
                .tooltip(move_label)
                .map(|b| kit::disable_with_reason(b, move_disabled, move_reason, cx))
                .on_click(cx.listener(move |this, _, window, cx| {
                    on_move(
                        this,
                        PreferredLanguageAction::MoveEarlier(move_tag.clone()),
                        window,
                        cx,
                    );
                }));

            let remove_btn = Button::new(format!("{prefix}-remove-{tag}"))
                .ghost()
                .xsmall()
                .flex_none()
                .icon(super::icons::DISMISS)
                .accessibility_label(remove_label.clone())
                .tooltip(remove_label)
                .map(|b| kit::disable_with_reason(b, remove_disabled, remove_reason, cx))
                .on_click(cx.listener(move |this, _, window, cx| {
                    on_remove(
                        this,
                        PreferredLanguageAction::Remove(remove_tag.clone()),
                        window,
                        cx,
                    );
                }));

            row = row.child(
                kit::tag_chip(label, cx)
                    .debug_selector(move || format!("{prefix}-chip-box-{index}"))
                    .border_1()
                    .border_color(theme.border)
                    .max_w_full()
                    .min_w_0()
                    .child(move_btn)
                    .child(remove_btn),
            );
        }

        let on_add = on_action;
        let add_label = i18n::t_in(locale, Key::PreferredLanguagesAdd);
        row.child(
            div()
                .debug_selector(move || format!("{prefix}-add-wrap"))
                .min_w_0()
                .w(gpui::rems(13.5))
                .max_w_full()
                .child(
                    Picker::add_language(
                        format!("{prefix}-add"),
                        add_label,
                        self.languages,
                        cx,
                        move |this, value, window, cx| {
                            if !value.is_empty() {
                                on_add(
                                    this,
                                    PreferredLanguageAction::Add(value.to_owned()),
                                    window,
                                    cx,
                                );
                            }
                        },
                    )
                    .disabled(self.saving || at_limit),
                ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preferred_language_actions_reorder_add_dedup_and_keep_at_least_one() {
        let mut cfg = Config::default();
        cfg.default_language = Some("fr".into());
        assert_eq!(cfg.effective_preferred_languages(), vec!["fr"]);

        // Adding while unconfigured preserves the visible effective fallback first.
        assert!(
            apply_preferred_language_action(
                &mut cfg,
                &PreferredLanguageAction::Add("pt-br".into())
            )
            .unwrap()
        );
        assert_eq!(cfg.effective_preferred_languages(), vec!["fr", "pt-BR"]);
        assert_eq!(cfg.default_language.as_deref(), Some("fr"));
        assert!(cfg.setup.completed_steps.is_empty());

        // Case-insensitive duplicate and MoveEarlier at index 0 are no-ops.
        assert!(
            !apply_preferred_language_action(
                &mut cfg,
                &PreferredLanguageAction::Add("PT-BR".into())
            )
            .unwrap()
        );
        assert!(
            !apply_preferred_language_action(
                &mut cfg,
                &PreferredLanguageAction::MoveEarlier("fr".into())
            )
            .unwrap()
        );

        // Add another variant and swap positions.
        assert!(
            apply_preferred_language_action(
                &mut cfg,
                &PreferredLanguageAction::Add("pt-pt".into())
            )
            .unwrap()
        );
        assert!(
            apply_preferred_language_action(
                &mut cfg,
                &PreferredLanguageAction::MoveEarlier("pt-PT".into())
            )
            .unwrap()
        );
        assert_eq!(
            cfg.effective_preferred_languages(),
            vec!["fr", "pt-PT", "pt-BR"]
        );

        // Invalid tags reuse core validation error and leave list untouched.
        assert!(
            apply_preferred_language_action(&mut cfg, &PreferredLanguageAction::Add("und".into()))
                .is_err()
        );
        assert_eq!(
            cfg.effective_preferred_languages(),
            vec!["fr", "pt-PT", "pt-BR"]
        );

        // Removing stops once a single language remains.
        assert!(
            apply_preferred_language_action(
                &mut cfg,
                &PreferredLanguageAction::Remove("fr".into())
            )
            .unwrap()
        );
        assert!(
            apply_preferred_language_action(
                &mut cfg,
                &PreferredLanguageAction::Remove("pt-BR".into())
            )
            .unwrap()
        );
        assert!(
            !apply_preferred_language_action(
                &mut cfg,
                &PreferredLanguageAction::Remove("pt-PT".into())
            )
            .unwrap()
        );
        assert_eq!(cfg.effective_preferred_languages(), vec!["pt-PT"]);

        // Adding past the limit surfaces core's max-languages error.
        let seeded: Vec<String> = (0..MAX_PREFERRED_LANGUAGES)
            .map(|i| format!("en-{i:04}"))
            .collect();
        cfg.set_preferred_languages(seeded).unwrap();
        assert!(
            apply_preferred_language_action(&mut cfg, &PreferredLanguageAction::Add("fr".into()))
                .is_err()
        );
    }
}
