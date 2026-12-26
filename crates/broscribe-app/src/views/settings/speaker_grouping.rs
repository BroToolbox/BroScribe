use std::collections::BTreeMap;
use std::time::Duration;

use crate::i18n::{self, Key, Locale};
use crate::ui::kit::{Input, StatusKind};
use broscribe_core::config::{Config, SpeakerGrouping, SpeakerGroupingPreset};
use gpui::component::input::{InputEvent, InputState};

use super::{
    ChoiceGroup, SPEAKER_GROUPING_CONTROL as CONTROL, SettingsView, core_user_text_in, kit, muted,
    try_update_config_cause,
};
use gpui::component::ActiveTheme as _;
use gpui::component::Sizable as _;
use gpui::component::button::ButtonVariants as _;
use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, AppContext as _, Context, Entity, FocusHandle, Focusable as _, InteractiveElement as _,
    IntoElement, KeyDownEvent, ParentElement as _, Styled as _, Subscription, Task, Window, div,
    rems,
};

use crate::ui::format::threshold_percent_in;

const AUTOSAVE_DEBOUNCE: Duration = Duration::from_millis(400);

pub(super) struct SpeakerGroupingEditor {
    model: String,
    saved: SpeakerGrouping,
    custom_open: bool,
    standard_focus: FocusHandle,
    conservative_focus: FocusHandle,
    custom_focus: FocusHandle,
    suggest: Entity<InputState>,
    automatic: Entity<InputState>,
    debounce: Option<Task<()>>,
    debounce_generation: u64,
    draft_revision: u64,
    in_flight_model: Option<String>,
    in_flight_revision: Option<u64>,
    pending_saves: BTreeMap<String, (SpeakerGrouping, u64)>,
    last_dispatched: Option<SpeakerGrouping>,
    drain_error: Option<super::setup::SetupCause>,
    unresolved_failure: bool,
    failed_revision: Option<u64>,
}

impl SpeakerGroupingEditor {
    pub(super) fn new(config: &Config, window: &mut Window, cx: &mut App) -> Self {
        let model = config.profile.speaker_embedding.clone();
        let saved = config.speaker_grouping(&model);
        let locale = i18n::locale(cx);
        let suggest =
            cx.new(|cx| InputState::new(window, cx).default_value(percent_in(locale, saved.merge)));
        let automatic = cx.new(|cx| {
            InputState::new(window, cx).default_value(percent_in(locale, saved.auto_merge))
        });
        Self {
            model,
            saved,
            custom_open: saved.preset == SpeakerGroupingPreset::Custom,
            standard_focus: cx.focus_handle(),
            conservative_focus: cx.focus_handle(),
            custom_focus: cx.focus_handle(),
            suggest,
            automatic,
            debounce: None,
            debounce_generation: 0,
            draft_revision: 0,
            in_flight_model: None,
            in_flight_revision: None,
            pending_saves: BTreeMap::new(),
            last_dispatched: None,
            drain_error: None,
            unresolved_failure: false,
            failed_revision: None,
        }
    }

    pub(super) fn subscribe(
        &self,
        window: &Window,
        cx: &mut Context<SettingsView>,
    ) -> [Subscription; 2] {
        [&self.suggest, &self.automatic].map(|input| {
            cx.subscribe_in(input, window, |view, _, event, _, cx| match event {
                InputEvent::PressEnter { .. } => view.flush_custom_speaker_grouping(cx),
                InputEvent::Blur => view.flush_custom_speaker_grouping_on_blur(cx),
                InputEvent::Change => view.schedule_custom_speaker_grouping_save(cx),
                _ => {}
            })
        })
    }

    fn same_model_in_flight(&self) -> bool {
        self.in_flight_model.as_deref() == Some(self.model.as_str())
    }

    pub(super) fn sync(
        &mut self,
        model: String,
        saved: SpeakerGrouping,
        window: &mut Window,
        cx: &mut Context<SettingsView>,
    ) {
        let locale = i18n::locale(cx);
        if self.model != model {
            self.debounce_generation += 1;
            self.debounce = None;
            self.draft_revision += 1;
            self.failed_revision = None;
            self.model = model;
            self.saved = saved;
            self.reset(window, cx);
            return;
        }
        if self.saved == saved {
            return;
        }
        let same_model_in_flight = self.same_model_in_flight();
        let has_pending_for_model = self.pending_saves.contains_key(&self.model);
        let has_local_draft = self.debounce.is_some()
            || has_pending_for_model
            || (same_model_in_flight
                && (self
                    .last_dispatched
                    .is_some_and(|dispatched| dispatched != saved)
                    || self
                        .in_flight_revision
                        .is_some_and(|revision| revision < self.draft_revision)))
            || (self.custom_open
                && self
                    .custom(locale, cx)
                    .map_or(true, |draft| draft != self.saved && draft != saved));
        self.saved = saved;
        if !has_local_draft {
            self.sync_inputs(window, cx);
        }
    }

    fn sync_inputs(&mut self, window: &mut Window, cx: &mut Context<SettingsView>) {
        let locale = i18n::locale(cx);
        self.custom_open = self.saved.preset == SpeakerGroupingPreset::Custom;
        sync_threshold_field(
            &self.suggest,
            self.custom_open,
            locale,
            self.saved.merge,
            window,
            cx,
        );
        sync_threshold_field(
            &self.automatic,
            self.custom_open,
            locale,
            self.saved.auto_merge,
            window,
            cx,
        );
    }

    fn reset(&mut self, window: &mut Window, cx: &mut Context<SettingsView>) {
        let locale = i18n::locale(cx);
        self.custom_open = self.saved.preset == SpeakerGroupingPreset::Custom;
        self.suggest.update(cx, |input, cx| {
            input.set_value(percent_in(locale, self.saved.merge), window, cx)
        });
        self.automatic.update(cx, |input, cx| {
            input.set_value(percent_in(locale, self.saved.auto_merge), window, cx);
        });
    }

    pub(super) fn refresh_locale(&mut self, window: &mut Window, cx: &mut Context<SettingsView>) {
        if self.debounce.is_some()
            || self.pending_saves.contains_key(&self.model)
            || self.same_model_in_flight()
        {
            return;
        }
        if !self.custom_open
            || (is_unedited_value(&self.suggest.read(cx).value(), self.saved.merge)
                && is_unedited_value(&self.automatic.read(cx).value(), self.saved.auto_merge))
        {
            let locale = i18n::locale(cx);
            self.suggest.update(cx, |input, cx| {
                input.set_value(percent_in(locale, self.saved.merge), window, cx)
            });
            self.automatic.update(cx, |input, cx| {
                input.set_value(percent_in(locale, self.saved.auto_merge), window, cx);
            });
        }
    }

    fn custom(&self, locale: Locale, cx: &App) -> Result<SpeakerGrouping, String> {
        let suggest = parse_percent(
            locale,
            &self.suggest.read(cx).value(),
            Key::SettingsSpeechGroupingSuggestName,
        )?;
        let automatic = parse_percent(
            locale,
            &self.automatic.read(cx).value(),
            Key::SettingsSpeechGroupingAutoName,
        )?;
        if let (Some(suggest_value), Some(auto_value)) = (suggest, automatic)
            && auto_value < suggest_value
        {
            return Err(i18n::t_in(locale, Key::SettingsSpeechGroupingOrderError).to_owned());
        }
        SpeakerGrouping::custom(suggest, automatic).map_err(|err| core_user_text_in(locale, &err))
    }
}

pub(super) fn percent(score: Option<f32>) -> String {
    score.map_or_else(String::new, |value| (value * 100.0).to_string())
}

pub(super) fn percent_in(locale: Locale, score: Option<f32>) -> String {
    let raw = percent(score);
    match locale {
        Locale::EnUs => raw,
        Locale::PtBr | Locale::FrFr => raw.replace('.', ","),
    }
}

pub(super) fn is_unedited_value(current: &str, saved: Option<f32>) -> bool {
    let dot = percent(saved);
    current == dot || current == dot.replace('.', ",")
}

fn parsed_score(input: &str) -> Option<Option<f32>> {
    parse_threshold(input)
        .ok()
        .map(|percent| percent.map(|value| value / 100.0))
}

fn sync_threshold_field(
    field: &Entity<InputState>,
    custom_open: bool,
    locale: Locale,
    saved: Option<f32>,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) {
    let target = percent_in(locale, saved);
    let current = field.read(cx).value();
    let keep_focused_raw = custom_open
        && field.focus_handle(cx).is_focused(window)
        && parsed_score(&current) == Some(saved);
    if !keep_focused_raw && current.as_ref() != target.as_str() {
        field.update(cx, |input, cx| input.set_value(target, window, cx));
    }
}

pub(super) fn parse_threshold(input: &str) -> std::result::Result<Option<f32>, ()> {
    let input = input.trim();
    if input.is_empty() {
        return Ok(None);
    }
    let parsed: f32 = input
        .trim_end_matches('%')
        .trim_end()
        .replace(',', ".")
        .parse()
        .map_err(|_| ())?;
    if !parsed.is_finite() || !(0.0..=100.0).contains(&parsed) {
        return Err(());
    }
    Ok(Some(parsed))
}

pub(super) fn parse_percent(
    locale: Locale,
    input: &str,
    field_key: Key,
) -> Result<Option<f32>, String> {
    parse_threshold(input).map_err(|()| {
        i18n::fmt_in(
            locale,
            Key::SettingsSpeechGroupingPercentError,
            &[("field", i18n::t_in(locale, field_key))],
        )
    })
}

impl SettingsView {
    pub(super) fn speaker_grouping_busy(&self) -> bool {
        self.saving.contains(CONTROL)
            || self.speaker_grouping.debounce.is_some()
            || !self.speaker_grouping.pending_saves.is_empty()
    }

    pub(super) fn speaker_grouping_has_unresolved_failure(&self) -> bool {
        self.speaker_grouping.unresolved_failure
    }

    pub(super) fn sync_speaker_grouping(
        &mut self,
        model: String,
        saved: SpeakerGrouping,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let model_changed = self.speaker_grouping.model != model;
        if model_changed {
            self.flush_or_cancel_speaker_grouping_debounce(cx);
        }
        self.speaker_grouping.sync(model, saved, window, cx);
        if model_changed {
            self.clear_speaker_grouping_unresolved_failure(cx);
        }
    }

    fn clear_speaker_grouping_failure_state(&mut self) {
        self.speaker_grouping.unresolved_failure = false;
        self.speaker_grouping.failed_revision = None;
        if !self.saving.contains(CONTROL) {
            self.speaker_grouping.drain_error = None;
        }
        self.setting_notices.remove(CONTROL);
    }

    pub(super) fn clear_speaker_grouping_unresolved_failure(&mut self, cx: &mut Context<Self>) {
        if !self.speaker_grouping.unresolved_failure
            && self.speaker_grouping.drain_error.is_none()
            && !self.setting_notices.contains_key(CONTROL)
        {
            return;
        }
        self.clear_speaker_grouping_failure_state();
        if !self.speaker_grouping_busy() {
            self.maybe_switch_library(cx);
        }
        cx.notify();
    }

    pub(super) fn discard_speaker_grouping_failure_and_draft(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let had_failure = self.speaker_grouping.unresolved_failure
            || self.speaker_grouping.drain_error.is_some()
            || self.setting_notices.contains_key(CONTROL);
        if had_failure {
            self.clear_speaker_grouping_failure_state();
        }
        if !self.speaker_grouping_busy() {
            let (model, saved) = {
                let config = self.state.read(cx).config();
                let model = config.profile.speaker_embedding.clone();
                let saved = config.speaker_grouping(&model);
                (model, saved)
            };
            let locale = i18n::locale(cx);
            let needs_reset = had_failure
                || self.speaker_grouping.model != model
                || self.speaker_grouping.saved != saved
                || self.speaker_grouping.custom_open
                    != (saved.preset == SpeakerGroupingPreset::Custom)
                || self.speaker_grouping.suggest.read(cx).value().as_ref()
                    != percent_in(locale, saved.merge).as_str()
                || self.speaker_grouping.automatic.read(cx).value().as_ref()
                    != percent_in(locale, saved.auto_merge).as_str();
            if needs_reset {
                self.speaker_grouping.draft_revision += 1;
                self.speaker_grouping.model = model;
                self.speaker_grouping.saved = saved;
                self.speaker_grouping.reset(window, cx);
            }
            if had_failure {
                self.maybe_switch_library(cx);
            }
            if had_failure || needs_reset {
                cx.notify();
            }
        } else if had_failure {
            cx.notify();
        }
    }

    pub(super) fn defer_exit_if_speaker_grouping_saving(
        &mut self,
        window: &mut Window,
        _cx: &mut Context<Self>,
        on_resolved: super::SettingsExit,
    ) -> bool {
        if self.saving.contains(CONTROL) || !self.speaker_grouping.pending_saves.is_empty() {
            self.exit_on_speaker_grouping_save = Some((window.window_handle(), on_resolved));
            return false;
        }
        true
    }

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
        self.speaker_grouping.draft_revision += 1;
        self.speaker_grouping.failed_revision = None;
        cx.notify();
        if !self.speaker_grouping.custom_open {
            if !self.speaker_grouping_busy() && !self.speaker_grouping.unresolved_failure {
                self.maybe_switch_library(cx);
            }
            return;
        }
        let locale = i18n::locale(cx);
        let Ok(grouping) = self.speaker_grouping.custom(locale, cx) else {
            if !self.speaker_grouping_busy() && !self.speaker_grouping.unresolved_failure {
                self.maybe_switch_library(cx);
            }
            return;
        };
        let model = &self.speaker_grouping.model;
        let effective = self
            .speaker_grouping
            .pending_saves
            .get(model)
            .map(|(saved, _)| *saved)
            .or_else(|| {
                self.speaker_grouping
                    .same_model_in_flight()
                    .then_some(self.speaker_grouping.last_dispatched)
                    .flatten()
            })
            .unwrap_or(self.speaker_grouping.saved);
        if grouping == effective {
            if !self.speaker_grouping_busy() && !self.speaker_grouping.unresolved_failure {
                self.maybe_switch_library(cx);
            }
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

    fn flush_custom_speaker_grouping_on_blur(&mut self, cx: &mut Context<Self>) {
        if self.speaker_grouping.failed_revision == Some(self.speaker_grouping.draft_revision) {
            return;
        }
        self.flush_custom_speaker_grouping(cx);
    }

    fn flush_custom_speaker_grouping(&mut self, cx: &mut Context<Self>) {
        self.cancel_speaker_grouping_debounce();
        if !self.speaker_grouping.custom_open {
            return;
        }
        let locale = i18n::locale(cx);
        let Ok(grouping) = self.speaker_grouping.custom(locale, cx) else {
            return;
        };
        let revision = self.speaker_grouping.draft_revision;
        if self.saving.contains(CONTROL)
            && self.speaker_grouping.same_model_in_flight()
            && self.speaker_grouping.in_flight_revision == Some(revision)
        {
            return;
        }
        self.enqueue_or_dispatch_speaker_grouping(grouping, revision, cx);
    }

    fn select_speaker_grouping_preset(
        &mut self,
        grouping: SpeakerGrouping,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.speaker_grouping.custom_open = false;
        self.speaker_grouping.draft_revision += 1;
        if !self.speaker_grouping.same_model_in_flight()
            && !self
                .speaker_grouping
                .pending_saves
                .contains_key(&self.speaker_grouping.model)
            && self.speaker_grouping.saved == grouping
        {
            self.speaker_grouping.reset(window, cx);
        }
        let had_failure = self.speaker_grouping.unresolved_failure;
        if had_failure {
            self.clear_speaker_grouping_failure_state();
        }
        self.save_speaker_grouping(grouping, cx);
        if had_failure && !self.speaker_grouping_busy() {
            self.maybe_switch_library(cx);
        }
        cx.notify();
    }

    fn save_speaker_grouping(&mut self, grouping: SpeakerGrouping, cx: &mut Context<Self>) {
        self.cancel_speaker_grouping_debounce();
        let revision = self.speaker_grouping.draft_revision;
        self.enqueue_or_dispatch_speaker_grouping(grouping, revision, cx);
    }

    fn enqueue_or_dispatch_speaker_grouping(
        &mut self,
        grouping: SpeakerGrouping,
        revision: u64,
        cx: &mut Context<Self>,
    ) {
        let model = self.speaker_grouping.model.clone();
        if self.saving.contains(CONTROL) {
            if self.speaker_grouping.same_model_in_flight()
                && self.speaker_grouping.last_dispatched == Some(grouping)
            {
                self.speaker_grouping.pending_saves.remove(&model);
            } else {
                self.speaker_grouping
                    .pending_saves
                    .insert(model, (grouping, revision));
            }
            return;
        }
        if grouping == self.speaker_grouping.saved {
            if !self.speaker_grouping_busy() && !self.speaker_grouping.unresolved_failure {
                self.maybe_switch_library(cx);
            }
            return;
        }
        self.dispatch_speaker_grouping_save(model, grouping, revision, cx);
    }

    fn dispatch_speaker_grouping_save(
        &mut self,
        model: String,
        grouping: SpeakerGrouping,
        revision: u64,
        cx: &mut Context<Self>,
    ) {
        if !self.begin_save(CONTROL, cx) {
            self.speaker_grouping
                .pending_saves
                .insert(model, (grouping, revision));
            return;
        }
        let state_model = model.clone();
        if model == self.speaker_grouping.model {
            self.speaker_grouping.failed_revision = None;
        }
        self.speaker_grouping.in_flight_model = Some(model.clone());
        self.speaker_grouping.last_dispatched = Some(grouping);
        self.speaker_grouping.in_flight_revision = Some(revision);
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
            let exit = this
                .update(cx, |this, cx| {
                    this.on_speaker_grouping_save_finished(result, cx)
                })
                .ok()
                .flatten();
            if let Some((handle, on_resolved)) = exit {
                let _ = cx.update_window(handle, |_, window, cx| on_resolved(window, cx));
            }
        })
        .detach();
    }

    fn on_speaker_grouping_save_finished(
        &mut self,
        result: Result<(), super::setup::SetupCause>,
        cx: &mut Context<Self>,
    ) -> Option<(gpui::AnyWindowHandle, super::SettingsExit)> {
        let finished_same_model = self.speaker_grouping.same_model_in_flight();
        let finished_revision = self.speaker_grouping.in_flight_revision;
        self.speaker_grouping.in_flight_model = None;
        self.speaker_grouping.last_dispatched = None;
        self.speaker_grouping.in_flight_revision = None;
        let err_cause = result.as_ref().err().cloned();
        self.finish_save_cause(CONTROL, result, cx);
        if let Some(cause) = err_cause {
            if finished_same_model {
                self.speaker_grouping.failed_revision =
                    finished_revision.or(Some(self.speaker_grouping.draft_revision));
            }
            if self.speaker_grouping.drain_error.is_none() {
                self.speaker_grouping.drain_error = Some(cause);
            }
        }
        loop {
            let active_model = self.speaker_grouping.model.clone();
            let next = self
                .speaker_grouping
                .pending_saves
                .remove(&active_model)
                .map(|(next_grouping, next_rev)| (active_model, next_grouping, next_rev))
                .or_else(|| {
                    self.speaker_grouping
                        .pending_saves
                        .pop_first()
                        .map(|(m, (next_grouping, next_rev))| (m, next_grouping, next_rev))
                });
            let Some((next_model, next_grouping, next_rev)) = next else {
                break;
            };
            let current = self.state.read(cx).config().speaker_grouping(&next_model);
            if next_grouping != current {
                self.dispatch_speaker_grouping_save(next_model, next_grouping, next_rev, cx);
                return None;
            }
        }
        if !self.saving.contains(CONTROL) && self.speaker_grouping.pending_saves.is_empty() {
            if let Some(cause) = self.speaker_grouping.drain_error.take() {
                self.speaker_grouping.unresolved_failure = true;
                if self.speaker_grouping.saved.preset == SpeakerGroupingPreset::Custom {
                    self.speaker_grouping.custom_open = true;
                }
                if self
                    .setting_notices
                    .get(CONTROL)
                    .is_none_or(|n| !n.is_error())
                {
                    self.finish_save_cause(CONTROL, Err(cause), cx);
                }
                if self.exit_on_speaker_grouping_save.take().is_some() {
                    super::clear_pending_transitions(cx);
                }
                return None;
            }
            self.speaker_grouping.unresolved_failure = false;
            self.speaker_grouping.failed_revision = None;
            self.maybe_switch_library(cx);
            return self.exit_on_speaker_grouping_save.take();
        }
        None
    }

    fn reset_speaker_grouping_and_clear_failure(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cancel_speaker_grouping_debounce();
        if self.speaker_grouping.same_model_in_flight() {
            if let Some(in_flight_revision) = self.speaker_grouping.in_flight_revision {
                self.speaker_grouping.draft_revision = in_flight_revision;
            }
        } else {
            self.speaker_grouping.draft_revision += 1;
            if !self.saving.contains(CONTROL) {
                self.speaker_grouping.last_dispatched = None;
            }
        }
        self.speaker_grouping.drain_error = None;
        self.speaker_grouping.unresolved_failure = false;
        self.speaker_grouping.failed_revision = None;
        self.speaker_grouping
            .pending_saves
            .remove(&self.speaker_grouping.model);
        let editor = &mut self.speaker_grouping;
        editor.reset(window, cx);
        self.setting_notices.remove(CONTROL);
        if !self.speaker_grouping_busy() {
            self.maybe_switch_library(cx);
        }
    }

    fn cancel_custom_speaker_grouping(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.reset_speaker_grouping_and_clear_failure(window, cx);
        self.speaker_grouping.custom_focus.focus(window, cx);
        cx.notify();
    }

    fn dismiss_speaker_grouping_failure(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.reset_speaker_grouping_and_clear_failure(window, cx);
        let target = match self.speaker_grouping.saved.preset {
            SpeakerGroupingPreset::Standard => &self.speaker_grouping.standard_focus,
            SpeakerGroupingPreset::Conservative => &self.speaker_grouping.conservative_focus,
            SpeakerGroupingPreset::Custom => &self.speaker_grouping.custom_focus,
        };
        target.focus(window, cx);
        cx.notify();
    }

    pub(super) fn render_speaker_grouping(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let locale = i18n::locale(cx);
        let editor = &self.speaker_grouping;
        let effective = editor
            .pending_saves
            .get(&editor.model)
            .map(|(saved, _)| *saved)
            .or_else(|| {
                editor
                    .same_model_in_flight()
                    .then_some(editor.last_dispatched)
                    .flatten()
            })
            .unwrap_or(editor.saved);
        let selected = if editor.custom_open {
            SpeakerGroupingPreset::Custom
        } else {
            effective.preset
        };
        let choices = ChoiceGroup::new(
            kit::choice_row(),
            CONTROL,
            i18n::t_in(locale, Key::SettingsSpeechGroupingTitle),
        )
        .segmented()
        .option(
            kit::radio_option(
                "speaker-grouping-standard",
                i18n::t_in(locale, Key::SettingsSpeechGroupingStandard),
                selected == SpeakerGroupingPreset::Standard,
                true,
                cx,
                |view, window, cx| {
                    view.select_speaker_grouping_preset(SpeakerGrouping::STANDARD, window, cx);
                },
            )
            .track_focus(&editor.standard_focus)
            .allow_reselect(editor.unresolved_failure),
        )
        .option(
            kit::radio_option(
                "speaker-grouping-conservative",
                i18n::t_in(locale, Key::SettingsSpeechGroupingConservative),
                selected == SpeakerGroupingPreset::Conservative,
                true,
                cx,
                |view, window, cx| {
                    view.select_speaker_grouping_preset(SpeakerGrouping::CONSERVATIVE, window, cx);
                },
            )
            .track_focus(&editor.conservative_focus)
            .allow_reselect(editor.unresolved_failure),
        )
        .option(
            kit::radio_option(
                "speaker-grouping-custom",
                i18n::t_in(locale, Key::SettingsSpeechGroupingCustom),
                selected == SpeakerGroupingPreset::Custom,
                true,
                cx,
                |view, _, cx| {
                    view.speaker_grouping.custom_open = true;
                    view.clear_speaker_grouping_unresolved_failure(cx);
                    cx.notify();
                },
            )
            .track_focus(&editor.custom_focus),
        );

        let format_preset_summary = |preset_key: Key, grouping: SpeakerGrouping| {
            let suggest = threshold_percent_in(locale, grouping.merge.expect("preset suggestion"));
            let automatic =
                threshold_percent_in(locale, grouping.auto_merge.expect("preset automatic merge"));
            i18n::fmt_in(
                locale,
                Key::SettingsSpeechGroupingPresetSummary,
                &[
                    ("preset", i18n::t_in(locale, preset_key)),
                    ("suggest", &suggest),
                    ("automatic", &automatic),
                ],
            )
        };
        let preset_summary = match selected {
            SpeakerGroupingPreset::Standard => format_preset_summary(
                Key::SettingsSpeechGroupingStandard,
                SpeakerGrouping::STANDARD,
            ),
            SpeakerGroupingPreset::Conservative => format_preset_summary(
                Key::SettingsSpeechGroupingConservative,
                SpeakerGrouping::CONSERVATIVE,
            ),
            SpeakerGroupingPreset::Custom => {
                i18n::t_in(locale, Key::SettingsSpeechGroupingCustomNote).to_owned()
            }
        };

        let notice = self.setting_notice(CONTROL, cx).map(|notice| {
            if editor.unresolved_failure && !self.saving.contains(CONTROL) {
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(kit::CONTROL_GAP)
                    .child(notice)
                    .child(
                        kit::button(
                            "speaker-grouping-dismiss-error",
                            i18n::t_in(locale, Key::CommonDismiss),
                            true,
                            cx,
                            SettingsView::dismiss_speaker_grouping_failure,
                        )
                        .ghost()
                        .small()
                        .self_center(),
                    )
                    .into_any_element()
            } else {
                notice.into_any_element()
            }
        });
        let custom = editor.custom_open.then(|| editor.custom(locale, cx));
        kit::field_heading(
            "settings-speaker-grouping-title",
            i18n::t_in(locale, Key::SettingsSpeechGroupingTitle),
            Some((
                "settings-speaker-grouping-note".into(),
                preset_summary.into(),
            )),
            |_| choices,
            cx,
        )
        .when_some(custom, |section, custom| {
            section.child(
                kit::stack()
                    .id("speaker-grouping-editor")
                    .on_key_down(cx.listener(|view, event: &KeyDownEvent, window, cx| {
                        if event.keystroke.key == "escape" && !event.keystroke.modifiers.modified()
                        {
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
                        i18n::t_in(locale, Key::SettingsSpeechGroupingCustomHelp),
                        cx,
                    ))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap(kit::SPACE_4)
                            .child(kit::field(
                                "speaker-grouping-suggest-label",
                                i18n::t_in(locale, Key::SettingsSpeechGroupingSuggestLabel),
                                None,
                                |label| {
                                    div()
                                        .w(rems(8.))
                                        .max_w_full()
                                        .child(Input::new(&editor.suggest).aria_label(label))
                                },
                                cx,
                            ))
                            .child(kit::field(
                                "speaker-grouping-auto-label",
                                i18n::t_in(locale, Key::SettingsSpeechGroupingAutoLabel),
                                None,
                                |label| {
                                    div()
                                        .w(rems(8.))
                                        .max_w_full()
                                        .child(Input::new(&editor.automatic).aria_label(label))
                                },
                                cx,
                            )),
                    )
                    .when_some(custom.err(), |panel, error| {
                        panel.child(kit::status_line(
                            "speaker-grouping-validation",
                            StatusKind::Failed,
                            error,
                            cx,
                        ))
                    }),
            )
        })
        .children(notice)
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{settings_root_window_with, synthetic_cli};
    use super::*;
    use crate::state::SettingsPage;
    use gpui::TestAppContext;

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
        // Tests in this module exercise queued library switches, which run on a
        // dedicated OS thread and wake GPUI's foreground executor.
        cx.executor().allow_parking();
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

    #[gpui::test]
    fn reverting_to_saved_or_typing_invalid_during_inflight_save_is_not_clobbered(
        cx: &mut TestAppContext,
    ) {
        let initial_grouping = SpeakerGrouping::custom(Some(50.0), Some(80.0)).unwrap();
        let (_dir, model, state, view, visual) =
            custom_open_in_speech_and_voices(cx, initial_grouping);
        let edited_65 = SpeakerGrouping::custom(Some(65.0), Some(80.0)).unwrap();

        // Neon M1: while 65/80 is in flight and later reloads, typing a temporarily invalid threshold (95) must survive sync.
        visual.update(|window, cx| {
            view.update(cx, |view, cx| {
                view.speaker_grouping.draft_revision = 1;
                view.dispatch_speaker_grouping_save(model.clone(), edited_65, 1, cx);
                assert!(view.saving.contains(CONTROL));
            });
            let suggest = view.read(cx).speaker_grouping.suggest.clone();
            suggest.focus_handle(cx).focus(window, cx);
            suggest.update(cx, |input, cx| input.set_value("", window, cx));
        });
        super::super::tests::draw_twice(visual);
        visual.simulate_input("95");
        visual.update(|_, cx| {
            let mut next = state.read(cx).config().clone();
            next.set_speaker_grouping(&model, edited_65);
            state.update(cx, |s, cx| s.set_config(next, cx));
        });
        visual.run_until_parked();
        visual.update(|_, cx| {
            assert_eq!(
                &*view.read(cx).speaker_grouping.suggest.read(cx).value(),
                "95",
                "temporarily invalid draft must not be overwritten on reload"
            );
        });

        // Astra M2: starting at 50/80, dispatching 65/80, then reverting back to 50/80 while 65/80 is in flight must save 50/80 instead of dropping the revert.
        let (_dir2, model2, state2, view2, visual2) =
            custom_open_in_speech_and_voices(cx, initial_grouping);
        visual2.update(|window, cx| {
            view2.update(cx, |view, cx| {
                view.speaker_grouping.draft_revision = 1;
                view.dispatch_speaker_grouping_save(model2.clone(), edited_65, 1, cx);
                assert!(view.saving.contains(CONTROL));
            });
            let suggest = view2.read(cx).speaker_grouping.suggest.clone();
            suggest.focus_handle(cx).focus(window, cx);
            suggest.update(cx, |input, cx| input.set_value("", window, cx));
        });
        super::super::tests::draw_twice(visual2);
        visual2.simulate_input("50");
        visual2.executor().advance_clock(AUTOSAVE_DEBOUNCE);
        visual2.run_until_parked();
        visual2.update(|_, cx| {
            let data_dir = &state2.read(cx).paths().data_dir;
            assert_eq!(
                Config::load(data_dir).unwrap().speaker_grouping(&model2),
                initial_grouping,
                "reverting to 50/80 while 65/80 is in flight must write 50/80"
            );
            assert_eq!(
                &*view2.read(cx).speaker_grouping.suggest.read(cx).value(),
                "50"
            );
        });
    }

    #[gpui::test]
    fn clicking_saved_preset_from_custom_closes_editor_immediately_and_localizes(
        cx: &mut TestAppContext,
    ) {
        let (_dir, _model, _state, view, visual) =
            custom_open_in_speech_and_voices(cx, SpeakerGrouping::STANDARD);
        visual.update(|window, cx| {
            view.read(cx)
                .page_scroll
                .scroll_to_top_of_item(super::super::SpeechAndVoicesCard::Speakers.scroll_index());
            window.refresh();
            assert!(view.read(cx).speaker_grouping.custom_open);
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            tree.find("speaker-grouping-custom-help");
        });
        crate::ui::kit::dialog_gate::click(
            visual,
            "speaker-grouping-standard",
            gpui::Role::RadioButton,
        );
        visual.update(|window, cx| {
            assert!(!view.read(cx).speaker_grouping.custom_open);
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(tree.all("speaker-grouping-custom-help").is_empty());

            crate::i18n::apply_locale(crate::i18n::Locale::FrFr, cx);
            view.update(cx, |v, _| v.speaker_grouping.custom_open = true);
            window.refresh();
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("speaker-grouping-custom-help")).1,
                crate::i18n::t_in(
                    crate::i18n::Locale::FrFr,
                    crate::i18n::Key::SettingsSpeechGroupingCustomHelp
                )
            );
            crate::i18n::apply_locale(crate::i18n::Locale::EnUs, cx);
        });
    }

    #[gpui::test]
    fn french_and_portuguese_preset_summaries_and_semantic_errors_localize(
        cx: &mut TestAppContext,
    ) {
        let (_dir, _model, _state, view, visual) =
            custom_open_in_speech_and_voices(cx, SpeakerGrouping::CONSERVATIVE);
        // Neon Minor #1: live locale switch keeps unedited Custom editor open and updates decimal separator.
        visual.update(|window, cx| {
            let suggest = view.read(cx).speaker_grouping.suggest.clone();
            suggest.update(cx, |input, cx| input.set_value("54.01943", window, cx));
            crate::i18n::apply_locale(crate::i18n::Locale::FrFr, cx);
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            assert!(view.read(cx).speaker_grouping.custom_open);
            assert_eq!(
                &*view.read(cx).speaker_grouping.suggest.read(cx).value(),
                "54,01943"
            );
            crate::i18n::apply_locale(crate::i18n::Locale::EnUs, cx);
            view.update(cx, |v, _| v.speaker_grouping.custom_open = false);
            view.read(cx)
                .page_scroll
                .scroll_to_top_of_item(super::super::SpeechAndVoicesCard::Speakers.scroll_index());

            crate::i18n::apply_locale(crate::i18n::Locale::FrFr, cx);
            window.refresh();
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let fr_summary = tree.read(tree.find("settings-speaker-grouping-note")).1;
            assert!(
                fr_summary.contains("54,02\u{00a0}%") && fr_summary.contains("90\u{00a0}%"),
                "expected localized French threshold percentages: {fr_summary:?}"
            );

            crate::i18n::apply_locale(crate::i18n::Locale::PtBr, cx);
            window.refresh();
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let pt_summary = tree.read(tree.find("settings-speaker-grouping-note")).1;
            assert!(
                pt_summary.contains("54,02%") && pt_summary.contains("90%"),
                "expected localized Portuguese threshold percentages: {pt_summary:?}"
            );

            // Astra Minor #1: out-of-range and inverted threshold errors must localize in fr-FR.
            crate::i18n::apply_locale(crate::i18n::Locale::FrFr, cx);
            view.update(cx, |v, _| v.speaker_grouping.custom_open = true);
            let suggest = view.read(cx).speaker_grouping.suggest.clone();
            let automatic = view.read(cx).speaker_grouping.automatic.clone();
            suggest.update(cx, |input, cx| input.set_value("150", window, cx));
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("speaker-grouping-validation")).1,
                crate::i18n::fmt_in(
                    crate::i18n::Locale::FrFr,
                    crate::i18n::Key::SettingsSpeechGroupingPercentError,
                    &[(
                        "field",
                        crate::i18n::t_in(
                            crate::i18n::Locale::FrFr,
                            crate::i18n::Key::SettingsSpeechGroupingSuggestName
                        )
                    )]
                )
            );

            suggest.update(cx, |input, cx| input.set_value("95", window, cx));
            automatic.update(cx, |input, cx| input.set_value("80", window, cx));
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("speaker-grouping-validation")).1,
                crate::i18n::t_in(
                    crate::i18n::Locale::FrFr,
                    crate::i18n::Key::SettingsSpeechGroupingOrderError
                )
            );
            crate::i18n::apply_locale(crate::i18n::Locale::EnUs, cx);
        });
    }

    #[gpui::test]
    fn closing_or_quitting_flushes_pending_debounce_and_waits_for_save(cx: &mut TestAppContext) {
        static EXIT_COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        fn record_exit(_: &mut Window, _: &mut App) {
            EXIT_COUNT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        EXIT_COUNT.store(0, std::sync::atomic::Ordering::SeqCst);

        let (_dir, model, state, view, visual) =
            custom_open_in_speech_and_voices(cx, SpeakerGrouping::STANDARD);
        visual.update(|window, cx| {
            let suggest = view.read(cx).speaker_grouping.suggest.clone();
            suggest.focus_handle(cx).focus(window, cx);
            suggest.update(cx, |input, cx| input.set_value("", window, cx));
        });
        super::super::tests::draw_twice(visual);
        visual.simulate_input("65");
        visual.run_until_parked();
        visual.update(|window, cx| {
            let ready = view.update(cx, |v, cx| {
                assert!(v.needs_quit_guard(cx));
                assert!(v.has_unsaved_edits(cx));
                v.prepare_to_quit(window, cx, record_exit)
            });
            assert!(
                !ready,
                "pending debounce must flush and defer quit until save completes"
            );
            assert_eq!(EXIT_COUNT.load(std::sync::atomic::Ordering::SeqCst), 0);
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let data_dir = &state.read(cx).paths().data_dir;
            assert_eq!(
                Config::load(data_dir).unwrap().speaker_grouping(&model),
                SpeakerGrouping::custom(Some(65.0), Some(80.0)).unwrap()
            );
            assert!(!view.read(cx).has_unsaved_edits(cx));
            assert_eq!(EXIT_COUNT.load(std::sync::atomic::Ordering::SeqCst), 1);

            let suggest = view.read(cx).speaker_grouping.suggest.clone();
            suggest.focus_handle(cx).focus(window, cx);
            suggest.update(cx, |input, cx| input.set_value("", window, cx));
        });
        super::super::tests::draw_twice(visual);
        visual.simulate_input("68");
        visual.run_until_parked();
        // Astra B1: real production page-switch callback (complete_pending_page) must not panic on reentrant SettingsView update.
        visual.update(|window, cx| {
            let switched = view.update(cx, |v, cx| {
                assert!(v.has_unsaved_edits(cx));
                v.request_page(SettingsPage::General, true, window, cx)
            });
            assert!(!switched);
            assert_eq!(view.read(cx).window_page, SettingsPage::SpeechAndVoices);
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let data_dir = &state.read(cx).paths().data_dir;
            assert_eq!(
                Config::load(data_dir).unwrap().speaker_grouping(&model),
                SpeakerGrouping::custom(Some(68.0), Some(80.0)).unwrap()
            );
            assert_eq!(view.read(cx).window_page, SettingsPage::General);
            assert!(!view.read(cx).has_unsaved_edits(cx));

            view.update(cx, |v, cx| {
                v.set_page(SettingsPage::SpeechAndVoices, window, cx);
                v.speaker_grouping.custom_open = true;
            });
            let suggest = view.read(cx).speaker_grouping.suggest.clone();
            suggest.focus_handle(cx).focus(window, cx);
            suggest.update(cx, |input, cx| input.set_value("", window, cx));
        });
        super::super::tests::draw_twice(visual);
        visual.simulate_input("72");
        visual.run_until_parked();
        let data_dir = state.read_with(visual, |s, _| s.paths().data_dir.clone());
        let window_id = visual.update(|window, _| window.window_handle().window_id());
        visual.update(|window, cx| {
            let ready = view.update(cx, |v, cx| {
                v.should_close(window, cx, crate::ui::windows::close_window_checked)
            });
            assert!(
                !ready,
                "should_close must flush debounce and defer close until save completes"
            );
        });
        cx.run_until_parked();
        assert_eq!(
            Config::load(&data_dir).unwrap().speaker_grouping(&model),
            SpeakerGrouping::custom(Some(72.0), Some(80.0)).unwrap()
        );
        assert!(
            !cx.update(|cx| {
                cx.windows()
                    .into_iter()
                    .any(|live| live.window_id() == window_id)
            }),
            "deferred should_close callback must close the Settings window after save completes"
        );
    }

    #[gpui::test]
    fn escape_during_inflight_save_and_model_switch_during_inflight_save(cx: &mut TestAppContext) {
        // Astra M2: Escape from Custom while a Custom save is in flight must reconcile custom_open when it commits.
        let (_dir, model, _state, view, visual) =
            custom_open_in_speech_and_voices(cx, SpeakerGrouping::STANDARD);
        let edited_65 = SpeakerGrouping::custom(Some(65.0), Some(80.0)).unwrap();
        visual.update(|window, cx| {
            view.update(cx, |view, cx| {
                view.speaker_grouping.draft_revision = 1;
                view.dispatch_speaker_grouping_save(model.clone(), edited_65, 1, cx);
                assert!(view.saving.contains(CONTROL));
                view.cancel_custom_speaker_grouping(window, cx);
                assert!(!view.speaker_grouping.custom_open);
            });
        });
        visual.run_until_parked();
        visual.update(|_, cx| {
            assert!(
                view.read(cx).speaker_grouping.custom_open,
                "committed Custom save must reopen custom editor after Escape cancellation"
            );
            assert_eq!(
                &*view.read(cx).speaker_grouping.suggest.read(cx).value(),
                "65"
            );
        });

        // Astra M3 & R3 M1: switching models while A has both an in-flight save and a queued edit must persist BOTH A's queued edit and B's selection.
        let edited_70 = SpeakerGrouping::custom(Some(70.0), Some(80.0)).unwrap();
        let (_dir2, model_a, state2, view2, visual2) =
            custom_open_in_speech_and_voices(cx, SpeakerGrouping::STANDARD);
        let model_b = "synthetic-model-b".to_owned();
        let data_dir2 = state2.read_with(visual2, |s, _| s.paths().data_dir.clone());
        visual2.update(|window, cx| {
            view2.update(cx, |view, cx| {
                view.speaker_grouping.draft_revision = 1;
                view.dispatch_speaker_grouping_save(model_a.clone(), edited_65, 1, cx);
                assert!(view.saving.contains(CONTROL));
                view.save_speaker_grouping(edited_70, cx);
            });
            let (switched_cfg, ()) = Config::update(&data_dir2, |cfg| {
                cfg.profile.speaker_embedding = model_b.clone();
                Ok(())
            })
            .unwrap();
            let grouped_b = switched_cfg.speaker_grouping(&model_b);
            state2.update(cx, |s, cx| s.set_config(switched_cfg, cx));
            view2.update(cx, |view, cx| {
                view.speaker_grouping
                    .sync(model_b.clone(), grouped_b, window, cx);
                view.select_speaker_grouping_preset(SpeakerGrouping::CONSERVATIVE, window, cx);
            });
        });
        visual2.run_until_parked();
        visual2.update(|_, cx| {
            let saved = Config::load(&state2.read(cx).paths().data_dir).unwrap();
            assert_eq!(saved.speaker_grouping(&model_a), edited_70);
            assert_eq!(
                saved.speaker_grouping(&model_b),
                SpeakerGrouping::CONSERVATIVE
            );
        });
    }

    #[gpui::test]
    fn model_switch_during_debounce_flushes_original_model_and_failure_during_drain_blocks_exit_and_restart(
        cx: &mut TestAppContext,
    ) {
        // R4 Astra M1: switching active model via AppState before 400 ms elapses must flush Model A first.
        let (dir_a, model_a, state_a, view_a, visual_a) =
            custom_open_in_speech_and_voices(cx, SpeakerGrouping::STANDARD);
        visual_a.update(|window, cx| {
            let suggest = view_a.read(cx).speaker_grouping.suggest.clone();
            suggest.focus_handle(cx).focus(window, cx);
            suggest.update(cx, |input, cx| input.set_value("", window, cx));
        });
        super::super::tests::draw_twice(visual_a);
        visual_a.simulate_input("65");
        visual_a.run_until_parked();
        visual_a.update(|_, cx| {
            assert!(
                view_a.read(cx).speaker_grouping.debounce.is_some(),
                "debounce timer must still be pending before model switch"
            );
        });
        let data_dir_a = state_a.read_with(visual_a, |s, _| s.paths().data_dir.clone());
        let _keep_dir_a = dir_a;
        let model_b = "synthetic-model-b".to_owned();
        let (switched_cfg, ()) = Config::update(&data_dir_a, |cfg| {
            cfg.profile.speaker_embedding = model_b.clone();
            cfg.set_speaker_grouping(&model_b, SpeakerGrouping::STANDARD);
            Ok(())
        })
        .unwrap();
        visual_a.update(|_, cx| {
            state_a.update(cx, |s, cx| s.set_config(switched_cfg, cx));
        });
        visual_a.run_until_parked();
        visual_a.update(|_, cx| {
            assert_eq!(
                Config::load(&data_dir_a)
                    .unwrap()
                    .speaker_grouping(&model_a),
                SpeakerGrouping::custom(Some(65.0), Some(80.0)).unwrap(),
                "debounced edit on original model must flush before switching editor to new model"
            );
            assert_eq!(view_a.read(cx).speaker_grouping.model, model_b);
            assert!(!view_a.read(cx).speaker_grouping.custom_open);
        });

        // R4 Astra M2: failure on Model A followed by queued Model B preserves error notice, blocks deferred exit and library restart until resolved.
        static EXIT_RAN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        fn fail_if_called(_: &mut Window, _: &mut App) {
            EXIT_RAN.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        EXIT_RAN.store(false, std::sync::atomic::Ordering::SeqCst);

        let (dir_fail, model_1, state_fail, view_fail, visual_fail) =
            custom_open_in_speech_and_voices(cx, SpeakerGrouping::STANDARD);
        let model_2 = "synthetic-model-2".to_owned();
        let next_lib = dir_fail.path().join("other-lib");
        visual_fail.update(|window, cx| {
            let exit = view_fail.update(cx, |view, cx| {
                assert!(view.begin_save(CONTROL, cx));
                view.speaker_grouping.in_flight_model = Some(model_1.clone());
                view.speaker_grouping
                    .pending_saves
                    .insert(model_2.clone(), (SpeakerGrouping::CONSERVATIVE, 2));
                view.exit_on_speaker_grouping_save = Some((window.window_handle(), fail_if_called));
                view.library_switch = super::super::LibrarySwitch::Waiting(next_lib.clone());
                view.on_speaker_grouping_save_finished(
                    Err(super::super::setup::SetupCause::Label(
                        Key::FeedbackCauseSettings,
                    )),
                    cx,
                )
            });
            assert!(exit.is_none());
        });
        visual_fail.run_until_parked();
        visual_fail.update(|window, cx| {
            assert!(!EXIT_RAN.load(std::sync::atomic::Ordering::SeqCst));
            let saved = Config::load(&state_fail.read(cx).paths().data_dir).unwrap();
            assert_eq!(
                saved.speaker_grouping(&model_2),
                SpeakerGrouping::CONSERVATIVE
            );
            let v = view_fail.read(cx);
            assert!(v.speaker_grouping_has_unresolved_failure());
            let notice = &v.setting_notices[CONTROL];
            assert!(notice.is_error());
            for locale in Locale::ALL {
                let message = notice.text_in(locale);
                assert!(message.contains(i18n::t_in(locale, Key::SettingsSaveFailed)));
                assert!(message.contains(i18n::t_in(locale, Key::FeedbackCauseSettings)));
            }
            assert!(matches!(
                v.library_switch,
                super::super::LibrarySwitch::Waiting(_)
            ));

            // Resolving via Escape clears unresolved failure and lets deferred switch proceed.
            view_fail.update(cx, |v, cx| v.cancel_custom_speaker_grouping(window, cx));
            assert!(!view_fail.read(cx).speaker_grouping_has_unresolved_failure());
            assert!(!matches!(
                view_fail.read(cx).library_switch,
                super::super::LibrarySwitch::Waiting(_)
            ));
        });
    }

    #[gpui::test]
    fn failed_preset_save_restores_custom_editor_and_allows_recovery(cx: &mut TestAppContext) {
        // R5 Astra Medium: failed Standard selection from saved Custom must reopen Custom editor so Escape works.
        let initial_custom = SpeakerGrouping::custom(Some(62.0), Some(80.0)).unwrap();
        let (dir, model, _state, view, visual) =
            custom_open_in_speech_and_voices(cx, initial_custom);
        let next_lib = dir.path().join("other-lib");
        visual.update(|_window, cx| {
            let exit = view.update(cx, |v, cx| {
                v.library_switch = super::super::LibrarySwitch::Waiting(next_lib.clone());
                assert!(v.begin_save(CONTROL, cx));
                v.speaker_grouping.custom_open = false;
                v.speaker_grouping.in_flight_model = Some(model.clone());
                v.on_speaker_grouping_save_finished(
                    Err(super::super::setup::SetupCause::Label(
                        Key::FeedbackCauseSettings,
                    )),
                    cx,
                )
            });
            assert!(exit.is_none());
            assert!(
                view.read(cx).speaker_grouping.custom_open,
                "failed preset switch from saved Custom must restore custom editor"
            );
            assert!(view.read(cx).speaker_grouping_has_unresolved_failure());
            assert!(matches!(
                view.read(cx).library_switch,
                super::super::LibrarySwitch::Waiting(_)
            ));
        });
        visual.update(|window, cx| {
            view.read(cx)
                .page_scroll
                .scroll_to_top_of_item(super::super::SpeechAndVoicesCard::Speakers.scroll_index());
            window.refresh();
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            tree.find("speaker-grouping-custom-help");
            assert_eq!(
                tree.nodes[tree.find("status-speaker-grouping")].role,
                "Alert"
            );
            let suggest = view.read(cx).speaker_grouping.suggest.clone();
            suggest.focus_handle(cx).focus(window, cx);
        });
        visual.simulate_keystrokes("escape");
        visual.run_until_parked();
        visual.update(|_, cx| {
            let v = view.read(cx);
            assert!(!v.speaker_grouping_has_unresolved_failure());
            assert!(!v.setting_notices.contains_key(CONTROL));
            assert!(!matches!(
                v.library_switch,
                super::super::LibrarySwitch::Waiting(_)
            ));
        });

        // R6 Astra M1 & Opus Minor #1: failed preset save recovery via rendered controls and model switch.
        let (dir2, model2, state2, view2, visual2) =
            custom_open_in_speech_and_voices(cx, SpeakerGrouping::STANDARD);
        visual2.update(|window, cx| {
            view2.update(cx, |v, _| v.speaker_grouping.custom_open = false);
            view2
                .read(cx)
                .page_scroll
                .scroll_to_top_of_item(super::super::SpeechAndVoicesCard::Speakers.scroll_index());
            window.refresh();
        });

        let inject_failure = |visual: &mut gpui::VisualTestContext,
                              next_lib: std::path::PathBuf| {
            visual.update(|window, cx| {
                view2.update(cx, |v, cx| {
                    v.speaker_grouping.custom_open = false;
                    v.library_switch = super::super::LibrarySwitch::Waiting(next_lib);
                    assert!(v.begin_save(CONTROL, cx));
                    v.speaker_grouping.in_flight_model = Some(model2.clone());
                    v.on_speaker_grouping_save_finished(
                        Err(super::super::setup::SetupCause::Label(
                            Key::FeedbackCauseSettings,
                        )),
                        cx,
                    );
                    assert!(v.speaker_grouping_has_unresolved_failure());
                });
                view2.read(cx).page_scroll.scroll_to_top_of_item(
                    super::super::SpeechAndVoicesCard::Speakers.scroll_index(),
                );
                window.refresh();
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                assert_eq!(
                    tree.nodes[tree.find("status-speaker-grouping")].role,
                    "Alert"
                );
                tree.find("speaker-grouping-dismiss-error");
            });
        };

        // 1) Rendered click on the already-checked Standard radio clears the failure.
        inject_failure(visual2, dir2.path().join("other-lib-2"));
        crate::ui::kit::dialog_gate::click(
            visual2,
            "speaker-grouping-standard",
            gpui::Role::RadioButton,
        );
        visual2.run_until_parked();
        visual2.update(|_, cx| {
            let v = view2.read(cx);
            assert!(!v.speaker_grouping_has_unresolved_failure());
            assert!(!v.setting_notices.contains_key(CONTROL));
            assert!(!matches!(
                v.library_switch,
                super::super::LibrarySwitch::Waiting(_)
            ));
            let data_dir = &state2.read(cx).paths().data_dir;
            assert_eq!(
                Config::load(data_dir).unwrap().speaker_grouping(&model2),
                SpeakerGrouping::STANDARD
            );
        });

        // 1b) Keyboard Space on the already-checked Standard radio also clears the failure.
        inject_failure(visual2, dir2.path().join("other-lib-2b"));
        visual2.update(|window, cx| {
            let focus = view2.read(cx).speaker_grouping.standard_focus.clone();
            focus.focus(window, cx);
        });
        super::super::tests::draw_twice(visual2);
        let space = gpui::Keystroke::parse("space").unwrap();
        visual2.simulate_event(gpui::KeyDownEvent {
            keystroke: space.clone(),
            is_held: false,
            prefer_character_input: false,
        });
        visual2.simulate_event(gpui::KeyUpEvent { keystroke: space });
        visual2.run_until_parked();
        visual2.update(|_, cx| {
            let v = view2.read(cx);
            assert!(!v.speaker_grouping_has_unresolved_failure());
            assert!(!v.setting_notices.contains_key(CONTROL));
            assert!(!matches!(
                v.library_switch,
                super::super::LibrarySwitch::Waiting(_)
            ));
        });

        // 2) Rendered click on Dismiss clears failure, advances library switch, and focuses the saved radio.
        inject_failure(visual2, dir2.path().join("other-lib-3"));
        crate::ui::kit::dialog_gate::click(
            visual2,
            "speaker-grouping-dismiss-error",
            gpui::Role::Button,
        );
        visual2.run_until_parked();
        visual2.update(|window, cx| {
            let v = view2.read(cx);
            assert!(!v.speaker_grouping_has_unresolved_failure());
            assert!(!v.setting_notices.contains_key(CONTROL));
            assert!(v.speaker_grouping.standard_focus.is_focused(window));
            assert!(!matches!(
                v.library_switch,
                super::super::LibrarySwitch::Waiting(_)
            ));
        });

        // 3) Rendered click on Custom radio opens Custom editor and clears failure.
        inject_failure(visual2, dir2.path().join("other-lib-4"));
        crate::ui::kit::dialog_gate::click(
            visual2,
            "speaker-grouping-custom",
            gpui::Role::RadioButton,
        );
        visual2.run_until_parked();
        visual2.update(|_, cx| {
            let v = view2.read(cx);
            assert!(v.speaker_grouping.custom_open);
            assert!(!v.speaker_grouping_has_unresolved_failure());
            assert!(!v.setting_notices.contains_key(CONTROL));
            assert!(!matches!(
                v.library_switch,
                super::super::LibrarySwitch::Waiting(_)
            ));
        });

        // 4) Switching active speaker embedding model clears unresolved failure and advances library switch.
        inject_failure(visual2, dir2.path().join("other-lib-5"));
        let model_alt = "synthetic-model-alt".to_owned();
        let data_dir2 = state2.read_with(visual2, |s, _| s.paths().data_dir.clone());
        let (alt_cfg, ()) = Config::update(&data_dir2, |cfg| {
            cfg.profile.speaker_embedding = model_alt.clone();
            cfg.set_speaker_grouping(&model_alt, SpeakerGrouping::STANDARD);
            Ok(())
        })
        .unwrap();
        visual2.update(|_, cx| state2.update(cx, |s, cx| s.set_config(alt_cfg, cx)));
        visual2.run_until_parked();
        visual2.update(|_, cx| {
            let v = view2.read(cx);
            assert_eq!(v.speaker_grouping.model, model_alt);
            assert!(!v.speaker_grouping_has_unresolved_failure());
            assert!(!matches!(
                v.library_switch,
                super::super::LibrarySwitch::Waiting(_)
            ));
        });

        // 5) Rendered click on Conservative retries saving Conservative and resolves library switch when done.
        let (dir3, model3, state3, view3, visual3) =
            custom_open_in_speech_and_voices(cx, SpeakerGrouping::STANDARD);
        visual3.update(|window, cx| {
            view3.update(cx, |v, cx| {
                v.speaker_grouping.custom_open = false;
                v.library_switch =
                    super::super::LibrarySwitch::Waiting(dir3.path().join("other-lib-6"));
                assert!(v.begin_save(CONTROL, cx));
                v.speaker_grouping.in_flight_model = Some(model3.clone());
                v.on_speaker_grouping_save_finished(
                    Err(super::super::setup::SetupCause::Label(
                        Key::FeedbackCauseSettings,
                    )),
                    cx,
                );
                assert!(v.speaker_grouping_has_unresolved_failure());
            });
            view3
                .read(cx)
                .page_scroll
                .scroll_to_top_of_item(super::super::SpeechAndVoicesCard::Speakers.scroll_index());
            window.refresh();
        });
        crate::ui::kit::dialog_gate::click(
            visual3,
            "speaker-grouping-conservative",
            gpui::Role::RadioButton,
        );
        visual3.run_until_parked();
        visual3.update(|_, cx| {
            let v = view3.read(cx);
            assert!(!v.speaker_grouping_has_unresolved_failure());
            assert!(!v.setting_notices.contains_key(CONTROL));
            assert!(!matches!(
                v.library_switch,
                super::super::LibrarySwitch::Waiting(_)
            ));
            let data_dir = &state3.read(cx).paths().data_dir;
            assert_eq!(
                Config::load(data_dir).unwrap().speaker_grouping(&model3),
                SpeakerGrouping::CONSERVATIVE
            );
        });
    }

    #[gpui::test]
    fn leaving_speech_and_voices_or_settings_discards_failed_custom_draft(cx: &mut TestAppContext) {
        let saved_custom = SpeakerGrouping::custom(Some(50.0), Some(80.0)).unwrap();
        let (dir, model, state, view, visual) = custom_open_in_speech_and_voices(cx, saved_custom);

        let inject_failed_65 = |visual: &mut gpui::VisualTestContext,
                                next_lib: std::path::PathBuf| {
            visual.update(|window, cx| {
                let suggest = view.read(cx).speaker_grouping.suggest.clone();
                suggest.update(cx, |input, cx| input.set_value("65", window, cx));
                view.update(cx, |v, cx| {
                    v.cancel_speaker_grouping_debounce();
                    v.library_switch = super::super::LibrarySwitch::Waiting(next_lib);
                    assert!(v.begin_save(CONTROL, cx));
                    v.speaker_grouping.in_flight_model = Some(model.clone());
                    v.on_speaker_grouping_save_finished(
                        Err(super::super::setup::SetupCause::Label(
                            Key::FeedbackCauseSettings,
                        )),
                        cx,
                    );
                });
                view.read(cx).page_scroll.scroll_to_top_of_item(
                    super::super::SpeechAndVoicesCard::Speakers.scroll_index(),
                );
                window.refresh();
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                assert_eq!(
                    tree.nodes[tree.find("status-speaker-grouping")].role,
                    "Alert"
                );
                assert_eq!(
                    &*view.read(cx).speaker_grouping.suggest.read(cx).value(),
                    "65"
                );
            });
        };

        // 1) Navigating away via request_page clears the failure and restores the saved 50/80 draft.
        inject_failed_65(visual, dir.path().join("switch-on-page-leave"));
        visual.update(|window, cx| {
            let switched = view.update(cx, |v, cx| {
                v.request_page(SettingsPage::General, true, window, cx)
            });
            assert!(switched);
            assert_eq!(view.read(cx).window_page, SettingsPage::General);
            assert!(!view.read(cx).speaker_grouping_has_unresolved_failure());
            assert!(!matches!(
                view.read(cx).library_switch,
                super::super::LibrarySwitch::Waiting(_)
            ));
            let returned = view.update(cx, |v, cx| {
                v.request_page(SettingsPage::SpeechAndVoices, true, window, cx)
            });
            assert!(returned);
            let v = view.read(cx);
            assert!(v.speaker_grouping.custom_open);
            assert_eq!(&*v.speaker_grouping.suggest.read(cx).value(), "50");
            assert_eq!(&*v.speaker_grouping.automatic.read(cx).value(), "80");

            // A subsequent blur must not retry the discarded 65/80 edit.
            v.speaker_grouping
                .suggest
                .clone()
                .update(cx, |_, cx| cx.emit(InputEvent::Blur));
        });
        visual.run_until_parked();
        visual.update(|_, cx| {
            let data_dir = &state.read(cx).paths().data_dir;
            assert_eq!(
                Config::load(data_dir).unwrap().speaker_grouping(&model),
                saved_custom
            );
        });

        // 2) Leaving Settings via on_leave_embedded also clears failure and restores saved 50/80 draft.
        inject_failed_65(visual, dir.path().join("switch-on-embedded-leave"));
        visual.update(|window, cx| {
            view.update(cx, |v, cx| v.on_leave_embedded(window, cx));
            let v = view.read(cx);
            assert!(!v.speaker_grouping_has_unresolved_failure());
            assert!(!matches!(
                v.library_switch,
                super::super::LibrarySwitch::Waiting(_)
            ));
            assert_eq!(&*v.speaker_grouping.suggest.read(cx).value(), "50");
            assert_eq!(&*v.speaker_grouping.automatic.read(cx).value(), "80");
        });

        // 3) Clicking Dismiss on a failed Custom edit restores saved 50/80 draft and focuses Custom radio.
        inject_failed_65(visual, dir.path().join("switch-on-custom-dismiss"));
        crate::ui::kit::dialog_gate::click(
            visual,
            "speaker-grouping-dismiss-error",
            gpui::Role::Button,
        );
        visual.run_until_parked();
        visual.update(|window, cx| {
            let v = view.read(cx);
            assert!(!v.speaker_grouping_has_unresolved_failure());
            assert!(v.speaker_grouping.custom_open);
            assert!(v.speaker_grouping.custom_focus.is_focused(window));
            assert_eq!(&*v.speaker_grouping.suggest.read(cx).value(), "50");
            assert_eq!(&*v.speaker_grouping.automatic.read(cx).value(), "80");
        });
    }

    #[gpui::test]
    fn autosave_preserves_trailing_decimal_separator_and_caret_while_typing(
        cx: &mut TestAppContext,
    ) {
        // R7 Astra M1: En-US trailing "." must survive 400 ms autosave so continuing with "5" saves 5.5%.
        let (_dir, model, state, view, visual) =
            custom_open_in_speech_and_voices(cx, SpeakerGrouping::STANDARD);
        visual.update(|window, cx| {
            let suggest = view.read(cx).speaker_grouping.suggest.clone();
            suggest.focus_handle(cx).focus(window, cx);
            suggest.update(cx, |input, cx| input.set_value("", window, cx));
        });
        super::super::tests::draw_twice(visual);
        visual.simulate_input("5.");
        visual.executor().advance_clock(AUTOSAVE_DEBOUNCE);
        visual.run_until_parked();
        visual.update(|window, cx| {
            let data_dir = &state.read(cx).paths().data_dir;
            assert_eq!(
                Config::load(data_dir).unwrap().speaker_grouping(&model),
                SpeakerGrouping::custom(Some(5.0), Some(80.0)).unwrap()
            );
            let suggest = &view.read(cx).speaker_grouping.suggest;
            assert_eq!(&*suggest.read(cx).value(), "5.");
            assert_eq!(suggest.read(cx).cursor(), 2);
            assert!(suggest.focus_handle(cx).is_focused(window));
        });
        visual.simulate_input("5");
        visual.executor().advance_clock(AUTOSAVE_DEBOUNCE);
        visual.run_until_parked();
        visual.update(|_, cx| {
            let suggest = &view.read(cx).speaker_grouping.suggest;
            assert_eq!(&*suggest.read(cx).value(), "5.5");
            let data_dir = &state.read(cx).paths().data_dir;
            assert_eq!(
                Config::load(data_dir).unwrap().speaker_grouping(&model),
                SpeakerGrouping::custom(Some(5.5), Some(80.0)).unwrap()
            );
        });

        // Pt-BR / Fr-FR decimal "," in both suggest and automatic fields must survive 400 ms autosave.
        let (_dir2, model2, state2, view2, visual2) =
            custom_open_in_speech_and_voices(cx, SpeakerGrouping::STANDARD);
        visual2.update(|window, cx| {
            crate::i18n::apply_locale(crate::i18n::Locale::PtBr, cx);
            let suggest = view2.read(cx).speaker_grouping.suggest.clone();
            suggest.focus_handle(cx).focus(window, cx);
            suggest.update(cx, |input, cx| input.set_value("", window, cx));
        });
        super::super::tests::draw_twice(visual2);
        visual2.simulate_input("5,");
        visual2.executor().advance_clock(AUTOSAVE_DEBOUNCE);
        visual2.run_until_parked();
        visual2.update(|window, cx| {
            let data_dir = &state2.read(cx).paths().data_dir;
            assert_eq!(
                Config::load(data_dir).unwrap().speaker_grouping(&model2),
                SpeakerGrouping::custom(Some(5.0), Some(80.0)).unwrap()
            );
            let suggest = &view2.read(cx).speaker_grouping.suggest;
            assert_eq!(&*suggest.read(cx).value(), "5,");
            assert_eq!(suggest.read(cx).cursor(), 2);
            assert!(suggest.focus_handle(cx).is_focused(window));
        });
        visual2.simulate_input("5");
        visual2.executor().advance_clock(AUTOSAVE_DEBOUNCE);
        visual2.run_until_parked();
        visual2.update(|window, cx| {
            let suggest = &view2.read(cx).speaker_grouping.suggest;
            assert_eq!(&*suggest.read(cx).value(), "5,5");
            let data_dir = &state2.read(cx).paths().data_dir;
            assert_eq!(
                Config::load(data_dir).unwrap().speaker_grouping(&model2),
                SpeakerGrouping::custom(Some(5.5), Some(80.0)).unwrap()
            );

            let automatic = view2.read(cx).speaker_grouping.automatic.clone();
            automatic.focus_handle(cx).focus(window, cx);
            automatic.update(cx, |input, cx| input.set_value("", window, cx));
        });
        super::super::tests::draw_twice(visual2);
        visual2.simulate_input("85,");
        visual2.executor().advance_clock(AUTOSAVE_DEBOUNCE);
        visual2.run_until_parked();
        visual2.update(|window, cx| {
            let data_dir = &state2.read(cx).paths().data_dir;
            assert_eq!(
                Config::load(data_dir).unwrap().speaker_grouping(&model2),
                SpeakerGrouping::custom(Some(5.5), Some(85.0)).unwrap()
            );
            let automatic = &view2.read(cx).speaker_grouping.automatic;
            assert_eq!(&*automatic.read(cx).value(), "85,");
            assert_eq!(automatic.read(cx).cursor(), 3);
            assert!(automatic.focus_handle(cx).is_focused(window));
        });
        visual2.simulate_input("5");
        visual2.executor().advance_clock(AUTOSAVE_DEBOUNCE);
        visual2.run_until_parked();
        visual2.update(|_, cx| {
            let automatic = &view2.read(cx).speaker_grouping.automatic;
            assert_eq!(&*automatic.read(cx).value(), "85,5");
            let data_dir = &state2.read(cx).paths().data_dir;
            assert_eq!(
                Config::load(data_dir).unwrap().speaker_grouping(&model2),
                SpeakerGrouping::custom(Some(5.5), Some(85.5)).unwrap()
            );
            crate::i18n::apply_locale(crate::i18n::Locale::EnUs, cx);
        });
    }

    #[gpui::test]
    fn blur_does_not_resubmit_unchanged_failed_custom_draft_while_enter_and_edits_do(
        cx: &mut TestAppContext,
    ) {
        // R8 Astra M1: focus transfer / Blur must not resubmit an unchanged failed Custom revision.
        let saved_custom = SpeakerGrouping::custom(Some(50.0), Some(80.0)).unwrap();
        let (dir, model, state, view, visual) = custom_open_in_speech_and_voices(cx, saved_custom);

        visual.update(|window, cx| {
            let suggest = view.read(cx).speaker_grouping.suggest.clone();
            suggest.focus_handle(cx).focus(window, cx);
            suggest.update(cx, |input, cx| input.set_value("", window, cx));
        });
        super::super::tests::draw_twice(visual);
        visual.simulate_input("65");
        visual.run_until_parked();
        visual.update(|window, cx| {
            let suggest = view.read(cx).speaker_grouping.suggest.clone();
            assert!(suggest.focus_handle(cx).is_focused(window));
            view.update(cx, |v, cx| {
                v.cancel_speaker_grouping_debounce();
                let rev = v.speaker_grouping.draft_revision;
                v.library_switch =
                    super::super::LibrarySwitch::Waiting(dir.path().join("switch-on-blur"));
                assert!(v.begin_save(CONTROL, cx));
                v.speaker_grouping.in_flight_model = Some(model.clone());
                v.speaker_grouping.in_flight_revision = Some(rev);
                v.on_speaker_grouping_save_finished(
                    Err(super::super::setup::SetupCause::Label(
                        Key::FeedbackCauseSettings,
                    )),
                    cx,
                );
                assert!(v.speaker_grouping_has_unresolved_failure());
                assert_eq!(v.speaker_grouping.failed_revision, Some(rev));
            });

            // Move focus away from the focused field (triggers InputEvent::Blur) before navigation.
            let other = view.read(cx).pane_focus.clone();
            other.focus(window, cx);
        });
        super::super::tests::draw_twice(visual);
        visual.run_until_parked();
        visual.update(|window, cx| {
            let v = view.read(cx);
            assert!(
                !v.speaker_grouping
                    .suggest
                    .focus_handle(cx)
                    .is_focused(window)
            );
            assert!(!v.saving.contains(CONTROL));
            assert_eq!(&*v.speaker_grouping.suggest.read(cx).value(), "65");
            let data_dir = &state.read(cx).paths().data_dir;
            assert_eq!(
                Config::load(data_dir).unwrap().speaker_grouping(&model),
                saved_custom
            );

            let switched = view.update(cx, |v, cx| {
                v.request_page(SettingsPage::General, true, window, cx)
            });
            assert!(switched);
            assert_eq!(view.read(cx).window_page, SettingsPage::General);
            assert!(!view.read(cx).speaker_grouping_has_unresolved_failure());
            assert!(!matches!(
                view.read(cx).library_switch,
                super::super::LibrarySwitch::Waiting(_)
            ));
            let returned = view.update(cx, |v, cx| {
                v.request_page(SettingsPage::SpeechAndVoices, true, window, cx)
            });
            assert!(returned);
            assert_eq!(
                &*view.read(cx).speaker_grouping.suggest.read(cx).value(),
                "50"
            );
        });

        // Explicit PressEnter retries an unchanged failed revision.
        visual.update(|window, cx| {
            let suggest = view.read(cx).speaker_grouping.suggest.clone();
            suggest.focus_handle(cx).focus(window, cx);
            suggest.update(cx, |input, cx| input.set_value("", window, cx));
        });
        super::super::tests::draw_twice(visual);
        visual.simulate_input("65");
        visual.run_until_parked();
        visual.update(|_, cx| {
            view.update(cx, |v, cx| {
                v.cancel_speaker_grouping_debounce();
                let rev = v.speaker_grouping.draft_revision;
                assert!(v.begin_save(CONTROL, cx));
                v.speaker_grouping.in_flight_model = Some(model.clone());
                v.speaker_grouping.in_flight_revision = Some(rev);
                v.on_speaker_grouping_save_finished(
                    Err(super::super::setup::SetupCause::Label(
                        Key::FeedbackCauseSettings,
                    )),
                    cx,
                );
                assert_eq!(v.speaker_grouping.failed_revision, Some(rev));
            });
        });
        visual.simulate_keystrokes("enter");
        visual.run_until_parked();
        let saved_65 = SpeakerGrouping::custom(Some(65.0), Some(80.0)).unwrap();
        visual.update(|_, cx| {
            let data_dir = &state.read(cx).paths().data_dir;
            assert_eq!(
                Config::load(data_dir).unwrap().speaker_grouping(&model),
                saved_65
            );
            assert!(!view.read(cx).speaker_grouping_has_unresolved_failure());
            assert!(view.read(cx).speaker_grouping.failed_revision.is_none());
        });

        // A subsequent edit after failure clears failed_revision and autosaves normally.
        visual.update(|window, cx| {
            let suggest = view.read(cx).speaker_grouping.suggest.clone();
            suggest.focus_handle(cx).focus(window, cx);
            suggest.update(cx, |input, cx| input.set_value("", window, cx));
        });
        super::super::tests::draw_twice(visual);
        visual.simulate_input("70");
        visual.run_until_parked();
        visual.update(|_, cx| {
            view.update(cx, |v, cx| {
                v.cancel_speaker_grouping_debounce();
                let rev = v.speaker_grouping.draft_revision;
                assert!(v.begin_save(CONTROL, cx));
                v.speaker_grouping.in_flight_model = Some(model.clone());
                v.speaker_grouping.in_flight_revision = Some(rev);
                v.on_speaker_grouping_save_finished(
                    Err(super::super::setup::SetupCause::Label(
                        Key::FeedbackCauseSettings,
                    )),
                    cx,
                );
                assert_eq!(v.speaker_grouping.failed_revision, Some(rev));
            });
        });
        visual.simulate_keystrokes("backspace");
        visual.simulate_input("2");
        visual.executor().advance_clock(AUTOSAVE_DEBOUNCE);
        visual.run_until_parked();
        visual.update(|_, cx| {
            let data_dir = &state.read(cx).paths().data_dir;
            assert_eq!(
                Config::load(data_dir).unwrap().speaker_grouping(&model),
                SpeakerGrouping::custom(Some(72.0), Some(80.0)).unwrap()
            );
            assert!(!view.read(cx).speaker_grouping_has_unresolved_failure());
            assert!(view.read(cx).speaker_grouping.failed_revision.is_none());
        });
    }
}
