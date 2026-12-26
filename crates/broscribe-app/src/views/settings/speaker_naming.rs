use crate::ui::kit::Input;
use broscribe_core::config::{Config, SpeakerNaming, SpeakerNamingPreset};
use gpui::component::ActiveTheme as _;
use gpui::component::input::{InputEvent, InputState};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, AppContext as _, Context, Entity, FocusHandle, Focusable as _, InteractiveElement as _,
    IntoElement, KeyDownEvent, ParentElement as _, Styled as _, Subscription, Window, div, rems,
};

use super::{
    ChoiceGroup, SettingNotice, SettingsView, args, core_user_text_in, error_line, kit, muted,
    reload_config,
    speaker_grouping::{is_unedited_value, parse_percent, percent, percent_in},
};
use crate::i18n::{self, Key};
use crate::jobs::ChildKind;
use crate::ui::format::threshold_percent_in;

const CONTROL: &str = "speaker-naming";

pub(super) struct SpeakerNamingEditor {
    model: String,
    saved: SpeakerNaming,
    pub(super) custom_open: bool,
    custom_focus: FocusHandle,
    automatic: Entity<InputState>,
    suggest: Entity<InputState>,
    lead: Entity<InputState>,
}

impl SpeakerNamingEditor {
    pub(super) fn new(config: &Config, window: &mut Window, cx: &mut App) -> Self {
        let model = config.profile.speaker_embedding.clone();
        let saved = config.speaker_naming(&model);
        let locale = i18n::locale(cx);
        let automatic = cx.new(|cx| {
            InputState::new(window, cx).default_value(percent_in(locale, saved.auto_name))
        });
        let suggest = cx
            .new(|cx| InputState::new(window, cx).default_value(percent_in(locale, saved.suggest)));
        let lead = cx
            .new(|cx| InputState::new(window, cx).default_value(percent_in(locale, saved.margin)));
        Self {
            model,
            saved,
            custom_open: saved.preset == SpeakerNamingPreset::Custom,
            custom_focus: cx.focus_handle(),
            automatic,
            suggest,
            lead,
        }
    }

    pub(super) fn subscribe(
        &self,
        window: &Window,
        cx: &mut Context<SettingsView>,
    ) -> [Subscription; 3] {
        [&self.automatic, &self.suggest, &self.lead].map(|input| {
            cx.subscribe_in(input, window, |view, _, event, _, cx| match event {
                InputEvent::PressEnter { .. } => view.save_custom_speaker_naming(cx),
                InputEvent::Change => cx.notify(),
                _ => {}
            })
        })
    }

    pub(super) fn sync(
        &mut self,
        model: String,
        saved: SpeakerNaming,
        window: &mut Window,
        cx: &mut App,
    ) {
        if self.model == model && self.saved == saved {
            return;
        }
        self.model = model;
        self.saved = saved;
        self.reset(window, cx);
    }

    fn reset(&mut self, window: &mut Window, cx: &mut App) {
        self.custom_open = self.saved.preset == SpeakerNamingPreset::Custom;
        let locale = i18n::locale(cx);
        for (field, score) in self.fields() {
            field.update(cx, |input, cx| {
                input.set_value(percent_in(locale, score), window, cx)
            });
        }
    }

    fn fields(&self) -> [(&Entity<InputState>, Option<f32>); 3] {
        [
            (&self.automatic, self.saved.auto_name),
            (&self.suggest, self.saved.suggest),
            (&self.lead, self.saved.margin),
        ]
    }

    pub(super) fn refresh_locale(&self, window: &mut Window, cx: &mut App) {
        let locale = i18n::locale(cx);
        for (field, score) in self.fields() {
            let current = field.read(cx).value();
            let localized = percent_in(locale, score);
            if current.as_ref() != localized.as_str()
                && is_unedited_value(&current, score)
                && !field.focus_handle(cx).is_focused(window)
            {
                field.update(cx, |input, cx| input.set_value(localized, window, cx));
            }
        }
    }

    fn custom(&self, cx: &App) -> Result<SpeakerNaming, String> {
        let locale = i18n::locale(cx);
        let automatic = parse_percent(
            locale,
            &self.automatic.read(cx).value(),
            Key::SettingsNamingAuto,
        )?;
        let suggest = parse_percent(
            locale,
            &self.suggest.read(cx).value(),
            Key::SettingsNamingSuggest,
        )?;
        let lead = parse_percent(locale, &self.lead.read(cx).value(), Key::SettingsNamingLead)?;
        if let (Some(auto), Some(floor)) = (automatic, suggest)
            && floor > auto
        {
            return Err(i18n::t_in(locale, Key::SettingsNamingOrderError).to_owned());
        }
        SpeakerNaming::custom(automatic, suggest, lead)
            .map_err(|err| core_user_text_in(locale, &err))
    }
}

impl SettingsView {
    fn save_speaker_naming(&mut self, naming: SpeakerNaming, cx: &mut Context<Self>) {
        if !self.begin_save(CONTROL, cx) {
            return;
        }
        let mut command = args([
            "settings",
            "speaker-naming",
            "--expected-model",
            &self.speaker_naming.model,
        ]);
        command.push(
            match naming.preset {
                SpeakerNamingPreset::Standard => "standard",
                SpeakerNamingPreset::Conservative => "conservative",
                SpeakerNamingPreset::Custom => "custom",
            }
            .into(),
        );
        if naming.preset == SpeakerNamingPreset::Custom {
            for (flag, value) in [
                ("--name-at", naming.auto_name),
                ("--suggest-at", naming.suggest),
                ("--minimum-lead", naming.margin),
            ] {
                if value.is_some() {
                    command.extend(args([flag, &percent(value)]));
                }
            }
        }
        let state = self.state.clone();
        let task = state.read(cx).run_cli(command, ChildKind::Command, cx);
        cx.spawn(async move |this, cx| {
            let result = task.await;
            cx.update(|cx| reload_config(&state, cx)).await;
            let _ = this.update(cx, |view, cx| {
                if result.as_ref().is_ok_and(|value| {
                    value["recheck"].is_object() && value["agent_notified"] == false
                }) {
                    view.state.update(cx, crate::state::AppState::kick_jobs);
                }
                view.finish_command_save(
                    CONTROL,
                    Key::FeedbackSettingsSpeakerNaming,
                    result.map(|_| ()),
                    cx,
                );
            });
        })
        .detach();
    }

    fn save_custom_speaker_naming(&mut self, cx: &mut Context<Self>) {
        if self.speaker_naming.custom_open
            && let Ok(naming) = self.speaker_naming.custom(cx)
        {
            self.save_speaker_naming(naming, cx);
        }
    }

    fn cancel_custom_speaker_naming(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.saving.contains(CONTROL) {
            return;
        }
        let editor = &mut self.speaker_naming;
        editor.reset(window, cx);
        editor.custom_focus.focus(window, cx);
        self.setting_notices.remove(CONTROL);
        cx.notify();
    }

    pub(super) fn render_speaker_naming(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let locale = i18n::locale(cx);
        let title = i18n::t_in(locale, Key::SettingsNamingTitle);
        let editor = &self.speaker_naming;
        let busy = self.saving.contains(CONTROL);
        let selected = if editor.custom_open {
            SpeakerNamingPreset::Custom
        } else {
            editor.saved.preset
        };
        let mut choices = ChoiceGroup::new(kit::stack(), CONTROL, title);
        for (id, label_key, preset) in [
            (
                "speaker-naming-standard",
                Key::SettingsSpeechGroupingStandard,
                SpeakerNamingPreset::Standard,
            ),
            (
                "speaker-naming-conservative",
                Key::SettingsSpeechGroupingConservative,
                SpeakerNamingPreset::Conservative,
            ),
        ] {
            let Some(naming) = SpeakerNaming::named(&editor.model, preset) else {
                continue;
            };
            let label = i18n::t_in(locale, label_key);
            let automatic =
                threshold_percent_in(locale, naming.auto_name.expect("preset automatic naming"));
            let suggest = threshold_percent_in(locale, naming.suggest.expect("preset suggestion"));
            let lead = threshold_percent_in(locale, naming.margin.expect("preset minimum lead"));
            let facts = i18n::fmt_in(
                locale,
                Key::SettingsNamingFacts,
                &[
                    ("automatic", &automatic),
                    ("suggest", &suggest),
                    ("lead", &lead),
                ],
            );
            choices = choices.option(
                kit::radio_option(
                    id,
                    label,
                    selected == preset,
                    !busy,
                    cx,
                    move |view, window, cx| {
                        if view.speaker_naming.saved == naming {
                            view.speaker_naming.reset(window, cx);
                            if !view
                                .setting_notices
                                .get(CONTROL)
                                .is_some_and(SettingNotice::is_error)
                            {
                                view.setting_notices.remove(CONTROL);
                                cx.notify();
                                return;
                            }
                        }
                        view.save_speaker_naming(naming, cx);
                    },
                )
                .allow_reselect(
                    self.setting_notices
                        .get(CONTROL)
                        .is_some_and(SettingNotice::is_error),
                )
                .accessibility_label(format!("{label} · {}", facts.to_lowercase()))
                .details(muted(format!("{id}-details"), facts, cx)),
            );
        }
        choices = choices.option(
            kit::radio_option(
                "speaker-naming-custom",
                i18n::t_in(locale, Key::SettingsSpeechGroupingCustom),
                selected == SpeakerNamingPreset::Custom,
                !busy,
                cx,
                |view, _, cx| {
                    view.speaker_naming.custom_open = true;
                    view.setting_notices.remove(CONTROL);
                    cx.notify();
                },
            )
            .track_focus(&editor.custom_focus),
        );

        kit::field_heading(
            "settings-speaker-naming-title",
            title,
            Some((
                "settings-speaker-naming-note".into(),
                i18n::t_in(locale, Key::SettingsNamingNote).into(),
            )),
            |_| choices,
            cx,
        )
        .when(editor.custom_open, |section| {
            let custom = editor.custom(cx);
            let fields = [
                (
                    "speaker-naming-auto-label",
                    Key::SettingsNamingAuto,
                    &editor.automatic,
                ),
                (
                    "speaker-naming-suggest-label",
                    Key::SettingsNamingSuggest,
                    &editor.suggest,
                ),
                (
                    "speaker-naming-lead-label",
                    Key::SettingsNamingLead,
                    &editor.lead,
                ),
            ];
            section.child(
                kit::stack()
                    .id("speaker-naming-editor")
                    .on_key_down(cx.listener(|view, event: &KeyDownEvent, window, cx| {
                        if event.keystroke.key == "escape" && !event.keystroke.modifiers.modified()
                        {
                            view.cancel_custom_speaker_naming(window, cx);
                            cx.stop_propagation();
                        }
                    }))
                    .rounded_md()
                    .border_1()
                    .border_color(cx.theme().border)
                    .p_3()
                    .child(muted(
                        "speaker-naming-custom-help",
                        i18n::t_in(locale, Key::SettingsNamingHelp),
                        cx,
                    ))
                    .children(fields.into_iter().map(|(id, label, input)| {
                        kit::field(
                            id,
                            i18n::fmt_in(
                                locale,
                                Key::SettingsNamingPercent,
                                &[("field", i18n::t_in(locale, label))],
                            ),
                            None,
                            |label| {
                                div()
                                    .w_full()
                                    .max_w(rems(10.))
                                    .child(Input::new(input).aria_label(label).disabled(busy))
                            },
                            cx,
                        )
                    }))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap(kit::CONTROL_GAP)
                            .child(kit::button(
                                "speaker-naming-save",
                                i18n::t_in(locale, Key::SettingsNamingSave),
                                !busy && custom.is_ok(),
                                cx,
                                |view: &mut SettingsView, _, cx| {
                                    view.save_custom_speaker_naming(cx)
                                },
                            ))
                            .child(kit::button(
                                "speaker-naming-cancel",
                                i18n::t_in(locale, Key::SettingsNamingCancel),
                                !busy,
                                cx,
                                SettingsView::cancel_custom_speaker_naming,
                            )),
                    )
                    .when_some(custom.err(), |panel, error| {
                        panel.child(error_line("speaker-naming-validation", error, cx))
                    }),
            )
        })
        .children(self.setting_notice(CONTROL, cx))
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{settings_root_window_with, synthetic_cli};
    use super::*;
    use crate::i18n::Locale;
    use crate::state::SettingsPage;
    use gpui::TestAppContext;

    #[gpui::test]
    fn custom_naming_validates_and_escape_restores_the_active_preset(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let cli = synthetic_cli(dir.path());
        let (_, view, visual) = settings_root_window_with(cx, dir.path(), Config::default(), cli);
        visual.simulate_resize(gpui::size(gpui::px(880.), gpui::px(1400.)));
        visual.update(|window, cx| {
            view.update(cx, |view, cx| {
                view.set_page(SettingsPage::SpeechAndVoices, window, cx);
                view.speaker_naming.custom_open = true;
                view.speaker_naming.suggest.update(cx, |input, cx| {
                    input.set_value("91,25", window, cx);
                });
                assert!(view.speaker_naming.custom(cx).is_err());
                cx.notify();
            });
        });
        visual.run_until_parked();
        for locale in [Locale::PtBr, Locale::FrFr, Locale::EnUs] {
            visual.update(|_, cx| i18n::apply_locale(locale, cx));
            visual.run_until_parked();
            visual.update(|window, cx| {
                view.read(cx).page_scroll.scroll_to_top_of_item(
                    super::super::SpeechAndVoicesCard::Speakers.scroll_index(),
                );
                window.refresh();
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                let read = |id| tree.read(tree.find(id)).1;
                assert_eq!(
                    read("speaker-naming-validation"),
                    i18n::t_in(locale, Key::SettingsNamingOrderError)
                );
                assert_eq!(
                    read("speaker-naming-save"),
                    i18n::t_in(locale, Key::SettingsNamingSave)
                );
                assert!(
                    read("speaker-naming-standard-details")
                        .contains(&threshold_percent_in(locale, 0.8))
                );
                assert_eq!(
                    &*view.read(cx).speaker_naming.suggest.read(cx).value(),
                    "91,25"
                );
            });
        }
        visual.update(|window, cx| {
            window.draw(cx).clear(cx);
            let editor = &view.read(cx).speaker_naming;
            editor.suggest.focus_handle(cx).focus(window, cx);
        });
        visual.simulate_keystrokes("escape");
        visual.run_until_parked();
        visual.update(|window, cx| {
            let editor = &view.read(cx).speaker_naming;
            assert!(!editor.custom_open);
            assert!(editor.custom_focus.is_focused(window));
            assert_eq!(&*editor.suggest.read(cx).value(), "70");
            assert_eq!(editor.saved.preset, SpeakerNamingPreset::Standard);
        });
    }

    #[gpui::test]
    fn returning_from_custom_to_saved_preset_skips_cli_unless_retrying_error(
        cx: &mut TestAppContext,
    ) {
        use super::super::tests::{TestCli, draw_twice};
        use crate::test_support::click_id;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let dir = tempfile::tempdir().unwrap();
        let saves = Arc::new(AtomicUsize::new(0));
        let saves_bg = Arc::clone(&saves);
        let cli = TestCli::fake(move |req, _| {
            if req.joined().contains("settings speaker-naming") {
                saves_bg.fetch_add(1, Ordering::SeqCst);
            }
            Ok(serde_json::json!({}))
        });
        let (_, view, visual) = settings_root_window_with(cx, dir.path(), Config::default(), cli);
        visual.simulate_resize(gpui::size(gpui::px(880.), gpui::px(1400.)));
        visual.update(|window, cx| {
            view.update(cx, |view, cx| {
                view.set_page(SettingsPage::SpeechAndVoices, window, cx);
                view.page_scroll.scroll_to_top_of_item(
                    super::super::SpeechAndVoicesCard::Speakers.scroll_index(),
                );
            });
        });
        visual.run_until_parked();
        draw_twice(visual);

        // Open Custom to inspect fields, then click back to the already-saved Standard preset:
        // editor resets without invoking `settings speaker-naming`.
        click_id(visual, "speaker-naming-custom");
        draw_twice(visual);
        assert!(view.read_with(visual, |v, _| v.speaker_naming.custom_open));
        click_id(visual, "speaker-naming-standard");
        visual.run_until_parked();
        assert!(!view.read_with(visual, |v, _| v.speaker_naming.custom_open));
        assert_eq!(
            saves.load(Ordering::SeqCst),
            0,
            "clicking an already-saved preset without an error must not trigger a recheck"
        );

        // If a previous save/recheck left an error notice, clicking the saved preset DOES retry.
        view.update(visual, |view, cx| {
            view.setting_notices.insert(
                CONTROL,
                SettingNotice::Failed(Key::FeedbackSettingsSpeakerNaming),
            );
            cx.notify();
        });
        draw_twice(visual);
        click_id(visual, "speaker-naming-standard");
        visual.run_until_parked();
        assert_eq!(
            saves.load(Ordering::SeqCst),
            1,
            "re-selecting the saved preset after an error must still allow retry"
        );
    }
}
