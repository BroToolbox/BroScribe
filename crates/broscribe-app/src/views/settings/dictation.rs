//! Settings › Dictation (D14, D15, D17, D18): the three shortcuts, the
//! popup, microphone and sound, language and translation, text, pasting,
//! Recent and the speech model. Every change saves through `Config::update`.

use broscribe_core::config::Config;
use broscribe_core::dictation::DICTATION_AUDIO_LEFT;
use broscribe_core::dictation_config::{
    DictationAfterAction, DictationAudioRetention, DictationConfig, DictationPopupMode,
    DictationPopupPosition, DictationSound, DictationTranslateMode, DictationUnloadPolicy,
};
use broscribe_platform::{HostPlatform, HotkeyModifiers};
use gpui::{KeyDownEvent, rems};

use crate::dictation::shortcuts::{self, RecordRefusal, Shortcut};
use crate::dictation::{DictationController, Phase, RecentsFailure};
use crate::i18n::{self, Key, Locale};
use crate::ui::kit::ChoiceGroup;
use crate::ui::select::{OptionItem, Picker};
use crate::views::dictation::popup::{self, Palette};
use crate::views::dictation::{desktop_key, keycap, notice_rows, shortcut_name};

use super::render::{settings_card, settings_card_row, settings_section, switch_setting};
use super::*;

mod practice;

const SHORTCUTS: &str = "dictation-shortcuts";
const POPUP: &str = "dictation-popup";
const SOUND: &str = "dictation-sound";
const LANGUAGE: &str = "dictation-language";
const TEXT: &str = "dictation-text";
const OUTPUT: &str = "dictation-output";
const RECENT: &str = "dictation-recent";
const MODEL: &str = "dictation-model";

/// The page's own state: the shortcut being recorded and what it answered.
pub(super) struct DictationSettings {
    practice: Option<practice::Pane>,
    recording: Option<Shortcut>,
    refusal: Option<(Shortcut, RecordRefusal)>,
    recorder_focus: FocusHandle,
    /// Ends recording when the recorder loses focus.
    recorder_blur: Option<Subscription>,
    /// Holds the keyboard during Try now, so Esc reaches it.
    try_focus: FocusHandle,
    clear_focus: FocusHandle,
    unload: Option<(StatusKind, Key)>,
    /// A Free now request is in flight.
    unloading: bool,
}

impl DictationSettings {
    pub(super) fn new(cx: &mut App) -> Self {
        Self {
            practice: None,
            recording: None,
            refusal: None,
            recorder_focus: cx.focus_handle(),
            recorder_blur: None,
            try_focus: cx.focus_handle(),
            clear_focus: cx.focus_handle(),
            unload: None,
            unloading: false,
        }
    }

    pub(super) fn is_recording(&self) -> bool {
        self.recording.is_some()
    }
}

fn refusal_text(refusal: RecordRefusal, host: HostPlatform, locale: Locale) -> String {
    match refusal {
        RecordRefusal::Escape => i18n::t_in(locale, Key::SettingsDictationRefuseEscape).into(),
        RecordRefusal::NeedsModifier => i18n::t_in(
            locale,
            if host == HostPlatform::MacOs {
                Key::SettingsDictationRefuseModifierMac
            } else {
                Key::SettingsDictationRefuseModifierOther
            },
        )
        .into(),
        RecordRefusal::Unsupported => {
            i18n::t_in(locale, Key::SettingsDictationRefuseUnsupported).into()
        }
        RecordRefusal::Conflict(other) => i18n::fmt_in(
            locale,
            Key::SettingsDictationRefuseConflict,
            &[("shortcut", i18n::t_in(locale, shortcut_name(other)))],
        ),
    }
}

fn shortcut_note(shortcut: Shortcut, locale: Locale) -> String {
    match shortcut {
        Shortcut::Hold => i18n::t_in(locale, Key::SettingsDictationHoldNote).into(),
        Shortcut::Toggle => i18n::t_in(locale, Key::SettingsDictationToggleNote).into(),
        Shortcut::Ai => i18n::fmt_in(
            locale,
            Key::SettingsDictationAiNote,
            &[("page", SettingsPage::SummariesAndAi.title_in(locale))],
        ),
    }
}

/// Whether turning `shortcut` on would reuse another enabled shortcut's keys.
fn enable_conflict(
    config: &DictationConfig,
    shortcut: Shortcut,
    host: HostPlatform,
) -> Option<Shortcut> {
    let mut next = config.clone();
    shortcut.set_enabled(&mut next, true);
    let custom = shortcut.custom_key(config).map(str::to_owned);
    match shortcuts::with_chord(&next, shortcut, custom, host) {
        Err(RecordRefusal::Conflict(other)) => Some(other),
        _ => None,
    }
}

fn popup_mode_label(mode: DictationPopupMode) -> Key {
    match mode {
        DictationPopupMode::None => Key::SettingsDictationPopupNone,
        DictationPopupMode::Minimal => Key::SettingsDictationPopupMinimal,
        DictationPopupMode::WithText => Key::SettingsDictationPopupWithText,
    }
}

fn popup_mode_note(mode: DictationPopupMode) -> Key {
    match mode {
        DictationPopupMode::None => Key::SettingsDictationPopupNoneNote,
        DictationPopupMode::Minimal => Key::SettingsDictationPopupMinimalNote,
        DictationPopupMode::WithText => Key::SettingsDictationPopupWithTextNote,
    }
}

fn position_label(position: DictationPopupPosition) -> Key {
    match position {
        DictationPopupPosition::Bottom => Key::SettingsDictationPositionBottom,
        DictationPopupPosition::Top => Key::SettingsDictationPositionTop,
        DictationPopupPosition::Notch => Key::SettingsDictationPositionNotch,
    }
}

const UNLOAD_CHOICES: [(DictationUnloadPolicy, Key); 6] = [
    (
        DictationUnloadPolicy::Immediate,
        Key::SettingsDictationUnloadImmediate,
    ),
    (
        DictationUnloadPolicy::Minutes(2),
        Key::SettingsDictationUnload2,
    ),
    (
        DictationUnloadPolicy::Minutes(5),
        Key::SettingsDictationUnload5,
    ),
    (
        DictationUnloadPolicy::Minutes(15),
        Key::SettingsDictationUnload15,
    ),
    (
        DictationUnloadPolicy::Minutes(60),
        Key::SettingsDictationUnload60,
    ),
    (
        DictationUnloadPolicy::Never,
        Key::SettingsDictationUnloadNever,
    ),
];

const AUDIO_CHOICES: [(DictationAudioRetention, Key); 4] = [
    (
        DictationAudioRetention::Never,
        Key::SettingsDictationAudioNever,
    ),
    (
        DictationAudioRetention::Days3,
        Key::SettingsDictationAudio3d,
    ),
    (
        DictationAudioRetention::Weeks2,
        Key::SettingsDictationAudio2w,
    ),
    (
        DictationAudioRetention::Months3,
        Key::SettingsDictationAudio3m,
    ),
];

const HISTORY_CHOICES: [u16; 5] = [5, 10, 25, 50, 100];

/// Whether an AI provider is turned on and consented, as translation and
/// rewriting need.
fn ai_ready(config: &Config) -> bool {
    config.providers.values().any(|p| p.is_consented())
}

/// `what` failed for a reason told without the history's file names.
fn recents_failure(what: Key, error: broscribe_core::Error) -> SettingNotice {
    let cause = match error.code() {
        "io" => setup::SetupCause::core(error),
        "dictation_busy" => setup::SetupCause::Label(Key::FeedbackCauseBusy),
        _ => setup::SetupCause::Label(Key::FeedbackCauseFile),
    };
    SettingNotice::Failure(what, cause)
}

impl SettingsView {
    fn dictation_controller(&self, cx: &App) -> Option<Entity<DictationController>> {
        self.state.read(cx).dictation().cloned()
    }

    fn dictation_host(&self, cx: &App) -> HostPlatform {
        self.dictation_controller(cx)
            .map_or_else(NativePlatform::host_platform, |ctl| ctl.read(cx).host())
    }

    /// Saves one dictation setting; the whole section shows its progress.
    fn save_dictation(
        &mut self,
        control: &'static str,
        edit: impl FnOnce(&mut DictationConfig) + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        self.try_apply_setting(
            control,
            move |config| {
                edit(&mut config.dictation);
                config.dictation.validate()
            },
            cx,
        );
    }

    pub(super) fn append_dictation_pane(
        &self,
        content: kit::ScrollArea,
        cx: &mut Context<Self>,
    ) -> kit::ScrollArea {
        if let Some(pane) = &self.dictation.practice {
            return content.child(self.render_practice(pane, cx));
        }
        content
            .child(self.render_dictation_try(cx))
            .child(self.render_dictation_shortcuts(cx))
            .child(self.render_dictation_popup(cx))
            .child(self.render_dictation_sound(cx))
            .child(self.render_dictation_language(cx))
            .child(self.render_dictation_text(cx))
            .child({
                // The word list helps only if the speech model dictation uses takes hints.
                let config = self.state.read(cx).config();
                let asr = config
                    .dictation
                    .asr_model
                    .clone()
                    .unwrap_or_else(|| config.profile.asr.clone());
                self.render_word_list_section_for(&asr, cx)
            })
            .child(self.render_dictation_output(cx))
            .child(self.render_dictation_recent(cx))
            .child(self.render_dictation_model(cx))
    }

    fn render_dictation_try(&self, cx: &mut Context<Self>) -> Div {
        let locale = i18n::locale(cx);
        let controller = self.dictation_controller(cx);
        let busy = controller
            .as_ref()
            .and_then(|ctl| ctl.read(cx).session().map(|s| (s.is_test(), s.phase)));
        let stop_id = controller
            .as_ref()
            .and_then(|ctl| ctl.read(cx).desktop_stop_id());
        let label = match busy {
            _ if stop_id.is_some() => Key::DictationStop,
            Some((true, Phase::Arming | Phase::Listening)) => Key::DictationTryFinish,
            _ => Key::SettingsDictationTryNow,
        };
        let disabled = controller.is_none()
            || busy.is_some_and(|(test, phase)| {
                (!test && stop_id.is_none() && matches!(phase, Phase::Arming | Phase::Listening))
                    || phase == Phase::Writing
            });
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(kit::SPACE_2)
            // Esc cancels the test even with every shortcut (and so the
            // global Escape) off.
            .track_focus(&self.dictation.try_focus)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if event.keystroke.key != "escape" || event.keystroke.modifiers.modified() {
                    return;
                }
                let Some(controller) = this.dictation_controller(cx) else {
                    return;
                };
                if controller
                    .read(cx)
                    .session()
                    .is_some_and(|s| s.can_cancel())
                {
                    controller.update(cx, |ctl, cx| ctl.escape(cx));
                    cx.stop_propagation();
                }
            }))
            .child(kit::design_button(
                "settings-dictation-try",
                i18n::t_in(locale, label),
                kit::ActionStyle {
                    variant: kit::ActionVariant::Outline,
                    disabled_reason: disabled
                        .then(|| i18n::t_in(locale, Key::DictationTryBusy).into()),
                    ..kit::ActionStyle::default()
                },
                cx,
                move |this, window, cx| {
                    if let Some(controller) = this.dictation_controller(cx) {
                        this.dictation.try_focus.focus(window, cx);
                        controller.update(cx, |ctl, cx| ctl.try_or_stop(stop_id, cx));
                    }
                },
            ))
            .child(self.practice_button(cx))
            .children(
                controller
                    .as_ref()
                    .and_then(|ctl| ctl.read(cx).session())
                    .map(|s| crate::views::dictation::live_status(s, cx)),
            )
    }

    fn render_shortcut_row(
        &self,
        shortcut: Shortcut,
        divided: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let locale = i18n::locale(cx);
        let host = self.dictation_host(cx);
        let config = self.state.read(cx).config().dictation.clone();
        let index = shortcut as usize;
        let enabled = shortcut.enabled(&config);
        let saving = self.saving.contains(SHORTCUTS);
        let name = i18n::t_in(locale, shortcut_name(shortcut));
        let recording = self.dictation.recording == Some(shortcut);
        let key = self.shortcut_key(shortcut, cx);
        let keys = if recording {
            div()
                .id("settings-dictation-recorder")
                .track_focus(&self.dictation.recorder_focus)
                .on_key_down(cx.listener(Self::record_shortcut))
                .role(Role::Group)
                .aria_label(i18n::t_in(locale, Key::SettingsDictationPressKeysNote))
                .px(kit::SPACE_2)
                .rounded(px(4.))
                .border_1()
                .border_color(crate::ui::brand::brand(cx).primary)
                .text_role(TextRole::Caption)
                .child(i18n::t_in(locale, Key::SettingsDictationPressKeys))
                .into_any_element()
        } else {
            keycap(key.clone(), cx)
                .id(("settings-dictation-key", index))
                .spoken(Role::Label, key)
                .into_any_element()
        };
        // Hold-to-talk uses the platform's one watchable key: no recorder.
        let change = shortcut.recordable().then(|| {
            kit::design_button(
                ("settings-dictation-change", index),
                i18n::t_in(locale, Key::SettingsDictationChange),
                kit::ActionStyle {
                    variant: kit::ActionVariant::Ghost,
                    ..kit::ActionStyle::default()
                },
                cx,
                move |this, window, cx| this.start_recording(shortcut, window, cx),
            )
            .accessibility_label(i18n::fmt_in(
                locale,
                Key::SettingsDictationChangeAria,
                &[("shortcut", name)],
            ))
            .disabled(saving || recording)
        });
        let reset = shortcut.is_custom(&config).then(|| {
            kit::text_action(
                ("settings-dictation-default", index),
                i18n::t_in(locale, Key::SettingsDictationUseDefault),
                cx,
                move |this, _, cx| {
                    let config = this.state.read(cx).config().dictation.clone();
                    match shortcuts::with_chord(&config, shortcut, None, host) {
                        Ok(_) => {
                            this.dictation.refusal = None;
                            this.save_dictation(SHORTCUTS, move |c| shortcut.set_key(c, None), cx);
                        }
                        Err(refusal) => {
                            this.dictation.refusal = Some((shortcut, refusal));
                            cx.notify();
                        }
                    }
                },
            )
        });
        let switch = Switch::new(("settings-dictation-shortcut", index))
            .when(self.use_vertical_fields(cx), |s| s.large())
            .accessibility_label(name)
            .checked(enabled)
            .disabled(saving)
            .on_change(cx.listener(move |this, on: &bool, _, cx| {
                let on = *on;
                let config = this.state.read(cx).config().dictation.clone();
                if on && let Some(other) = enable_conflict(&config, shortcut, host) {
                    this.dictation.refusal = Some((shortcut, RecordRefusal::Conflict(other)));
                    cx.notify();
                    return;
                }
                this.dictation.refusal = None;
                this.save_dictation(SHORTCUTS, move |c| shortcut.set_enabled(c, on), cx);
            }));
        let refusal = self
            .dictation
            .refusal
            .filter(|(s, _)| *s == shortcut)
            .map(|(_, refusal)| {
                kit::status_line(
                    ("settings-dictation-refusal", index),
                    StatusKind::Attention,
                    refusal_text(refusal, host, locale),
                    cx,
                )
            });
        settings_card_row(divided, cx)
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(kit::CONTROL_GAP)
                    .child(
                        kit::stack()
                            .flex_grow(1.)
                            .flex_basis(rems(14.))
                            .min_w_0()
                            .gap_0()
                            .child(
                                text_line(
                                    ("settings-dictation-shortcut-name", index),
                                    Role::Label,
                                    name,
                                )
                                .text_role(TextRole::Label)
                                .when(!enabled, |el| el.text_color(cx.theme().muted_foreground)),
                            )
                            .child(
                                muted(
                                    ("settings-dictation-shortcut-note", index),
                                    if recording {
                                        i18n::t_in(locale, Key::SettingsDictationPressKeysNote)
                                            .into()
                                    } else {
                                        shortcut_note(shortcut, locale)
                                    },
                                    cx,
                                )
                                .whitespace_normal(),
                            ),
                    )
                    .child(keys)
                    .children(change)
                    .children(reset)
                    .child(kit::focus_target(switch)),
            )
            .children(refusal)
    }

    /// Starts recording `shortcut`: global shortcuts wait meanwhile, and
    /// leaving the recorder (Tab, a click elsewhere) ends it.
    fn start_recording(&mut self, shortcut: Shortcut, window: &mut Window, cx: &mut Context<Self>) {
        self.dictation.recording = Some(shortcut);
        self.dictation.refusal = None;
        self.dictation.recorder_focus.focus(window, cx);
        self.dictation.recorder_blur = Some(cx.on_blur(
            &self.dictation.recorder_focus,
            window,
            |this, _, cx| this.stop_recording(cx),
        ));
        if let Some(controller) = self.dictation_controller(cx) {
            controller.update(cx, |ctl, cx| ctl.set_recording_shortcut(true, cx));
        }
        cx.notify();
    }

    /// Ends recording, keeping the current keys, and lets shortcuts work again.
    pub(super) fn stop_recording(&mut self, cx: &mut Context<Self>) {
        self.dictation.recorder_blur = None;
        if self.dictation.recording.take().is_none() {
            return;
        }
        if let Some(controller) = self.dictation_controller(cx) {
            controller.update(cx, |ctl, cx| ctl.set_recording_shortcut(false, cx));
        }
        cx.notify();
    }

    fn record_shortcut(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let Some(shortcut) = self.dictation.recording else {
            return;
        };
        let keystroke = &event.keystroke;
        // Tab and Shift+Tab end recording and move focus on as usual.
        if event.keystroke.key == "tab"
            && !(keystroke.modifiers.control
                || keystroke.modifiers.alt
                || keystroke.modifiers.platform)
        {
            self.stop_recording(cx);
            return;
        }
        cx.stop_propagation();
        let modifiers = HotkeyModifiers {
            ctrl: keystroke.modifiers.control,
            option: keystroke.modifiers.alt,
            shift: keystroke.modifiers.shift,
            command: keystroke.modifiers.platform,
        };
        let Some(result) = shortcuts::chord_from_keystroke(&keystroke.key, modifiers) else {
            return;
        };
        if result == Err(RecordRefusal::Escape) && !keystroke.modifiers.modified() {
            // Esc keeps the current keys.
            self.dictation.refusal = None;
            self.stop_recording(cx);
            return;
        }
        let config = self.state.read(cx).config().dictation.clone();
        let host = self.dictation_host(cx);
        match result.and_then(|chord| {
            shortcuts::with_chord(&config, shortcut, Some(chord.clone()), host).map(|_| chord)
        }) {
            Ok(chord) => {
                self.dictation.refusal = None;
                self.stop_recording(cx);
                self.save_dictation(SHORTCUTS, move |c| shortcut.set_key(c, Some(chord)), cx);
            }
            Err(refusal) => {
                self.dictation.refusal = Some((shortcut, refusal));
                cx.notify();
            }
        }
    }

    fn render_dictation_shortcuts(&self, cx: &mut Context<Self>) -> Div {
        let locale = i18n::locale(cx);
        let config = self.state.read(cx).config().dictation.clone();
        let host = self.dictation_host(cx);
        let capabilities = self
            .dictation_controller(cx)
            .map(|ctl| ctl.read(cx).capabilities().clone())
            .unwrap_or_default();
        let cancel_row = settings_card_row(true, cx).child(kit::field_row(
            "settings-dictation-cancel-title",
            i18n::t_in(locale, Key::SettingsDictationCancelTitle),
            Some((
                "settings-dictation-cancel-note".into(),
                i18n::t_in(locale, Key::SettingsDictationCancelNote).into(),
            )),
            false,
            |_| {
                let esc: SharedString = shortcuts::display(
                    &broscribe_platform::HotkeyBinding {
                        modifiers: HotkeyModifiers::default(),
                        key: broscribe_platform::HotkeyKey::Esc,
                    },
                    host,
                )
                .into();
                keycap(esc.clone(), cx)
                    .id("settings-dictation-cancel-key")
                    .spoken(Role::Label, esc)
            },
            cx,
        ));
        let mut notes = Vec::new();
        if !shortcuts::any_enabled(&config) {
            notes.push(kit::status_line(
                "settings-dictation-all-off",
                StatusKind::Attention,
                i18n::t_in(locale, Key::DictationOffNotice),
                cx,
            ));
        }
        let notices = self
            .dictation_controller(cx)
            .map(|ctl| {
                notice_rows(
                    "settings-dictation-notice",
                    "settings-dictation-notice-open",
                    &ctl,
                    locale,
                    cx,
                )
            })
            .unwrap_or_default();
        let platform_key = if capabilities.requires_input_monitoring
            || capabilities.requires_accessibility_for_paste
        {
            (!notices.needs_permission).then_some(Key::SettingsDictationPermissionNoteMac)
        } else if capabilities.notes.is_some() {
            Some(if host == HostPlatform::Linux {
                Key::SettingsDictationDesktopNoteLinux
            } else {
                Key::SettingsDictationDesktopNote
            })
        } else if !capabilities.hold_supported && host != HostPlatform::MacOs {
            Some(Key::SettingsDictationHoldUnsupported)
        } else {
            None
        };
        let card = settings_card(cx)
            .children(
                Shortcut::ALL
                    .into_iter()
                    .enumerate()
                    .map(|(i, shortcut)| self.render_shortcut_row(shortcut, i > 0, cx)),
            )
            .child(cancel_row);
        settings_section(
            "settings-dictation-shortcuts-heading",
            i18n::t_in(locale, Key::SettingsDictationShortcutsHeading),
            None,
            card,
            cx,
        )
        .children(platform_key.map(|key| {
            muted(
                "settings-dictation-platform-note",
                i18n::t_in(locale, key),
                cx,
            )
            .whitespace_normal()
        }))
        .children(notes)
        .children(notices.rows)
        .children(self.setting_notice(SHORTCUTS, cx))
    }

    fn render_dictation_popup(&self, cx: &mut Context<Self>) -> Div {
        let locale = i18n::locale(cx);
        let config = self.state.read(cx).config().dictation.clone();
        let saving = self.saving.contains(POPUP);
        let (supported, notch, host) = self
            .dictation_controller(cx)
            .map(|ctl| {
                let ctl = ctl.read(cx);
                (ctl.popup_supported(), ctl.has_notch(), ctl.host())
            })
            .unwrap_or((false, false, NativePlatform::host_platform()));
        let vertical = self.use_vertical_fields(cx);
        let title = i18n::t_in(locale, Key::SettingsDictationPopupTitle);
        let mut modes =
            ChoiceGroup::new(kit::choice_row(), "settings-dictation-popup-mode", title).segmented();
        for (index, mode) in [
            DictationPopupMode::None,
            DictationPopupMode::Minimal,
            DictationPopupMode::WithText,
        ]
        .into_iter()
        .enumerate()
        {
            modes = modes.option(kit::radio_option(
                ("dictation-popup-mode", index),
                i18n::t_in(locale, popup_mode_label(mode)),
                config.popup == mode,
                !saving && supported,
                cx,
                move |this, _, cx| this.save_dictation(POPUP, move |c| c.popup = mode, cx),
            ));
        }
        let position_title = i18n::t_in(locale, Key::SettingsDictationPositionTitle);
        let mut positions = ChoiceGroup::new(
            kit::choice_row(),
            "settings-dictation-position",
            position_title,
        )
        .segmented();
        let offered: &[DictationPopupPosition] = if host == HostPlatform::MacOs {
            &[
                DictationPopupPosition::Bottom,
                DictationPopupPosition::Top,
                DictationPopupPosition::Notch,
            ]
        } else {
            &[DictationPopupPosition::Bottom, DictationPopupPosition::Top]
        };
        for (index, position) in offered.iter().copied().enumerate() {
            let available = position != DictationPopupPosition::Notch || notch;
            positions = positions.option(kit::radio_option(
                ("dictation-popup-position", index),
                i18n::t_in(locale, position_label(position)),
                config.position == position,
                !saving && supported && config.popup != DictationPopupMode::None && available,
                cx,
                move |this, _, cx| this.save_dictation(POPUP, move |c| c.position = position, cx),
            ));
        }
        let position_note = if config.position == DictationPopupPosition::Notch {
            Key::SettingsDictationPositionNotchNote
        } else {
            Key::SettingsDictationPositionNote
        };
        let card = settings_card(cx)
            .child(settings_card_row(false, cx).child(kit::field_row(
                "settings-dictation-popup-title",
                title,
                Some((
                    "settings-dictation-popup-note".into(),
                    i18n::t_in(locale, popup_mode_note(config.popup)).into(),
                )),
                vertical,
                |_| modes,
                cx,
            )))
            .child(
                settings_card_row(true, cx)
                    .child(kit::field_row(
                        "settings-dictation-position-title",
                        position_title,
                        Some((
                            "settings-dictation-position-note".into(),
                            i18n::t_in(locale, position_note).into(),
                        )),
                        vertical,
                        |_| positions,
                        cx,
                    ))
                    .when(host == HostPlatform::MacOs && !notch, |row| {
                        row.child(muted(
                            "settings-dictation-no-notch",
                            i18n::t_in(locale, Key::SettingsDictationNoNotch),
                            cx,
                        ))
                    }),
            )
            .when(
                supported && config.popup != DictationPopupMode::None,
                |card| {
                    card.child(
                        settings_card_row(true, cx)
                            .child(self.render_popup_preview(&config, notch, cx)),
                    )
                },
            );
        settings_section(
            "settings-dictation-popup-heading",
            i18n::t_in(locale, Key::SettingsDictationPopupHeading),
            None,
            card,
            cx,
        )
        .when(!supported, |el| {
            el.child(kit::status_line(
                "settings-dictation-popup-unsupported",
                StatusKind::Attention,
                i18n::t_in(locale, Key::SettingsDictationPopupUnsupported),
                cx,
            ))
        })
        .children(self.setting_notice(POPUP, cx))
    }

    /// A still picture of the popup with sample text: the theme's pill, or
    /// the black notch panel. Nothing in it moves.
    fn render_popup_preview(
        &self,
        config: &DictationConfig,
        notch: bool,
        cx: &App,
    ) -> Stateful<Div> {
        let locale = i18n::locale(cx);
        let in_notch = notch && config.position == DictationPopupPosition::Notch;
        let palette = Palette::new(in_notch, cx);
        let with_text = config.popup == DictationPopupMode::WithText;
        let bar = div()
            .h(rems(2.75))
            .px(kit::SPACE_3)
            .flex()
            .items_center()
            .gap(kit::SPACE_2)
            .child(popup::popup_face(Phase::Listening, palette))
            .child(
                div()
                    .flex_1()
                    .flex()
                    .justify_center()
                    .child(popup::level_bars(4, palette)),
            )
            .child(
                div()
                    .px(px(6.))
                    .rounded_full()
                    .bg(palette.chip)
                    .text_color(palette.accent)
                    .text_role(TextRole::Mono)
                    .child(i18n::t_in(locale, Key::DictationPopupOriginal)),
            );
        let pill = div()
            .id("settings-dictation-preview-pill")
            .debug_selector(|| "settings-dictation-preview-pill".into())
            .w(px(if with_text { 400. } else { 300. }))
            .max_w_full()
            .bg(palette.ground)
            .text_color(palette.ink)
            .when_else(
                in_notch,
                |el| el.rounded_b(px(16.)),
                |el| el.rounded(px(22.)).border_1().border_color(palette.rim),
            )
            .when(with_text, |el| {
                el.child(
                    div()
                        .px(kit::SPACE_4)
                        .pt(kit::SPACE_3)
                        .whitespace_normal()
                        .italic()
                        .text_role(TextRole::Body)
                        .child(i18n::t_in(locale, Key::SettingsDictationPreviewSample)),
                )
            })
            .child(bar);
        div()
            .id("settings-dictation-preview")
            .role(Role::Image)
            .aria_label(i18n::t_in(locale, Key::SettingsDictationPreviewAria))
            .w_full()
            .p(kit::SPACE_4)
            .rounded(kit::RADIUS_CARD)
            .bg(cx.theme().muted)
            .flex()
            .justify_center()
            .when(in_notch, |el| el.items_start().pt_0())
            .child(pill)
    }

    fn dictation_switch(
        &self,
        switch: Switch,
        control: &'static str,
        checked: bool,
        disabled: bool,
        apply: impl Fn(&mut DictationConfig, bool) + Send + Sync + Copy + 'static,
        cx: &Context<Self>,
    ) -> Switch {
        switch
            .when(self.use_vertical_fields(cx), |s| s.large())
            .checked(checked)
            .disabled(disabled || self.saving.contains(control))
            .on_change(cx.listener(move |this, on: &bool, _, cx| {
                let on = *on;
                this.save_dictation(control, move |c| apply(c, on), cx);
            }))
    }

    /// A dictation switch with its title and note, shown as `on`. The ids come
    /// from `id`; the notice belongs to the card.
    fn dictation_switch_row(
        &self,
        id: &'static str,
        control: &'static str,
        (title, note): (Key, SharedString),
        (on, disabled): (bool, bool),
        apply: impl Fn(&mut DictationConfig, bool) + Send + Sync + Copy + 'static,
        cx: &Context<Self>,
    ) -> Div {
        let switch = Switch::new(format!("{id}-switch"));
        switch_setting(
            format!("{id}-title"),
            format!("{id}-state"),
            i18n::t(title, cx),
            (format!("{id}-note"), note),
            on,
            self.dictation_switch(switch, control, on, disabled, apply, cx),
            cx,
        )
    }

    fn render_dictation_sound(&self, cx: &mut Context<Self>) -> Div {
        let locale = i18n::locale(cx);
        let config = self.state.read(cx).config().dictation.clone();
        let vertical = self.use_vertical_fields(cx);
        let saving = self.saving.contains(SOUND);
        let mic_label = i18n::t_in(locale, Key::SettingsDictationMicTitle);
        let mic_options =
            mic_options_in(locale, self.mics.devices.as_deref(), config.mic.as_deref())
                .into_iter()
                .map(MicOption::into_item)
                .collect();
        let mic = Picker::new(
            "settings-dictation-mic",
            mic_label,
            mic_options,
            config.mic.clone().unwrap_or_default(),
            cx,
            |this, id, _, cx| {
                let mic = (!id.is_empty()).then(|| id.to_owned());
                this.setting_notices
                    .remove(super::recording::DICTATION_CHANNEL);
                this.save_dictation(SOUND, move |c| c.mic = mic, cx);
            },
        )
        .disabled(saving || self.saving_channel());
        let tones = [
            (DictationSound::Marimba, Key::SettingsDictationSoundMarimba),
            (DictationSound::Pop, Key::SettingsDictationSoundPop),
        ];
        let tone_options = tones
            .iter()
            .enumerate()
            .map(|(index, (_, key))| OptionItem::new(index.to_string(), i18n::t_in(locale, *key)))
            .collect();
        let tone = Picker::new(
            "settings-dictation-tone",
            i18n::t_in(locale, Key::SettingsDictationSoundTone),
            tone_options,
            tones
                .iter()
                .position(|(sound, _)| *sound == config.sound_name)
                .unwrap_or(0)
                .to_string(),
            cx,
            move |this, value, _, cx| {
                let Some((sound, _)) = value.parse::<usize>().ok().and_then(|i| tones.get(i))
                else {
                    return;
                };
                let sound = *sound;
                this.save_dictation(SOUND, move |c| c.sound_name = sound, cx);
            },
        )
        .searchable(false)
        .disabled(saving || !config.sound_enabled);
        let sound_title = i18n::t_in(locale, Key::SettingsDictationSoundTitle);
        let sound_switch = self
            .dictation_switch(
                Switch::new("settings-dictation-sound-switch"),
                SOUND,
                config.sound_enabled,
                false,
                |c, on| c.sound_enabled = on,
                cx,
            )
            .accessibility_label(sound_title);
        let card = settings_card(cx)
            .child(settings_card_row(false, cx).child(kit::field_row(
                "settings-dictation-mic-title",
                mic_label,
                None,
                vertical,
                move |_| div().w(rems(18.)).max_w_full().child(mic),
                cx,
            )))
            .children(self.channel_row(config.mic.as_deref(), saving, cx))
            .children(self.channel_notice(cx))
            .child(settings_card_row(true, cx).child(kit::field_row(
                "settings-dictation-sound-title",
                sound_title,
                Some((
                    "settings-dictation-sound-note".into(),
                    i18n::t_in(locale, Key::SettingsDictationSoundNote).into(),
                )),
                vertical,
                move |_| {
                    row()
                        .child(div().w(rems(10.)).max_w_full().child(tone))
                        .child(kit::focus_target(sound_switch))
                },
                cx,
            )))
            .child(settings_card_row(true, cx).child(self.dictation_switch_row(
                "settings-dictation-mute",
                SOUND,
                (
                    Key::SettingsDictationMuteTitle,
                    i18n::t_in(locale, Key::SettingsDictationMuteNote).into(),
                ),
                (config.mute_system, false),
                |c, on| c.mute_system = on,
                cx,
            )));
        settings_section(
            "settings-dictation-mic-heading",
            i18n::t_in(locale, Key::SettingsDictationMicHeading),
            None,
            card,
            cx,
        )
        .children(self.setting_notice(SOUND, cx))
    }

    fn render_dictation_language(&self, cx: &mut Context<Self>) -> Div {
        let locale = i18n::locale(cx);
        let app = self.state.read(cx).config().clone();
        let config = &app.dictation;
        let vertical = self.use_vertical_fields(cx);
        let saving = self.saving.contains(LANGUAGE);
        let preferred = app.effective_preferred_languages();
        let language_label = i18n::t_in(locale, Key::SettingsDictationLanguageTitle);
        let language = Picker::languages(
            "settings-dictation-language",
            language_label,
            &preferred,
            config.language.as_deref().unwrap_or_default(),
            cx,
            |this, tag, _, cx| {
                let tag = (!tag.is_empty()).then(|| tag.to_owned());
                this.save_dictation(LANGUAGE, move |c| c.language = tag, cx);
            },
        )
        .disabled(saving);
        let last = config
            .last_translate_language
            .as_deref()
            .map(|tag| crate::ui::format::language_name_in(locale, tag));
        let mut options = vec![
            OptionItem::new(
                "off",
                i18n::t_in(locale, Key::SettingsDictationTranslateOff),
            ),
            OptionItem::new(
                "last",
                match &last {
                    Some(name) => i18n::fmt_in(
                        locale,
                        Key::SettingsDictationTranslateLastNamed,
                        &[("language", name)],
                    ),
                    None => i18n::t_in(locale, Key::SettingsDictationTranslateLast).into(),
                },
            ),
        ];
        let in_yours: SharedString = i18n::t_in(locale, Key::SelectLanguageInYourLanguages).into();
        let mut seen: Vec<String> = Vec::new();
        for (tag, starred) in preferred
            .iter()
            .map(|tag| (tag.clone(), true))
            .chain(
                config
                    .recent_translate_languages
                    .iter()
                    .map(|t| (t.clone(), false)),
            )
            .chain(
                crate::ui::format::LANGUAGE_NAMES
                    .iter()
                    .map(|(code, _)| ((*code).to_owned(), false)),
            )
        {
            if seen.iter().any(|s| s.eq_ignore_ascii_case(&tag)) {
                continue;
            }
            seen.push(tag.clone());
            options.push(
                OptionItem::new(
                    tag.clone(),
                    crate::ui::format::language_display_name_in(locale, &tag),
                )
                .starred(starred)
                .a11y_description(starred.then(|| in_yours.clone())),
            );
        }
        let selected: String = match &config.translate {
            DictationTranslateMode::Language(tag) => {
                if let Some(existing) = seen.iter().find(|s| s.eq_ignore_ascii_case(tag)) {
                    existing.clone()
                } else {
                    options.push(OptionItem::new(
                        tag.clone(),
                        crate::ui::format::language_display_name_in(locale, tag),
                    ));
                    tag.clone()
                }
            }
            mode => String::from(mode.clone()),
        };
        let translate_label = i18n::t_in(locale, Key::SettingsDictationTranslateTitle);
        let translate = Picker::new(
            "settings-dictation-translate",
            translate_label,
            options,
            selected,
            cx,
            |this, value, _, cx| {
                let mode = DictationTranslateMode::from(value.to_owned());
                this.save_dictation(LANGUAGE, move |c| c.translate = mode, cx);
            },
        )
        .disabled(saving);
        let translate_note = match &config.translate {
            DictationTranslateMode::Off => {
                i18n::t_in(locale, Key::SettingsDictationTranslateOffNote).into()
            }
            DictationTranslateMode::LastUsed => {
                i18n::t_in(locale, Key::SettingsDictationTranslateLastNote).into()
            }
            DictationTranslateMode::Language(tag) => i18n::fmt_in(
                locale,
                Key::SettingsDictationTranslateFixedNote,
                &[(
                    "language",
                    &crate::ui::format::language_name_in(locale, tag),
                )],
            ),
        };
        let needs_ai = config.ai_enabled || config.translate != DictationTranslateMode::Off;
        let ai_notice =
            (needs_ai && !ai_ready(&app)).then(|| {
                let page = SettingsPage::SummariesAndAi.title_in(locale);
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(kit::SPACE_2)
                    .child(div().flex_grow(1.).flex_basis(rems(14.)).min_w_0().child(
                        kit::status_line(
                            "settings-dictation-ai-notice",
                            StatusKind::Attention,
                            i18n::fmt_in(locale, Key::SettingsDictationAiNotice, &[("page", page)]),
                            cx,
                        ),
                    ))
                    .child(
                        Button::new("settings-dictation-open-ai")
                            .label(i18n::fmt_in(
                                locale,
                                Key::SettingsOpenSection,
                                &[("section", page)],
                            ))
                            .outline()
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.request_page(SettingsPage::SummariesAndAi, true, window, cx);
                            })),
                    )
            });
        let card = settings_card(cx)
            .child(settings_card_row(false, cx).child(kit::field_row(
                "settings-dictation-language-title",
                language_label,
                Some((
                    "settings-dictation-language-note".into(),
                    i18n::t_in(locale, Key::SettingsDictationLanguageNote).into(),
                )),
                vertical,
                move |_| div().w(rems(18.)).max_w_full().child(language),
                cx,
            )))
            .child(settings_card_row(true, cx).child(kit::field_row(
                "settings-dictation-translate-title",
                translate_label,
                Some((
                    "settings-dictation-translate-note".into(),
                    translate_note.into(),
                )),
                vertical,
                move |_| div().w(rems(18.)).max_w_full().child(translate),
                cx,
            )));
        settings_section(
            "settings-dictation-language-heading",
            i18n::t_in(locale, Key::SettingsDictationLanguageHeading),
            None,
            card,
            cx,
        )
        .children(ai_notice)
        .children(self.setting_notice(LANGUAGE, cx))
    }

    fn render_dictation_text(&self, cx: &mut Context<Self>) -> Div {
        let locale = i18n::locale(cx);
        let config = self.state.read(cx).config().dictation.clone();
        let literal_title = i18n::t_in(locale, Key::SettingsDictationLiteralTitle);
        let mut shortcuts = kit::stack()
            .id("settings-dictation-literal")
            .spoken(Role::Group, literal_title)
            .gap(kit::SPACE_2);
        for (id, shortcut, checked) in [
            (
                "settings-dictation-literal-hold",
                Shortcut::Hold,
                config.hold_literal,
            ),
            (
                "settings-dictation-literal-toggle",
                Shortcut::Toggle,
                config.toggle_literal,
            ),
        ] {
            shortcuts = shortcuts.child(kit::focus_target(
                kit::Checkbox::new(id)
                    .debug_selector(move || id.into())
                    .label(i18n::t_in(locale, shortcut_name(shortcut)))
                    .checked(checked)
                    .disabled(self.saving.contains(TEXT))
                    .on_change(cx.listener(move |this, on: &bool, _, cx| {
                        let on = *on;
                        this.save_dictation(
                            TEXT,
                            move |c| {
                                if shortcut == Shortcut::Hold {
                                    c.hold_literal = on;
                                } else {
                                    c.toggle_literal = on;
                                }
                            },
                            cx,
                        );
                    })),
            ));
        }
        let card = settings_card(cx).child(settings_card_row(false, cx).child(
            self.dictation_switch_row(
                "settings-dictation-hesitations",
                TEXT,
                (
                    Key::SettingsDictationHesitationsTitle,
                    i18n::t_in(locale, Key::SettingsDictationHesitationsNote).into(),
                ),
                (config.remove_hesitations, false),
                |c, on| c.remove_hesitations = on,
                cx,
            ),
        ));
        let card = card.child(settings_card_row(true, cx).child(kit::field_row(
            "settings-dictation-literal-title",
            literal_title,
            Some((
                "settings-dictation-literal-note".into(),
                i18n::t_in(locale, Key::SettingsDictationLiteralNote).into(),
            )),
            self.use_vertical_fields(cx),
            |_| shortcuts,
            cx,
        )));
        settings_section(
            "settings-dictation-text-heading",
            i18n::t_in(locale, Key::SettingsDictationTextHeading),
            None,
            card,
            cx,
        )
        .children(self.setting_notice(TEXT, cx))
    }

    fn render_dictation_output(&self, cx: &mut Context<Self>) -> Div {
        let locale = i18n::locale(cx);
        let config = self.state.read(cx).config().dictation.clone();
        let saving = self.saving.contains(OUTPUT);
        let vertical = self.use_vertical_fields(cx);
        let paste = config.after_action == DictationAfterAction::Paste;
        let after_title = i18n::t_in(locale, Key::SettingsDictationAfterTitle);
        let mut after =
            ChoiceGroup::new(kit::choice_row(), "settings-dictation-after", after_title)
                .segmented();
        for (index, (action, key)) in [
            (
                DictationAfterAction::Paste,
                Key::SettingsDictationAfterPaste,
            ),
            (DictationAfterAction::Copy, Key::SettingsDictationAfterCopy),
        ]
        .into_iter()
        .enumerate()
        {
            after = after.option(kit::radio_option(
                ("dictation-after", index),
                i18n::t_in(locale, key),
                config.after_action == action,
                !saving,
                cx,
                move |this, _, cx| {
                    this.save_dictation(OUTPUT, move |c| c.after_action = action, cx)
                },
            ));
        }
        let only_when_pasting = |note: Key| -> SharedString {
            if paste {
                i18n::t_in(locale, note).into()
            } else {
                i18n::t_in(locale, Key::SettingsDictationOnlyWhenPasting).into()
            }
        };
        let card = settings_card(cx)
            .child(
                settings_card_row(false, cx).child(kit::field_row(
                    "settings-dictation-after-title",
                    after_title,
                    Some((
                        "settings-dictation-after-note".into(),
                        i18n::t_in(
                            locale,
                            if paste {
                                Key::SettingsDictationAfterPasteNote
                            } else {
                                Key::SettingsDictationAfterCopyNote
                            },
                        )
                        .into(),
                    )),
                    vertical,
                    |_| after,
                    cx,
                )),
            )
            .child(settings_card_row(true, cx).child(self.dictation_switch_row(
                "settings-dictation-keep-clipboard",
                OUTPUT,
                (
                    Key::SettingsDictationKeepClipboardTitle,
                    only_when_pasting(Key::SettingsDictationKeepClipboardNote),
                ),
                (config.keep_clipboard, !paste),
                |c, on| c.keep_clipboard = on,
                cx,
            )))
            .child(settings_card_row(true, cx).child(self.dictation_switch_row(
                "settings-dictation-space",
                OUTPUT,
                (
                    Key::SettingsDictationSpaceTitle,
                    only_when_pasting(Key::SettingsDictationSpaceNote),
                ),
                (config.trailing_space, !paste),
                |c, on| c.trailing_space = on,
                cx,
            )))
            .child(settings_card_row(true, cx).child(self.dictation_switch_row(
                "settings-dictation-enter",
                OUTPUT,
                (
                    Key::SettingsDictationEnterTitle,
                    only_when_pasting(Key::SettingsDictationEnterNote),
                ),
                (config.press_enter && paste, !paste),
                |c, on| c.press_enter = on,
                cx,
            )));
        settings_section(
            "settings-dictation-output-heading",
            i18n::t_in(locale, Key::SettingsDictationOutputHeading),
            None,
            card,
            cx,
        )
        .children(self.setting_notice(OUTPUT, cx))
    }

    fn render_dictation_recent(&self, cx: &mut Context<Self>) -> Div {
        let locale = i18n::locale(cx);
        let config = self.state.read(cx).config().dictation.clone();
        let saving = self.saving.contains(RECENT);
        let vertical = self.use_vertical_fields(cx);
        let (count, failure) = self.dictation_controller(cx).map_or((None, None), |ctl| {
            let ctl = ctl.read(cx);
            (ctl.recents().map(<[_]>::len), ctl.recents_failure())
        });
        let damaged = failure == Some(RecentsFailure::Damaged);
        // An unread history has no count to state.
        let state: String = match (failure, count) {
            (Some(RecentsFailure::Damaged), _) => {
                i18n::t_in(locale, Key::DictationRecentDamaged).into()
            }
            (Some(RecentsFailure::Unavailable), _) => {
                i18n::t_in(locale, Key::DictationRecentFailed).into()
            }
            (None, Some(n)) => i18n::fmt_in(
                locale,
                Key::SettingsDictationClearCount,
                &[("n", &n.to_string())],
            ),
            (None, None) => i18n::t_in(locale, Key::CommonLoading).into(),
        };
        let keep_label = i18n::t_in(locale, Key::SettingsDictationKeepTitle);
        let keep = Picker::new(
            "settings-dictation-keep",
            keep_label,
            HISTORY_CHOICES
                .iter()
                .map(|n| {
                    OptionItem::new(
                        n.to_string(),
                        i18n::fmt_in(
                            locale,
                            Key::SettingsDictationKeepCount,
                            &[("n", &n.to_string())],
                        ),
                    )
                })
                .collect(),
            config.history_max.to_string(),
            cx,
            |this, value, _, cx| {
                let Ok(max) = value.parse::<u16>() else {
                    return;
                };
                this.save_retention(move |c| c.history_max = max, cx);
            },
        )
        .searchable(false)
        .disabled(saving);
        let audio_label = i18n::t_in(locale, Key::SettingsDictationAudioTitle);
        let audio = Picker::new(
            "settings-dictation-audio",
            audio_label,
            AUDIO_CHOICES
                .iter()
                .enumerate()
                .map(|(index, (_, key))| {
                    OptionItem::new(index.to_string(), i18n::t_in(locale, *key))
                })
                .collect(),
            AUDIO_CHOICES
                .iter()
                .position(|(retention, _)| *retention == config.keep_audio)
                .unwrap_or(0)
                .to_string(),
            cx,
            |this, value, _, cx| {
                let Some((retention, _)) = value
                    .parse::<usize>()
                    .ok()
                    .and_then(|index| AUDIO_CHOICES.get(index))
                else {
                    return;
                };
                let retention = *retention;
                this.save_retention(move |c| c.keep_audio = retention, cx);
            },
        )
        .searchable(false)
        .disabled(saving);
        let clear = if failure == Some(RecentsFailure::Unavailable) {
            Button::new("settings-dictation-read-again")
                .label(i18n::t_in(locale, Key::CommonTryAgain))
                .outline()
                .on_click(cx.listener(|this, _, _, cx| {
                    if let Some(controller) = this.dictation_controller(cx) {
                        controller.update(cx, |ctl, cx| ctl.refresh_recents(cx));
                    }
                }))
        } else {
            Button::new("settings-dictation-clear")
                .label(i18n::t_in(locale, Key::SettingsDictationClearButton))
                .outline()
                .track_focus(&self.dictation.clear_focus)
                .disabled(saving || !(damaged || count.is_some_and(|n| n > 0)))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.confirm_clear_recents(damaged, window, cx)
                }))
        };
        let card = settings_card(cx)
            .child(settings_card_row(false, cx).child(kit::field_row(
                "settings-dictation-keep-title",
                keep_label,
                Some((
                    "settings-dictation-keep-note".into(),
                    i18n::t_in(locale, Key::SettingsDictationKeepNote).into(),
                )),
                vertical,
                move |_| div().w(rems(12.)).max_w_full().child(keep),
                cx,
            )))
            .child(settings_card_row(true, cx).child(kit::field_row(
                "settings-dictation-audio-title",
                audio_label,
                Some((
                    "settings-dictation-audio-note".into(),
                    i18n::t_in(locale, Key::SettingsDictationAudioNote).into(),
                )),
                vertical,
                move |_| div().w(rems(12.)).max_w_full().child(audio),
                cx,
            )))
            .child(settings_card_row(true, cx).child(kit::field_row(
                "settings-dictation-clear-title",
                i18n::t_in(locale, Key::SettingsDictationClearTitle),
                Some(("settings-dictation-clear-count".into(), state.into())),
                vertical,
                |_| clear,
                cx,
            )));
        settings_section(
            "settings-dictation-recent-heading",
            i18n::t_in(locale, Key::SettingsDictationRecentHeading),
            None,
            card,
            cx,
        )
        .children(match self.setting_notices.get(RECENT) {
            Some(
                notice @ SettingNotice::Failure(
                    failed @ (Key::SettingsDictationRetentionFailed
                    | Key::SettingsDictationClearAudioLeft),
                    _,
                ),
            ) => {
                let failed = *failed;
                Some(
                    kit::retry_line(
                        "status-dictation-recent",
                        notice.text_in(locale),
                        cx,
                        move |this, _, cx| {
                            if this.begin_save(RECENT, cx) {
                                this.clean_up_recents(failed, cx);
                            }
                        },
                    )
                    .into_any_element(),
                )
            }
            _ => self
                .setting_notice(RECENT, cx)
                .map(IntoElement::into_any_element),
        })
    }

    /// Saves a history setting and applies a tighter one at once, saying when
    /// older dictations or their audio may have stayed.
    fn save_retention(
        &mut self,
        edit: impl FnOnce(&mut DictationConfig) + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        if !self.begin_save(RECENT, cx) {
            return;
        }
        let task = try_update_config_cause(
            &self.state,
            move |config| {
                edit(&mut config.dictation);
                config.dictation.validate()
            },
            cx,
        );
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| match result {
                Ok(()) => this.clean_up_recents(Key::SettingsDictationRetentionFailed, cx),
                Err(cause) => this.finish_save_cause(RECENT, Err(cause), cx),
            });
        })
        .detach();
    }

    /// Ends a pending change of Recent by removing what the settings no longer
    /// keep, or after a Clear only the audio it left; `failed` says what may
    /// have stayed.
    fn clean_up_recents(&mut self, failed: Key, cx: &mut Context<Self>) {
        let Some(controller) = self.dictation_controller(cx) else {
            return self.finish_save_cause(RECENT, Ok(()), cx);
        };
        let orphans_only = failed == Key::SettingsDictationClearAudioLeft;
        let task = controller.update(cx, |ctl, cx| ctl.clean_up_recents(orphans_only, cx));
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.finish_save_cause(RECENT, Ok(()), cx);
                match result {
                    Ok(_) => {}
                    // The Clear row says that the history is damaged and what
                    // helps; trying again does not.
                    Err(broscribe_core::Error::Schema(_)) => {
                        this.report_setting(RECENT, SettingNotice::Failed(failed), cx)
                    }
                    Err(error) => this.report_setting(RECENT, recents_failure(failed, error), cx),
                }
            });
        })
        .detach();
    }

    fn confirm_clear_recents(
        &mut self,
        damaged: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let opener = self.dictation.clear_focus.clone();
        let view = cx.weak_entity();
        kit::confirm_dialog(
            opener,
            window,
            cx,
            |cx| {
                let locale = i18n::locale(cx);
                let mut spec = kit::ConfirmSpec::new(
                    kit::confirm_line(
                        "dictation-clear-title",
                        i18n::t_in(locale, Key::SettingsDictationClearConfirmTitle),
                    ),
                    "dictation-clear-body",
                    "dictation-clear-footer",
                    "dictation-clear-cancel",
                    kit::confirm_line(
                        "dictation-clear-confirm",
                        i18n::t_in(locale, Key::SettingsDictationClearConfirmAction),
                    ),
                );
                spec.goes = vec![kit::confirm_line(
                    "dictation-clear-goes",
                    i18n::t_in(locale, Key::SettingsDictationClearGoes),
                )];
                spec.stays = vec![kit::confirm_line(
                    "dictation-clear-stays",
                    i18n::t_in(locale, Key::SettingsDictationClearStays),
                )];
                Some(spec)
            },
            |_, _| true,
            move |_, cx| {
                let _ = view.update(cx, |this, cx| this.clear_recents(damaged, cx));
                true
            },
        );
    }

    fn clear_recents(&mut self, damaged: bool, cx: &mut Context<Self>) {
        let Some(controller) = self.dictation_controller(cx) else {
            return;
        };
        if !self.begin_save(RECENT, cx) {
            return;
        }
        let task = controller.update(cx, |ctl, cx| ctl.clear_recents(damaged, cx));
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.saving.remove(RECENT);
                let notice = match result {
                    Ok(true) => SettingNotice::Done(Key::SettingsDictationCleared),
                    Ok(false) => SettingNotice::Done(Key::SettingsDictationClearReadable),
                    Err(error) if error.code() == DICTATION_AUDIO_LEFT => {
                        recents_failure(Key::SettingsDictationClearAudioLeft, error)
                    }
                    Err(error) => recents_failure(Key::SettingsDictationClearFailed, error),
                };
                this.report_setting(RECENT, notice, cx);
            });
        })
        .detach();
    }

    fn render_dictation_model(&self, cx: &mut Context<Self>) -> Div {
        let locale = i18n::locale(cx);
        let app = self.state.read(cx).config().clone();
        let config = &app.dictation;
        let saving = self.saving.contains(MODEL);
        let vertical = self.use_vertical_fields(cx);
        let catalog = self.state.read(cx).model_catalog().read(cx).list();
        let meeting_model = catalog.model_name_in(locale, &app.profile.asr);
        let mut options = vec![OptionItem::new(
            "",
            i18n::fmt_in(
                locale,
                Key::SettingsDictationModelSame,
                &[("model", &meeting_model)],
            ),
        )];
        let mut seen = vec![app.profile.asr.clone()];
        for row in catalog
            .rows
            .iter()
            .filter(|row| row.has_role(crate::model_catalog::ROLE_ASR) && row.platform_supported)
        {
            if seen.contains(&row.id) {
                continue;
            }
            seen.push(row.id.clone());
            options.push(OptionItem::new(
                row.id.clone(),
                catalog.model_name_in(locale, &row.id),
            ));
        }
        if let Some(model) = config.asr_model.as_ref().filter(|m| !seen.contains(m)) {
            options.push(OptionItem::new(
                model.clone(),
                catalog.model_name_in(locale, model),
            ));
        }
        let model_label = i18n::t_in(locale, Key::SettingsDictationModelTitle);
        let model = Picker::new(
            "settings-dictation-model",
            model_label,
            options,
            // The meeting model chosen by name is "Same as meetings".
            config
                .asr_model
                .clone()
                .filter(|model| *model != app.profile.asr)
                .unwrap_or_default(),
            cx,
            |this, value, _, cx| {
                let model = (!value.is_empty()).then(|| value.to_owned());
                this.save_dictation(MODEL, move |c| c.asr_model = model, cx);
            },
        )
        .disabled(saving);
        let unload_label = i18n::t_in(locale, Key::SettingsDictationUnloadTitle);
        let unload = Picker::new(
            "settings-dictation-unload",
            unload_label,
            UNLOAD_CHOICES
                .iter()
                .map(|(policy, key)| {
                    OptionItem::new(String::from(*policy), i18n::t_in(locale, *key))
                })
                .collect(),
            String::from(config.unload_after),
            cx,
            |this, value, _, cx| {
                let Ok(policy) = DictationUnloadPolicy::try_from(value.to_owned()) else {
                    return;
                };
                this.save_dictation(MODEL, move |c| c.unload_after = policy, cx);
            },
        )
        .searchable(false)
        .disabled(saving);
        let unload_now = Button::new("settings-dictation-unload-now")
            .label(i18n::t_in(locale, Key::SettingsDictationUnloadNow))
            .outline()
            .disabled(self.dictation_controller(cx).is_none() || self.dictation.unloading)
            .on_click(cx.listener(|this, _, _, cx| this.unload_dictation_model(cx)));
        let manage = Button::new("settings-dictation-models")
            .label(i18n::t_in(locale, Key::SettingsSpeechManageModels))
            .outline()
            .on_click(cx.listener(|this, _, window, cx| {
                this.request_page(SettingsPage::SpeechModels, true, window, cx);
            }));
        let card = settings_card(cx)
            .child(settings_card_row(false, cx).child(kit::field_row(
                "settings-dictation-model-title",
                model_label,
                Some((
                    "settings-dictation-model-note".into(),
                    i18n::t_in(locale, Key::SettingsDictationModelNote).into(),
                )),
                vertical,
                move |_| {
                    row()
                        .flex_wrap()
                        .child(div().w(rems(18.)).max_w_full().child(model))
                        .child(manage)
                },
                cx,
            )))
            .child(
                settings_card_row(true, cx)
                    .child(kit::field_row(
                        "settings-dictation-unload-title",
                        unload_label,
                        Some((
                            "settings-dictation-unload-note".into(),
                            i18n::t_in(locale, Key::SettingsDictationUnloadNote).into(),
                        )),
                        vertical,
                        move |_| {
                            row()
                                .flex_wrap()
                                .child(div().w(rems(10.)).max_w_full().child(unload))
                                .child(unload_now)
                        },
                        cx,
                    ))
                    .children(self.dictation.unload.map(|(kind, key)| {
                        kit::status_line(
                            "settings-dictation-unload-status",
                            kind,
                            i18n::t_in(locale, key),
                            cx,
                        )
                    })),
            );
        settings_section(
            "settings-dictation-model-heading",
            i18n::t_in(locale, Key::SettingsSpeechModelHeading),
            None,
            card,
            cx,
        )
        .children(self.setting_notice(MODEL, cx))
    }

    fn unload_dictation_model(&mut self, cx: &mut Context<Self>) {
        if self.dictation.unloading {
            return;
        }
        let Some(controller) = self.dictation_controller(cx) else {
            return;
        };
        let task = controller.read(cx).unload(cx);
        self.dictation.unloading = true;
        self.dictation.unload = Some((StatusKind::Pending, Key::SettingsDictationUnloading));
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.dictation.unloading = false;
                let status = result.ok().and_then(|value| {
                    serde_json::from_value::<broscribe_ipc::dictation::DictationStatus>(value).ok()
                });
                this.dictation.unload = Some(match status {
                    Some(status)
                        if status.worker
                            == broscribe_ipc::dictation::DictationWorkerState::Unloaded =>
                    {
                        (StatusKind::Done, Key::SettingsDictationUnloadDone)
                    }
                    Some(_) => (StatusKind::Pending, Key::SettingsDictationUnloadPending),
                    None => (StatusKind::Failed, Key::SettingsDictationUnloadFailed),
                });
                cx.notify();
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod tests;
