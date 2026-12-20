//! Ordered chips editor and state transition helper for `Config::preferred_languages`.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use broscribe_core::config::{Config, MAX_PREFERRED_LANGUAGES};
use gpui::component::button::ButtonVariants as _;
use gpui::component::{ActiveTheme as _, Sizable as _};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, Context, FocusHandle, InteractiveElement as _, IntoElement, ParentElement as _,
    RenderOnce, Role, SharedString, StatefulInteractiveElement as _, Styled as _, Window, div,
};

use super::Spoken as _;
use super::format::language_display_name_in;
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

type ActionCallback = Rc<dyn Fn(PreferredLanguageAction, &mut Window, &mut App)>;

#[derive(Clone, Debug)]
enum PendingRemovalFocus {
    RemoveTag(String),
    AddPicker,
}

#[derive(Clone, Debug)]
struct PendingRemoval {
    removed_tag: String,
    origin: FocusHandle,
    target: PendingRemovalFocus,
}

#[derive(Default)]
struct EditorFocusState {
    remove_handles: HashMap<String, FocusHandle>,
    add_handle: Rc<RefCell<Option<FocusHandle>>>,
    pending_removal: Option<PendingRemoval>,
}

/// Ordered chips (`<`, `×`) plus an inline searchable `Add a language…` picker.
pub(crate) struct PreferredLanguagesEditor<'a> {
    id_prefix: &'static str,
    aria_label: Option<SharedString>,
    languages: &'a [String],
    saving: bool,
    retry_add: Option<&'a str>,
}

impl<'a> PreferredLanguagesEditor<'a> {
    pub(crate) fn new(id_prefix: &'static str, languages: &'a [String], saving: bool) -> Self {
        Self {
            id_prefix,
            aria_label: None,
            languages,
            saving,
            retry_add: None,
        }
    }

    pub(crate) fn retry_add(mut self, tag: Option<&'a str>) -> Self {
        self.retry_add = tag.filter(|tag| {
            !self.saving && !self.languages.iter().any(|s| s.eq_ignore_ascii_case(tag))
        });
        self
    }

    pub(crate) fn aria_label(mut self, aria_label: impl Into<SharedString>) -> Self {
        self.aria_label = Some(aria_label.into());
        self
    }

    pub(crate) fn render<
        V: 'static,
        F: Fn(&mut V, PreferredLanguageAction, &mut Window, &mut Context<V>) + Clone + 'static,
    >(
        self,
        cx: &Context<V>,
        on_action: F,
    ) -> impl IntoElement + use<V, F> {
        let locale = i18n::locale(cx);
        let at_limit = self.languages.len() >= MAX_PREFERRED_LANGUAGES;
        let add_label = i18n::t_in(locale, Key::PreferredLanguagesAdd);
        let on_add = on_action.clone();
        let add_picker = Picker::add_language(
            format!("{}-add", self.id_prefix),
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
        .disabled(self.saving || at_limit);
        let retry = self.retry_add.map(|tag| {
            let retry = on_action.clone();
            let tag = tag.to_owned();
            kit::button(
                format!("{}-retry", self.id_prefix),
                format!(
                    "{} · {}",
                    i18n::t_in(locale, Key::CommonTryAgain),
                    language_display_name_in(locale, &tag)
                ),
                !at_limit,
                cx,
                move |view, window, cx| {
                    retry(view, PreferredLanguageAction::Add(tag.clone()), window, cx)
                },
            )
            .small()
        });
        let weak = cx.weak_entity();
        let on_action: ActionCallback = Rc::new(move |action, window, cx| {
            let _ = weak.update(cx, |this, cx| on_action(this, action, window, cx));
        });
        PreferredLanguagesEditorElement {
            id_prefix: self.id_prefix,
            aria_label: self.aria_label,
            languages: self.languages.to_vec(),
            saving: self.saving,
            add_picker,
            retry,
            on_action,
        }
    }
}

#[derive(IntoElement)]
struct PreferredLanguagesEditorElement {
    id_prefix: &'static str,
    aria_label: Option<SharedString>,
    languages: Vec<String>,
    saving: bool,
    add_picker: Picker,
    retry: Option<Button>,
    on_action: ActionCallback,
}

impl RenderOnce for PreferredLanguagesEditorElement {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let locale = i18n::locale(cx);
        let theme = cx.theme().clone();
        let prefix = self.id_prefix;
        let single_language = self.languages.len() <= 1;
        let saving_reason = i18n::t_in(locale, Key::PreferredLanguagesSaving);
        let first_reason = i18n::t_in(locale, Key::PreferredLanguagesAlreadyFirst);
        let keep_one_reason = i18n::t_in(locale, Key::PreferredLanguagesKeepOne);

        let focus_state = window.use_keyed_state(prefix, cx, |_, _| EditorFocusState::default());
        let (focus_target, focus_add_on_mount, add_handle, remove_handles) =
            focus_state.update(cx, |state, cx| {
                state
                    .remove_handles
                    .retain(|tag, _| self.languages.iter().any(|current| current == tag));
                for tag in &self.languages {
                    state
                        .remove_handles
                        .entry(tag.clone())
                        .or_insert_with(|| cx.focus_handle());
                }
                let mut focus_target = None;
                let mut focus_add_on_mount = false;
                if !self.saving
                    && let Some(pending) = state.pending_removal.take()
                    && pending.origin.is_focused(window)
                    && !self
                        .languages
                        .iter()
                        .any(|tag| tag.eq_ignore_ascii_case(&pending.removed_tag))
                {
                    let target = if self.languages.len() <= 1 {
                        PendingRemovalFocus::AddPicker
                    } else {
                        pending.target
                    };
                    match target {
                        PendingRemovalFocus::RemoveTag(tag) => {
                            focus_target = state
                                .remove_handles
                                .iter()
                                .find(|(existing, _)| existing.eq_ignore_ascii_case(&tag))
                                .map(|(_, handle)| handle.clone())
                                .or_else(|| state.add_handle.borrow().clone());
                            focus_add_on_mount = focus_target.is_none();
                        }
                        PendingRemovalFocus::AddPicker => {
                            focus_target = state.add_handle.borrow().clone();
                            focus_add_on_mount = focus_target.is_none();
                        }
                    }
                }
                (
                    focus_target,
                    focus_add_on_mount,
                    state.add_handle.clone(),
                    state.remove_handles.clone(),
                )
            });
        if let Some(focus) = focus_target {
            focus.focus(window, cx);
        }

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
            let name = language_display_name_in(locale, tag);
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
            let on_move = self.on_action.clone();
            let on_remove = self.on_action.clone();
            let remove_focus = remove_handles.get(tag).cloned().expect("remove_handle");
            let next_target = if self.languages.len() <= 2 {
                PendingRemovalFocus::AddPicker
            } else if let Some(next) = self.languages.get(index + 1) {
                PendingRemovalFocus::RemoveTag(next.clone())
            } else if let Some(prev) = index
                .checked_sub(1)
                .and_then(|prev_index| self.languages.get(prev_index))
            {
                PendingRemovalFocus::RemoveTag(prev.clone())
            } else {
                PendingRemovalFocus::AddPicker
            };
            let focus_state_for_remove = focus_state.clone();
            let remove_focus_for_click = remove_focus.clone();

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
                .on_click(move |_, window, cx| {
                    on_move(
                        PreferredLanguageAction::MoveEarlier(move_tag.clone()),
                        window,
                        cx,
                    );
                });

            let remove_btn = Button::new(format!("{prefix}-remove-{tag}"))
                .ghost()
                .xsmall()
                .flex_none()
                .icon(super::icons::DISMISS)
                .accessibility_label(remove_label.clone())
                .tooltip(remove_label)
                .track_focus(&remove_focus)
                .map(|b| kit::disable_with_reason(b, remove_disabled, remove_reason, cx))
                .on_click(move |_, window, cx| {
                    let was_focused = remove_focus_for_click.is_focused(window);
                    on_remove(
                        PreferredLanguageAction::Remove(remove_tag.clone()),
                        window,
                        cx,
                    );
                    if was_focused {
                        focus_state_for_remove.update(cx, |state, _| {
                            state.pending_removal = Some(PendingRemoval {
                                removed_tag: remove_tag.clone(),
                                origin: remove_focus_for_click.clone(),
                                target: next_target.clone(),
                            });
                        });
                    }
                });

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

        let mut add_picker = self.add_picker.track_control_focus(add_handle);
        if focus_add_on_mount {
            add_picker = add_picker.focus_on_mount(true);
        }

        row.child(
            div()
                .debug_selector(move || format!("{prefix}-add-wrap"))
                .min_w_0()
                .w(gpui::rems(13.5))
                .max_w_full()
                .child(add_picker),
        )
        .children(self.retry)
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

    #[gpui::test]
    fn keyboard_remove_transfers_focus_to_neighbor_or_add_picker(cx: &mut gpui::TestAppContext) {
        use gpui::AppContext as _;

        struct ProbeView {
            config: Config,
            saving: bool,
            outside: FocusHandle,
        }

        impl gpui::Render for ProbeView {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let languages = self.config.effective_preferred_languages();
                div()
                    .size(gpui::px(800.))
                    .p(gpui::px(16.))
                    .child(
                        PreferredLanguagesEditor::new("probe", &languages, self.saving).render(
                            cx,
                            |this, action, _, cx| {
                                if apply_preferred_language_action(&mut this.config, &action)
                                    .unwrap_or(false)
                                {
                                    cx.notify();
                                }
                            },
                        ),
                    )
                    .child(
                        Button::new("outside-editor")
                            .label("Next")
                            .track_focus(&self.outside)
                            .on_click(|_, _, _| {}),
                    )
            }
        }

        cx.update(crate::ui::theme::init);
        let mut initial = Config::default();
        initial
            .set_preferred_languages(["en", "fr", "pt-BR", "ja"])
            .unwrap();
        let view_slot: Rc<RefCell<Option<gpui::Entity<ProbeView>>>> = Rc::default();
        let slot = view_slot.clone();
        let (_, visual) = cx.add_window_view(move |window, cx| {
            let view = cx.new(|cx| ProbeView {
                config: initial,
                saving: false,
                outside: cx.focus_handle(),
            });
            *slot.borrow_mut() = Some(view.clone());
            gpui::component::Root::new(view, window, cx)
        });
        let view = view_slot.borrow().clone().unwrap();
        visual.simulate_resize(gpui::size(gpui::px(800.), gpui::px(300.)));
        visual.run_until_parked();
        visual.update(|window, cx| {
            crate::ui::a11y_tree::draw_and_read(window, cx);
            if window.focused(cx).is_none() {
                window.focus_next(cx);
            }
        });

        let snapshot_for = |window: &Window, role: Role, id: &str| {
            gpui::base::test_support::snapshots(window)
                .into_iter()
                .find(|node| {
                    node.role() == Some(role)
                        && node
                            .path()
                            .last()
                            .is_some_and(|part| part.to_string() == id)
                })
        };
        let press_enter = |visual: &mut gpui::VisualTestContext| {
            let keystroke = gpui::Keystroke::parse("enter").unwrap();
            visual.simulate_event(gpui::KeyDownEvent {
                keystroke: keystroke.clone(),
                is_held: false,
                prefer_character_input: false,
            });
            visual.simulate_event(gpui::KeyUpEvent { keystroke });
            visual.run_until_parked();
        };
        let tab_to_button = |visual: &mut gpui::VisualTestContext, id: &str| {
            for _ in 0..32 {
                let focused = visual.update(|window, cx| {
                    crate::ui::a11y_tree::draw_and_read(window, cx);
                    snapshot_for(window, Role::Button, id).and_then(|n| n.focused()) == Some(true)
                });
                if focused {
                    return;
                }
                visual.simulate_keystrokes("tab");
                visual.run_until_parked();
            }
            panic!("tab navigation never reached {id}");
        };

        // Removing a middle chip transfers focus to the next chip's remove button.
        tab_to_button(visual, "probe-remove-fr");
        press_enter(visual);
        assert_eq!(
            view.read_with(visual, |v, _| v.config.effective_preferred_languages()),
            vec!["en", "pt-BR", "ja"]
        );
        visual.update(|window, cx| {
            crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                snapshot_for(window, Role::Button, "probe-remove-pt-BR").and_then(|n| n.focused()),
                Some(true),
                "removing a middle chip should focus the next chip's Remove button"
            );
        });

        // Removing the last chip while >= 2 remain transfers focus to the previous chip's remove button.
        tab_to_button(visual, "probe-remove-ja");
        press_enter(visual);
        assert_eq!(
            view.read_with(visual, |v, _| v.config.effective_preferred_languages()),
            vec!["en", "pt-BR"]
        );
        visual.update(|window, cx| {
            crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                snapshot_for(window, Role::Button, "probe-remove-pt-BR").and_then(|n| n.focused()),
                Some(true),
                "removing the last chip with >= 2 remaining should focus the previous chip's Remove button"
            );
        });

        // Removing down to 1 remaining language moves focus to the Add picker because the sole Remove button disables.
        press_enter(visual);
        assert_eq!(
            view.read_with(visual, |v, _| v.config.effective_preferred_languages()),
            vec!["en"]
        );
        visual.update(|window, cx| {
            crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                snapshot_for(window, Role::Button, "probe-remove-en").and_then(|n| n.disabled()),
                Some(true)
            );
            assert_eq!(
                snapshot_for(window, Role::ComboBox, "probe-add").and_then(|n| n.focused()),
                Some(true),
                "removing down to 1 language should focus the Add language picker"
            );
        });

        view.update(visual, |v, cx| {
            v.config
                .set_preferred_languages(["en", "fr", "ja"])
                .unwrap();
            cx.notify();
        });
        visual.run_until_parked();
        tab_to_button(visual, "probe-remove-fr");
        view.update(visual, |v, _| v.saving = true);
        press_enter(visual);
        visual.update(|window, cx| {
            assert_eq!(
                view.read(cx).config.effective_preferred_languages(),
                ["en", "ja"]
            );
            view.read(cx).outside.clone().focus(window, cx);
        });
        view.update(visual, |v, cx| {
            v.saving = false;
            cx.notify();
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(view.read(cx).outside.is_focused(window));
        });
    }
}
