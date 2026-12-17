use crate::ui::kit::Input;
use broscribe_core::config::{Config, SpeakerNaming, SpeakerNamingPreset};
use gpui::component::ActiveTheme as _;
use gpui::component::input::{InputEvent, InputState};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, AppContext as _, Context, Entity, FocusHandle, InteractiveElement as _, IntoElement,
    KeyDownEvent, ParentElement as _, Styled as _, Subscription, Window, div, rems,
};

use super::{
    ChoiceGroup, SettingsView, args, core_user_text_in, error_line, failure_text, kit, muted,
    reload_config,
    speaker_grouping::{parse_threshold, percent},
};
use crate::i18n::{self, Key};
use crate::jobs::ChildKind;
use crate::ui::format::threshold_percent;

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

fn parse_percent(input: &str, label: &str) -> Result<Option<f32>, String> {
    parse_threshold(input).map_err(|()| format!("Enter a percentage from 0 to 100 for {label}."))
}

impl SpeakerNamingEditor {
    pub(super) fn new(config: &Config, window: &mut Window, cx: &mut App) -> Self {
        let model = config.profile.speaker_embedding.clone();
        let saved = config.speaker_naming(&model);
        let automatic =
            cx.new(|cx| InputState::new(window, cx).default_value(percent(saved.auto_name)));
        let suggest =
            cx.new(|cx| InputState::new(window, cx).default_value(percent(saved.suggest)));
        let lead = cx.new(|cx| InputState::new(window, cx).default_value(percent(saved.margin)));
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
        for (field, score) in [
            (&self.automatic, self.saved.auto_name),
            (&self.suggest, self.saved.suggest),
            (&self.lead, self.saved.margin),
        ] {
            field.update(cx, |input, cx| input.set_value(percent(score), window, cx));
        }
    }

    fn custom(&self, cx: &App) -> Result<SpeakerNaming, String> {
        SpeakerNaming::custom(
            parse_percent(&self.automatic.read(cx).value(), "Name automatically at")?,
            parse_percent(&self.suggest.read(cx).value(), "Suggest at")?,
            parse_percent(&self.lead.read(cx).value(), "Minimum lead")?,
        )
        .map_err(|err| core_user_text_in(i18n::locale(cx), &err))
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
                view.finish_save(
                    CONTROL,
                    result.map(|_| ()).map_err(|err| {
                        failure_text(
                            i18n::t(Key::FeedbackSettingsSpeakerNaming, cx),
                            &err.user_text_in(i18n::locale(cx)),
                            "",
                        )
                    }),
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
        let editor = &self.speaker_naming;
        let busy = self.saving.contains(CONTROL);
        let selected = if editor.custom_open {
            SpeakerNamingPreset::Custom
        } else {
            editor.saved.preset
        };
        let mut choices = ChoiceGroup::new(kit::stack(), CONTROL, "Speaker naming");
        for (id, label, preset) in [
            (
                "speaker-naming-standard",
                "Standard",
                SpeakerNamingPreset::Standard,
            ),
            (
                "speaker-naming-conservative",
                "Conservative",
                SpeakerNamingPreset::Conservative,
            ),
        ] {
            let Some(naming) = SpeakerNaming::named(&editor.model, preset) else {
                continue;
            };
            let automatic = threshold_percent(naming.auto_name.expect("preset automatic naming"));
            let suggest = threshold_percent(naming.suggest.expect("preset suggestion"));
            let lead = threshold_percent(naming.margin.expect("preset minimum lead"));
            let facts = format!(
                "Name automatically at {automatic}, suggest at {suggest}, minimum lead {lead}"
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
                        }
                        view.save_speaker_naming(naming, cx);
                    },
                )
                .accessibility_label(format!("{label} · {}", facts.to_lowercase()))
                .details(muted(format!("{id}-details"), facts, cx)),
            );
        }
        choices = choices.option(
            kit::radio_option(
                "speaker-naming-custom",
                "Custom",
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
            "Speaker naming",
            Some((
                "settings-speaker-naming-note".into(),
                "Controls when BroScribe names a matching voice or suggests a person. Changing it rechecks saved meetings.".into(),
            )),
            |_| choices,
            cx,
        )
        .when(editor.custom_open, |section| {
            let custom = editor.custom(cx);
            let fields = [
                ("speaker-naming-auto-label", "Name automatically at (%)", &editor.automatic),
                ("speaker-naming-suggest-label", "Suggest at (%)", &editor.suggest),
                ("speaker-naming-lead-label", "Minimum lead (%)", &editor.lead),
            ];
            section.child(
                kit::stack()
                    .id("speaker-naming-editor")
                    .on_key_down(cx.listener(|view, event: &KeyDownEvent, window, cx| {
                        if event.keystroke.key == "escape" && !event.keystroke.modifiers.modified() {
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
                        "Enter 0 to 100. Leave a field blank for no automatic names, no suggestion floor, or no required lead, respectively.",
                        cx,
                    ))
                    .children(fields.into_iter().map(|(id, label, input)| {
                        kit::field(
                            id,
                            label,
                            None,
                            |label| div().w_full().max_w(rems(10.)).child(Input::new(input).aria_label(label).disabled(busy)),
                            cx,
                        )
                    }))
                    .child(div().flex().flex_wrap().gap(kit::CONTROL_GAP)
                        .child(kit::button(
                            "speaker-naming-save",
                            "Save thresholds",
                            !busy && custom.is_ok(),
                            cx,
                            |view: &mut SettingsView, _, cx| view.save_custom_speaker_naming(cx),
                        ))
                        .child(kit::button(
                            "speaker-naming-cancel",
                            "Cancel edits",
                            !busy,
                            cx,
                            SettingsView::cancel_custom_speaker_naming,
                        ))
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
    use crate::state::SettingsPage;
    use gpui::{Focusable as _, TestAppContext};

    #[gpui::test]
    fn custom_naming_validates_and_escape_restores_the_active_preset(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let cli = synthetic_cli(dir.path());
        let (_, view, visual) = settings_root_window_with(cx, dir.path(), Config::default(), cli);
        visual.update(|window, cx| {
            view.update(cx, |view, cx| {
                view.set_page(SettingsPage::SpeechAndVoices, window, cx);
                view.speaker_naming.custom_open = true;
                view.speaker_naming.suggest.update(cx, |input, cx| {
                    input.set_value("91", window, cx);
                });
                assert!(view.speaker_naming.custom(cx).is_err());
                cx.notify();
            });
        });
        visual.run_until_parked();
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
}
