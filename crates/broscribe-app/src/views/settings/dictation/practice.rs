//! A disposable shortcut rehearsal. Retain one local result and at most
//! three finish times per model and language until the pane loses focus.
use super::*;
use crate::dictation::{Failure, Notice, PracticeResult};
use crate::model_catalog::{ModelRow, ROLE_ASR};
use broscribe_platform::HotkeyKind;
use std::collections::BTreeMap;

pub(super) struct Pane {
    controller: Entity<DictationController>,
    last: Option<PracticeResult>,
    failure: Option<Key>,
    escape_down: bool,
    waits: BTreeMap<(String, Option<String>), Vec<u64>>,
    _subscriptions: [Subscription; 3],
}

impl Pane {
    fn stats(&self, model: &str, language: &Option<String>, cx: &App) -> String {
        let samples = self
            .waits
            .get(&(model.to_owned(), language.clone()))
            .map_or(&[][..], Vec::as_slice);
        if let [a, b, c] = samples {
            let mut times = [*a, *b, *c];
            times.sort_unstable();
            i18n::fmt(Key::PracticeMedian, &[("ms", &times[1].to_string())], cx)
        } else {
            i18n::fmt(
                Key::PracticeAttempts,
                &[("count", &samples.len().to_string())],
                cx,
            )
        }
    }

    fn accept(&mut self, result: PracticeResult) {
        // A quick finish can arrive before any microphone evidence.
        if result.first_signal_ms.is_some()
            && !result.mic_fallback
            && !result.channel_fallback
            && let (Some(model), Some(wait)) = (&result.model, result.final_wait_ms)
        {
            let recent = self
                .waits
                .entry((model.clone(), result.language.clone()))
                .or_default();
            if recent.len() == 3 {
                recent.remove(0);
            }
            recent.push(wait);
        }
        self.failure = None;
        self.last = Some(result);
    }
}

fn available(row: &ModelRow) -> bool {
    row.has_role(ROLE_ASR) && row.platform_supported && row.installed()
}

impl SettingsView {
    pub(super) fn shortcut_key(&self, shortcut: Shortcut, cx: &App) -> SharedString {
        let config = &self.state.read(cx).config().dictation;
        let host = self.dictation_host(cx);
        self.dictation_controller(cx)
            .filter(|_| shortcut.enabled(config))
            .and_then(|ctl| ctl.read(cx).desktop_shortcuts())
            .map(|desktop| desktop_key(&desktop, shortcut, i18n::locale(cx)))
            .unwrap_or_else(|| shortcuts::display(&shortcut.binding(config, host), host).into())
    }

    pub(super) fn practice_button(&self, cx: &Context<Self>) -> Button {
        let busy = self
            .dictation_controller(cx)
            .is_none_or(|ctl| ctl.read(cx).is_active());
        kit::design_button(
            "settings-practice",
            i18n::t(Key::PracticeOpen, cx),
            kit::ActionStyle {
                variant: kit::ActionVariant::Outline,
                disabled_reason: busy.then(|| i18n::t(Key::DictationTryBusy, cx).into()),
                ..Default::default()
            },
            cx,
            |this, window, cx| this.begin_practice(window, cx),
        )
    }

    fn begin_practice(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.active || self.window_page != SettingsPage::Dictation || !window.is_window_active()
        {
            return;
        }
        let Some(controller) = self.dictation_controller(cx) else {
            return;
        };
        self.stop_recording(cx);
        let owner = cx.entity_id();
        if !controller.update(cx, |ctl, cx| ctl.begin_practice(owner, cx)) {
            return;
        }
        let weak = controller.downgrade();
        let release = cx.on_release(move |_, cx| {
            if let Some(ctl) = weak.upgrade() {
                ctl.update(cx, |ctl, cx| ctl.leave_practice(owner, cx));
            }
        });
        let result = cx.subscribe(&controller, |this, ctl, result: &PracticeResult, cx| {
            if result.owner == cx.entity_id()
                && ctl
                    .read(cx)
                    .session()
                    .is_some_and(|s| s.serial == result.serial)
                && let Some(pane) = &mut this.dictation.practice
            {
                pane.accept(result.clone());
                cx.notify();
            }
        });
        let mut active = false;
        let status = cx.observe_in(&controller, window, move |this, ctl, window, cx| {
            if let Some(pane) = &mut this.dictation.practice {
                // Starting or ending a take replaces buttons. Keep keyboard
                // focus in the pane only if it was already there.
                let now = ctl.read(cx).is_active();
                if now != active && this.dictation.try_focus.contains_focused(window, cx) {
                    this.dictation.try_focus.focus(window, cx);
                }
                active = now;
                if let Some(s) = ctl.read(cx).session() {
                    if s.is_active() || matches!(s.phase, Phase::Failed(_)) {
                        pane.last = None;
                    }
                    pane.failure = match s.phase {
                        Phase::Failed(Failure::TemporaryIncomplete) => {
                            Some(Key::PracticeIncomplete)
                        }
                        Phase::Failed(failure) => Some(popup::failure_key(failure)),
                        _ => None,
                    };
                }
                cx.notify();
            }
        });
        self.dictation.practice = Some(Pane {
            controller,
            last: None,
            failure: None,
            escape_down: false,
            waits: BTreeMap::new(),
            _subscriptions: [release, result, status],
        });
        self.dictation.try_focus.focus(window, cx);
        cx.notify();
    }

    pub(in crate::views::settings) fn stop_practice(&mut self, cx: &mut Context<Self>) {
        if let Some(pane) = self.dictation.practice.take() {
            let owner = cx.entity_id();
            pane.controller
                .update(cx, |ctl, cx| ctl.leave_practice(owner, cx));
            cx.notify();
        }
    }

    fn leave_practice(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.stop_practice(cx);
        // The regular Dictation page uses the same focus handle.
        self.dictation.try_focus.focus(window, cx);
    }

    /// MainWindow offers unhandled Escape here even from the Settings sidebar.
    pub(crate) fn escape_practice(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(pane) = &mut self.dictation.practice else {
            return false;
        };
        // X11 can emit another unmarked key-down before releasing Escape.
        if pane.escape_down {
            return true;
        }
        if pane.controller.read(cx).is_active() {
            pane.escape_down = true;
            pane.controller.update(cx, |ctl, cx| ctl.cancel(cx));
            self.dictation.try_focus.focus(window, cx);
        } else {
            self.leave_practice(window, cx);
        }
        true
    }

    pub(crate) fn set_practice_escape_down(&mut self, down: bool) {
        if let Some(pane) = &mut self.dictation.practice {
            pane.escape_down = down;
        }
    }

    fn practice_controls(&self, ctl: &DictationController, cx: &Context<Self>) -> Div {
        let mut controls = row().child(kit::design_button(
            "practice-leave",
            i18n::t(Key::PracticeLeave, cx),
            kit::ActionStyle::default(),
            cx,
            Self::leave_practice,
        ));
        if let Some(session) = ctl.session().filter(|s| s.is_active()) {
            let serial = session.serial;
            controls = controls
                .child(kit::design_button(
                    "practice-cancel",
                    i18n::t(Key::CommonCancel, cx),
                    kit::ActionStyle {
                        variant: kit::ActionVariant::Outline,
                        ..Default::default()
                    },
                    cx,
                    move |this, window, cx| {
                        if let Some(pane) = &this.dictation.practice
                            && pane
                                .controller
                                .read(cx)
                                .session()
                                .is_some_and(|s| s.serial == serial && s.is_active())
                        {
                            pane.controller.update(cx, |ctl, cx| ctl.cancel(cx));
                            this.dictation.try_focus.focus(window, cx);
                        }
                    },
                ))
                .child(crate::views::dictation::live_status(session, cx));
        } else {
            controls = controls.child(kit::design_button(
                "practice-example",
                i18n::t(Key::PracticeExample, cx),
                kit::ActionStyle {
                    variant: kit::ActionVariant::Outline,
                    ..Default::default()
                },
                cx,
                |this, window, cx| {
                    if this.dictation.practice.is_some() {
                        this.request_page(SettingsPage::SpeechModels, true, window, cx);
                    }
                },
            ));
        }
        controls
    }

    fn practice_shortcuts(
        &self,
        mut card: Div,
        ctl: &DictationController,
        dict: &DictationConfig,
        cx: &Context<Self>,
    ) -> Div {
        let mut keys = row();
        for shortcut in Shortcut::ALL.into_iter().filter(|s| s.enabled(dict)) {
            keys = keys.child(text_line(
                ("practice-shortcut", shortcut as usize),
                Role::Label,
                format!(
                    "{} · {}",
                    i18n::t(shortcut_name(shortcut), cx),
                    self.shortcut_key(shortcut, cx)
                ),
            ));
        }
        card = card.child(keys);
        if let Some(kind) = ctl.practice_key() {
            let key = shortcut_name(match kind {
                HotkeyKind::Hold => Shortcut::Hold,
                HotkeyKind::Toggle => Shortcut::Toggle,
                HotkeyKind::AiToggle => Shortcut::Ai,
            });
            card = card.child(muted(
                "practice-key",
                i18n::fmt(Key::PracticeDetected, &[("shortcut", i18n::t(key, cx))], cx),
                cx,
            ));
        }
        if ctl.practice_too_short() {
            card = card.child(
                muted("practice-short", i18n::t(Key::PracticeTooShort, cx), cx).whitespace_normal(),
            );
        }
        card
    }

    fn switch_practice_model(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(pane) = &self.dictation.practice else {
            return;
        };
        let app = self.state.read(cx);
        if !pane.controller.read(cx).is_active()
            && !self.saving.contains(MODEL)
            && app
                .model_catalog()
                .read(cx)
                .list()
                .rows
                .iter()
                .any(|r| r.id == id && available(r))
        {
            let selected = (id != app.config().profile.asr).then(|| id.to_owned());
            self.dictation.try_focus.focus(window, cx);
            self.save_dictation(MODEL, move |c| c.asr_model = selected, cx);
        }
    }

    fn practice_models(
        &self,
        pane: &Pane,
        model: &str,
        dict: &DictationConfig,
        cx: &Context<Self>,
    ) -> Div {
        let langs = dict.language.as_ref().map_or_else(
            || self.configured_speech_languages(cx),
            |tag| vec![tag.clone()],
        );
        let mut models = settings_card(cx).child(settings_card_row(false, cx).child(
            muted("practice-compare", i18n::t(Key::PracticeCompare, cx), cx).whitespace_normal(),
        ));
        let catalog = self.state.read(cx).model_catalog().read(cx);
        if catalog.loaded()
            && catalog.error().is_none()
            && !catalog
                .list()
                .rows
                .iter()
                .any(|r| r.id == model && available(r))
        {
            models = models.child(settings_card_row(true, cx).child(kit::status_line(
                "practice-missing",
                StatusKind::Attention,
                i18n::t(Key::PracticeMissing, cx),
                cx,
            )));
        }
        let catalog = catalog.list();
        for (i, item) in catalog.rows.iter().filter(|row| available(row)).enumerate() {
            let name = catalog.model_name_or_id(&item.id);
            let coverage: Vec<_> = langs
                .iter()
                .map(|lang| {
                    super::super::speech_models::language_score_badge_parts(item, lang, cx).1
                })
                .collect();
            let stats = pane.stats(&item.id, &dict.language, cx);
            let mut line = row()
                .child(text_line(("practice-model", i), Role::Label, name))
                .child(muted(("practice-stats", i), stats, cx));
            if item.id != model
                && !pane.controller.read(cx).is_active()
                && !self.saving.contains(MODEL)
            {
                let id = item.id.clone();
                line = line.child(kit::design_button(
                    ("practice-use", i),
                    i18n::t(Key::PracticeUse, cx),
                    kit::ActionStyle {
                        variant: kit::ActionVariant::Outline,
                        ..Default::default()
                    },
                    cx,
                    move |this, window, cx| this.switch_practice_model(&id, window, cx),
                ));
            }
            models = models.child(settings_card_row(true, cx).child(line).child(
                muted(("practice-coverage", i), coverage.join(" · "), cx).whitespace_normal(),
            ));
        }
        models
    }

    pub(super) fn render_practice(
        &self,
        pane: &Pane,
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        let ctl = pane.controller.read(cx);
        let locale = i18n::locale(cx);
        let config = self.state.read(cx).config();
        let dict = &config.dictation;
        let model = dict.asr_model.as_ref().unwrap_or(&config.profile.asr);
        let catalog = self.state.read(cx).model_catalog().read(cx).list();
        let language = |tag: Option<&str>| {
            tag.map_or_else(
                || i18n::t_in(locale, Key::SelectLanguageAutomatic).to_owned(),
                |tag| crate::ui::format::language_display_name_in(locale, tag),
            )
        };
        let mic = mic_options_in(locale, self.mics.devices.as_deref(), dict.mic.as_deref())
            .into_iter()
            .find(|item| item.target == dict.mic)
            .map(|item| item.label)
            .unwrap_or_default();
        let description = format!(
            "{} · {} · {}",
            catalog.model_name_or_id(model),
            language(dict.language.as_deref()),
            mic
        );
        let enabled = shortcuts::any_enabled(dict);
        let hint = if enabled {
            Key::PracticeHint
        } else {
            Key::DictationOffHeading
        };
        let mut card = settings_card_row(false, cx)
            .child(self.practice_controls(ctl, cx))
            .child(muted("practice-hint", i18n::t(hint, cx), cx).whitespace_normal())
            .child(text_line("practice-device", Role::Label, description).whitespace_normal());
        for (i, notice) in ctl.notices(cx).into_iter().enumerate() {
            if notice != Notice::Accessibility {
                card = card.child(kit::status_line(
                    ("practice-notice", i),
                    StatusKind::Attention,
                    crate::views::dictation::notice_text(notice, locale),
                    cx,
                ));
            }
        }
        if enabled {
            card = self.practice_shortcuts(card, ctl, dict, cx);
        }
        if let Some(failure) = pane.failure {
            card = card.child(error_line("practice-error", i18n::t(failure, cx), cx));
        }
        if let Some(last) = &pane.last {
            let actual = last.model.as_deref().map_or_else(
                || i18n::t(Key::PracticeUnknown, cx).to_owned(),
                |id| catalog.model_name_or_id(id),
            );
            let timing = |ms: Option<u64>| {
                ms.map_or_else(
                    || i18n::t(Key::PracticeUnknown, cx).to_owned(),
                    |ms| format!("{ms} ms"),
                )
            };
            let label = i18n::fmt(
                Key::PracticeTiming,
                &[
                    ("model", &actual),
                    ("language", &language(last.language.as_deref())),
                    ("open", &timing(last.first_signal_ms)),
                    ("wait", &timing(last.final_wait_ms)),
                ],
                cx,
            );
            card = card
                .child(
                    text_line("practice-text", Role::Status, last.text.clone()).whitespace_normal(),
                )
                .child(muted("practice-time", label, cx).whitespace_normal());
            if last.mic_fallback || last.channel_fallback {
                card = card.child(kit::status_line(
                    "practice-fallback",
                    StatusKind::Attention,
                    i18n::t(Key::PracticeFallback, cx),
                    cx,
                ));
            }
        }
        div()
            .flex()
            .flex_col()
            .gap(kit::SPACE_2)
            .id("practice")
            .track_focus(&self.dictation.try_focus)
            .child(settings_card(cx).child(card))
            .child(self.practice_models(pane, model, dict, cx))
            .children(self.setting_notice(MODEL, cx))
    }
}
