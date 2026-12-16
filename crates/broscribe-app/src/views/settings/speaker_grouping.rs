use std::time::Duration;

use crate::ui::kit::Input;
use broscribe_core::config::{Config, SpeakerGrouping, SpeakerGroupingPreset};
use gpui::component::input::{InputEvent, InputState};

use super::{
    ChoiceGroup, SettingsView, core_user_text, error_line, kit, muted, try_update_config_cause,
};
use gpui::component::ActiveTheme as _;
use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, AppContext as _, Context, Entity, FocusHandle, InteractiveElement as _, IntoElement,
    KeyDownEvent, ParentElement as _, Styled as _, Subscription, Task, Window, div, rems,
};

use crate::ui::format::threshold_percent;

const CONTROL: &str = "speaker-grouping";
const AUTOSAVE_DEBOUNCE: Duration = Duration::from_millis(400);

pub(super) struct SpeakerGroupingEditor {
    model: String,
    saved: SpeakerGrouping,
    custom_open: bool,
    custom_focus: FocusHandle,
    suggest: Entity<InputState>,
    automatic: Entity<InputState>,
    debounce: Option<Task<()>>,
    debounce_generation: u64,
    pending_save: Option<SpeakerGrouping>,
    last_dispatched: Option<SpeakerGrouping>,
}

impl SpeakerGroupingEditor {
    pub(super) fn new(config: &Config, window: &mut Window, cx: &mut App) -> Self {
        let model = config.profile.speaker_embedding.clone();
        let saved = config.speaker_grouping(&model);
        let suggest = cx.new(|cx| InputState::new(window, cx).default_value(percent(saved.merge)));
        let automatic =
            cx.new(|cx| InputState::new(window, cx).default_value(percent(saved.auto_merge)));
        Self {
            model,
            saved,
            custom_open: saved.preset == SpeakerGroupingPreset::Custom,
            custom_focus: cx.focus_handle(),
            suggest,
            automatic,
            debounce: None,
            debounce_generation: 0,
            pending_save: None,
            last_dispatched: None,
        }
    }

    pub(super) fn subscribe(
        &self,
        window: &Window,
        cx: &mut Context<SettingsView>,
    ) -> [Subscription; 2] {
        [&self.suggest, &self.automatic].map(|input| {
            cx.subscribe_in(input, window, |view, _, event, _, cx| match event {
                InputEvent::PressEnter { .. } | InputEvent::Blur => {
                    view.flush_custom_speaker_grouping(cx)
                }
                InputEvent::Change => view.schedule_custom_speaker_grouping_save(cx),
                _ => {}
            })
        })
    }

    pub(super) fn sync(
        &mut self,
        model: String,
        saved: SpeakerGrouping,
        window: &mut Window,
        cx: &mut Context<SettingsView>,
    ) {
        if self.model != model {
            self.debounce_generation += 1;
            self.debounce = None;
            self.pending_save = None;
            self.last_dispatched = None;
            self.model = model;
            self.saved = saved;
            self.reset(window, cx);
            return;
        }
        if self.saved == saved {
            return;
        }
        let has_local_draft = self.debounce.is_some()
            || self.pending_save.is_some()
            || (self.custom_open
                && self
                    .custom(cx)
                    .ok()
                    .is_some_and(|draft| draft != self.saved && draft != saved));
        self.saved = saved;
        if !has_local_draft {
            self.reset(window, cx);
        }
    }

    fn reset(&mut self, window: &mut Window, cx: &mut Context<SettingsView>) {
        self.custom_open = self.saved.preset == SpeakerGroupingPreset::Custom;
        self.suggest.update(cx, |input, cx| {
            input.set_value(percent(self.saved.merge), window, cx)
        });
        self.automatic.update(cx, |input, cx| {
            input.set_value(percent(self.saved.auto_merge), window, cx);
        });
    }

    fn custom(&self, cx: &App) -> Result<SpeakerGrouping, String> {
        SpeakerGrouping::custom(
            parse_percent(&self.suggest.read(cx).value(), "Suggest duplicates")?,
            parse_percent(&self.automatic.read(cx).value(), "Merge automatically")?,
        )
        .map_err(|err| core_user_text(&err))
    }
}

pub(super) fn percent(score: Option<f32>) -> String {
    score.map_or_else(String::new, |value| (value * 100.0).to_string())
}

pub(super) fn parse_percent(input: &str, label: &str) -> Result<Option<f32>, String> {
    let input = input.trim();
    if input.is_empty() {
        return Ok(None);
    }
    input
        .trim_end_matches('%')
        .trim_end()
        .replace(',', ".")
        .parse()
        .map(Some)
        .map_err(|_| format!("Enter a percentage from 0 to 100 for {label}."))
}

impl SettingsView {
    fn cancel_speaker_grouping_debounce(&mut self) {
        self.speaker_grouping.debounce_generation += 1;
        self.speaker_grouping.debounce = None;
    }

    pub(super) fn flush_or_cancel_speaker_grouping_debounce(&mut self, cx: &mut Context<Self>) {
        if self.speaker_grouping.debounce.is_some() {
            self.flush_custom_speaker_grouping(cx);
        } else {
            self.cancel_speaker_grouping_debounce();
        }
    }

    fn schedule_custom_speaker_grouping_save(&mut self, cx: &mut Context<Self>) {
        self.cancel_speaker_grouping_debounce();
        cx.notify();
        if !self.speaker_grouping.custom_open {
            return;
        }
        let Ok(grouping) = self.speaker_grouping.custom(cx) else {
            return;
        };
        if grouping == self.speaker_grouping.saved
            || self.speaker_grouping.last_dispatched == Some(grouping)
        {
            return;
        }
        let generation = self.speaker_grouping.debounce_generation;
        self.speaker_grouping.debounce = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(AUTOSAVE_DEBOUNCE).await;
            let _ = this.update(cx, |view, cx| {
                if view.speaker_grouping.debounce_generation == generation {
                    view.speaker_grouping.debounce = None;
                    view.flush_custom_speaker_grouping(cx);
                }
            });
        }));
    }

    fn flush_custom_speaker_grouping(&mut self, cx: &mut Context<Self>) {
        self.cancel_speaker_grouping_debounce();
        if !self.speaker_grouping.custom_open {
            return;
        }
        let Ok(grouping) = self.speaker_grouping.custom(cx) else {
            return;
        };
        if self.saving.contains(CONTROL) {
            if self.speaker_grouping.last_dispatched == Some(grouping) {
                self.speaker_grouping.pending_save = None;
            } else {
                self.speaker_grouping.pending_save = Some(grouping);
            }
            return;
        }
        if grouping == self.speaker_grouping.saved {
            return;
        }
        self.dispatch_speaker_grouping_save(grouping, cx);
    }

    fn save_speaker_grouping(&mut self, grouping: SpeakerGrouping, cx: &mut Context<Self>) {
        self.cancel_speaker_grouping_debounce();
        if self.saving.contains(CONTROL) {
            if self.speaker_grouping.last_dispatched == Some(grouping) {
                self.speaker_grouping.pending_save = None;
            } else {
                self.speaker_grouping.pending_save = Some(grouping);
            }
            return;
        }
        if grouping == self.speaker_grouping.saved {
            return;
        }
        self.dispatch_speaker_grouping_save(grouping, cx);
    }

    fn dispatch_speaker_grouping_save(
        &mut self,
        grouping: SpeakerGrouping,
        cx: &mut Context<Self>,
    ) {
        if !self.begin_save(CONTROL, cx) {
            self.speaker_grouping.pending_save = Some(grouping);
            return;
        }
        let model = self.speaker_grouping.model.clone();
        let state_model = model.clone();
        self.speaker_grouping.last_dispatched = Some(grouping);
        let task = try_update_config_cause(
            &self.state,
            move |config| {
                config.set_speaker_grouping(&state_model, grouping);
                Ok(())
            },
            cx,
        );
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.speaker_grouping.last_dispatched = None;
                this.finish_save_cause(CONTROL, result, cx);
                if let Some(next) = this.speaker_grouping.pending_save.take()
                    && this.speaker_grouping.model == model
                    && next != this.speaker_grouping.saved
                {
                    this.dispatch_speaker_grouping_save(next, cx);
                }
            });
        })
        .detach();
    }

    fn cancel_custom_speaker_grouping(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_speaker_grouping_debounce();
        self.speaker_grouping.pending_save = None;
        if !self.saving.contains(CONTROL) {
            self.speaker_grouping.last_dispatched = None;
        }
        let editor = &mut self.speaker_grouping;
        editor.reset(window, cx);
        editor.custom_focus.focus(window, cx);
        self.setting_notices.remove(CONTROL);
        self.localized_notices.remove(CONTROL);
        cx.notify();
    }

    pub(super) fn render_speaker_grouping(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let editor = &self.speaker_grouping;
        let effective = editor
            .pending_save
            .or(editor.last_dispatched)
            .unwrap_or(editor.saved);
        let selected = if editor.custom_open {
            SpeakerGroupingPreset::Custom
        } else {
            effective.preset
        };
        let mut choices =
            ChoiceGroup::new(kit::choice_row(), CONTROL, "Speaker grouping").segmented();
        for (id, label, grouping) in [
            (
                "speaker-grouping-standard",
                "Standard",
                SpeakerGrouping::STANDARD,
            ),
            (
                "speaker-grouping-conservative",
                "Conservative",
                SpeakerGrouping::CONSERVATIVE,
            ),
        ] {
            choices = choices.option(kit::radio_option(
                id,
                label,
                selected == grouping.preset,
                true,
                cx,
                move |view, window, cx| {
                    view.speaker_grouping.custom_open = false;
                    if view.speaker_grouping.saved == grouping {
                        view.speaker_grouping.reset(window, cx);
                    }
                    view.save_speaker_grouping(grouping, cx);
                },
            ));
        }
        choices = choices.option(
            kit::radio_option(
                "speaker-grouping-custom",
                "Custom",
                selected == SpeakerGroupingPreset::Custom,
                true,
                cx,
                |view, _, cx| {
                    view.speaker_grouping.custom_open = true;
                    view.setting_notices.remove(CONTROL);
                    view.localized_notices.remove(CONTROL);
                    cx.notify();
                },
            )
            .track_focus(&editor.custom_focus),
        );

        let preset_summary = match selected {
            SpeakerGroupingPreset::Standard => {
                let suggestion =
                    threshold_percent(SpeakerGrouping::STANDARD.merge.expect("preset suggestion"));
                let automatic = threshold_percent(
                    SpeakerGrouping::STANDARD
                        .auto_merge
                        .expect("preset automatic merge"),
                );
                format!(
                    "Standard · suggest at {suggestion}, merge at {automatic}. Controls when two similar voices in the same meeting are suggested as duplicates or merged after processing."
                )
            }
            SpeakerGroupingPreset::Conservative => {
                let suggestion = threshold_percent(
                    SpeakerGrouping::CONSERVATIVE
                        .merge
                        .expect("preset suggestion"),
                );
                let automatic = threshold_percent(
                    SpeakerGrouping::CONSERVATIVE
                        .auto_merge
                        .expect("preset automatic merge"),
                );
                format!(
                    "Conservative · suggest at {suggestion}, merge at {automatic}. Controls when two similar voices in the same meeting are suggested as duplicates or merged after processing."
                )
            }
            SpeakerGroupingPreset::Custom => {
                "Controls when two similar voices in the same meeting are suggested as duplicates or merged after processing.".to_owned()
            }
        };

        kit::field_heading(
            "settings-speaker-grouping-title",
            "Speaker grouping",
            Some(("settings-speaker-grouping-note".into(), preset_summary.into())),
            |_| choices,
            cx,
        )
        .when(editor.custom_open, |section| {
            let custom = editor.custom(cx);
            let fields = [
                ("speaker-grouping-suggest-label", "Suggest duplicates (%)", &editor.suggest),
                ("speaker-grouping-auto-label", "Merge automatically (%)", &editor.automatic),
            ];
            section.child(
                kit::stack()
                    .id("speaker-grouping-editor")
                    .on_key_down(cx.listener(|view, event: &KeyDownEvent, window, cx| {
                        if event.keystroke.key == "escape" && !event.keystroke.modifiers.modified() {
                            view.cancel_custom_speaker_grouping(window, cx);
                            cx.stop_propagation();
                        }
                    }))
                    .rounded_md()
                    .border_1()
                    .border_color(cx.theme().border)
                    .p_3()
                    .child(muted(
                        "speaker-grouping-custom-help",
                        "Changes save automatically. Lower percentages include more pairs. Enter 0 to 100, or leave blank to turn off.",
                        cx,
                    ))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap(kit::SPACE_4)
                            .children(fields.into_iter().map(|(id, label, input)| {
                                kit::field(
                                    id,
                                    label,
                                    None,
                                    |label| {
                                        div()
                                            .w(rems(8.))
                                            .max_w_full()
                                            .child(Input::new(input).aria_label(label))
                                    },
                                    cx,
                                )
                            })),
                    )
                    .when_some(custom.err(), |panel, error| {
                        panel.child(error_line("speaker-grouping-validation", error, cx))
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
    fn custom_draft_escape_restores_settings_and_radio_focus(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let mut initial = Config::default();
        let model = initial.profile.speaker_embedding.clone();
        initial.set_speaker_grouping(&model, SpeakerGrouping::STANDARD);
        let cli = synthetic_cli(dir.path());
        let (state, view, visual) = settings_root_window_with(cx, dir.path(), initial, cli);
        visual.update(|window, cx| {
            view.update(cx, |view, cx| {
                view.set_page(SettingsPage::SpeechAndVoices, window, cx);
                view.speaker_grouping.custom_open = true;
                view.speaker_grouping.suggest.update(cx, |input, cx| {
                    input.set_value("65", window, cx);
                });
                cx.notify();
            });
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            window.draw(cx).clear(cx);
            let input = &view.read(cx).speaker_grouping.suggest;
            input.focus_handle(cx).focus(window, cx);
        });
        visual.simulate_keystrokes("escape");
        visual.run_until_parked();
        visual.update(|window, cx| {
            let editor = &view.read(cx).speaker_grouping;
            assert!(!editor.custom_open);
            assert!(editor.custom_focus.is_focused(window));
            assert_eq!(&*editor.suggest.read(cx).value(), "50");
            let data_dir = &state.read(cx).paths().data_dir;
            assert_eq!(
                Config::load(data_dir).unwrap().speaker_grouping(&model),
                SpeakerGrouping::STANDARD
            );
        });
    }

    fn custom_open_in_speech_and_voices(
        cx: &mut TestAppContext,
        initial_grouping: SpeakerGrouping,
    ) -> (
        tempfile::TempDir,
        String,
        Entity<crate::state::AppState>,
        Entity<SettingsView>,
        &mut gpui::VisualTestContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let mut initial = Config::default();
        let model = initial.profile.speaker_embedding.clone();
        initial.set_speaker_grouping(&model, initial_grouping);
        let cli = synthetic_cli(dir.path());
        let (state, view, visual) = settings_root_window_with(cx, dir.path(), initial, cli);
        visual.simulate_resize(gpui::size(gpui::px(1200.), gpui::px(1400.)));
        visual.update(|window, cx| {
            view.update(cx, |view, cx| {
                view.set_page(SettingsPage::SpeechAndVoices, window, cx);
                view.speaker_grouping.custom_open = true;
                cx.notify();
            });
        });
        visual.run_until_parked();
        (dir, model, state, view, visual)
    }

    #[gpui::test]
    fn custom_debounced_autosave_waits_400ms_and_omits_save_cancel_buttons(
        cx: &mut TestAppContext,
    ) {
        let (_dir, model, state, view, visual) =
            custom_open_in_speech_and_voices(cx, SpeakerGrouping::STANDARD);
        visual.update(|window, cx| {
            view.update(cx, |view, cx| {
                view.speaker_naming.custom_open = true;
                cx.notify();
            });
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(tree.all("speaker-grouping-save").is_empty());
            assert!(tree.all("speaker-grouping-cancel").is_empty());
            tree.find("speaker-naming-save");
            tree.find("speaker-naming-cancel");

            let suggest = view.read(cx).speaker_grouping.suggest.clone();
            suggest.focus_handle(cx).focus(window, cx);
            suggest.update(cx, |input, cx| input.set_value("", window, cx));
        });
        super::super::tests::draw_twice(visual);
        visual.simulate_input("65");
        visual.run_until_parked();

        visual.update(|_, cx| {
            let data_dir = &state.read(cx).paths().data_dir;
            assert_eq!(
                Config::load(data_dir).unwrap().speaker_grouping(&model),
                SpeakerGrouping::STANDARD,
                "must not write before 400 ms debounce"
            );
        });

        visual.executor().advance_clock(AUTOSAVE_DEBOUNCE);
        visual.run_until_parked();
        visual.update(|_, cx| {
            let data_dir = &state.read(cx).paths().data_dir;
            assert_eq!(
                Config::load(data_dir).unwrap().speaker_grouping(&model),
                SpeakerGrouping::custom(Some(65.0), Some(80.0)).unwrap()
            );
        });
    }

    #[gpui::test]
    fn custom_press_enter_and_blur_flush_immediately_without_waiting_400ms(
        cx: &mut TestAppContext,
    ) {
        let (_dir, model, state, view, visual) =
            custom_open_in_speech_and_voices(cx, SpeakerGrouping::STANDARD);
        visual.update(|window, cx| {
            let suggest = view.read(cx).speaker_grouping.suggest.clone();
            suggest.focus_handle(cx).focus(window, cx);
            suggest.update(cx, |input, cx| input.set_value("", window, cx));
        });
        super::super::tests::draw_twice(visual);
        visual.simulate_input("62");
        visual.simulate_keystrokes("enter");
        visual.run_until_parked();
        visual.update(|window, cx| {
            let data_dir = &state.read(cx).paths().data_dir;
            assert_eq!(
                Config::load(data_dir).unwrap().speaker_grouping(&model),
                SpeakerGrouping::custom(Some(62.0), Some(80.0)).unwrap(),
                "PressEnter should flush immediately without advancing clock"
            );

            let automatic = view.read(cx).speaker_grouping.automatic.clone();
            automatic.update(cx, |input, cx| {
                input.set_value("88", window, cx);
                cx.emit(InputEvent::Blur);
            });
        });
        visual.run_until_parked();
        visual.update(|_, cx| {
            let data_dir = &state.read(cx).paths().data_dir;
            assert_eq!(
                Config::load(data_dir).unwrap().speaker_grouping(&model),
                SpeakerGrouping::custom(Some(62.0), Some(88.0)).unwrap(),
                "Blur should flush immediately without advancing clock"
            );
        });
    }

    #[gpui::test]
    fn invalid_custom_draft_shows_validation_and_never_writes_after_400ms(cx: &mut TestAppContext) {
        let (_dir, model, state, view, visual) =
            custom_open_in_speech_and_voices(cx, SpeakerGrouping::STANDARD);
        visual.update(|window, cx| {
            let suggest = view.read(cx).speaker_grouping.suggest.clone();
            suggest.update(cx, |input, cx| input.set_value("95", window, cx));
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.nodes[tree.find("speaker-grouping-validation")].role,
                "Alert"
            );
        });
        visual.executor().advance_clock(Duration::from_millis(500));
        visual.run_until_parked();
        visual.update(|_, cx| {
            let data_dir = &state.read(cx).paths().data_dir;
            assert_eq!(
                Config::load(data_dir).unwrap().speaker_grouping(&model),
                SpeakerGrouping::STANDARD
            );
        });
    }

    #[gpui::test]
    fn selecting_preset_cancels_pending_debounce(cx: &mut TestAppContext) {
        let (_dir, model, state, view, visual) =
            custom_open_in_speech_and_voices(cx, SpeakerGrouping::STANDARD);
        visual.update(|window, cx| {
            view.read(cx)
                .page_scroll
                .scroll_to_top_of_item(super::super::SpeechAndVoicesCard::Speakers.scroll_index());
            window.refresh();
            let suggest = view.read(cx).speaker_grouping.suggest.clone();
            suggest.focus_handle(cx).focus(window, cx);
            suggest.update(cx, |input, cx| input.set_value("", window, cx));
        });
        super::super::tests::draw_twice(visual);
        visual.simulate_input("65");
        visual.run_until_parked();
        crate::ui::kit::dialog_gate::click(
            visual,
            "speaker-grouping-conservative",
            gpui::Role::RadioButton,
        );
        visual.executor().advance_clock(Duration::from_millis(500));
        visual.run_until_parked();
        visual.update(|_, cx| {
            let data_dir = &state.read(cx).paths().data_dir;
            assert_eq!(
                Config::load(data_dir).unwrap().speaker_grouping(&model),
                SpeakerGrouping::CONSERVATIVE
            );
        });
    }
}
