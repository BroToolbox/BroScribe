//! The dictation popup: a nonactivating floating pill at the bottom or top
//! of the screen, or a black panel that grows out of the camera notch
//! (`PopStates`, D19, D24).
//!
//! Reduced motion holds everywhere (K11): no spinner, blinking cursor, timer
//! or animated wave. The level bars move only when the agent reports a new
//! level step, and the popup snaps to each state's size.

use std::rc::Rc;

use broscribe_core::dictation_config::{DictationPopupMode, DictationPopupPosition};
use broscribe_platform::overlay::{DictationOverlayPlacement, OverlayPresence, RecordingOverlay};
use gpui::component::button::ButtonVariants as _;
use gpui::component::input::{InputEvent, InputState};
use gpui::component::{IconName, IconNamed as _, Sizable as _};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, AppContext as _, Bounds, Context, Entity, FocusHandle, Focusable, Hsla,
    InteractiveElement as _, IntoElement, KeyDownEvent, ParentElement as _, Pixels, Render, Role,
    SharedString, Size, StatefulInteractiveElement as _, Styled as _, Subscription,
    WindowBackgroundAppearance, WindowBounds, WindowHandle, WindowKind, WindowOptions, div, px,
    rems, rgb, size, svg,
};

use crate::dictation::{DictationController, Done, Failure, LEVEL_STEPS, Phase, Session};
use crate::i18n::{self, Key, Locale};
use crate::ui::brand::brand;
use crate::ui::kit::{self, Button, Input};
use crate::ui::type_scale::{TextRole, TextRoleExt as _};
use crate::ui::{Spoken as _, assets};

/// The open popup window; closing drops its native presence.
pub struct PopupWindow {
    handle: WindowHandle<gpui::component::Root>,
    _presence: Box<dyn OverlayPresence>,
}

impl PopupWindow {
    pub fn close(self, cx: &mut App) {
        let _ = self.handle.update(cx, |_, window, cx| {
            crate::ui::windows::close_window_checked(window, cx)
        });
    }
}

pub(crate) fn placement(position: DictationPopupPosition) -> DictationOverlayPlacement {
    match position {
        DictationPopupPosition::Bottom => DictationOverlayPlacement::Bottom,
        DictationPopupPosition::Top => DictationOverlayPlacement::Top,
        DictationPopupPosition::Notch => DictationOverlayPlacement::Notch,
    }
}

/// Opens the popup for the controller's dictation without activating
/// BroScribe; `None` where the platform cannot float it.
pub(crate) fn open(controller: Entity<DictationController>, cx: &mut App) -> Option<PopupWindow> {
    let (overlay, look) = {
        let ctl = controller.read(cx);
        (ctl.overlay().clone(), Look::of(ctl, cx))
    };
    let placement = placement(look.position);
    let notch = placement == DictationOverlayPlacement::Notch
        && overlay.notch_geometry_at_pointer().is_some();
    let size = content_size(None, look.mode, false);
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(None, size, cx))),
        kind: WindowKind::PopUp,
        show: false,
        focus: false,
        is_movable: false,
        is_resizable: false,
        is_minimizable: false,
        titlebar: None,
        window_background: WindowBackgroundAppearance::Transparent,
        ..assets::window_options(cx)
    };
    let opened = cx.open_window(options, |window, cx| {
        crate::ui::theme::follow_appearance(window, cx);
        let view = cx.new(|cx| DictationPopup::new(controller, notch, window, cx));
        cx.new(|cx| gpui::component::Root::new(view, window, cx))
    });
    let handle = match opened {
        Ok(handle) => handle,
        Err(error) => {
            tracing::warn!(%error, "opening the dictation popup");
            return None;
        }
    };
    let presented = handle.update(cx, |_, window, _| {
        overlay.present_dictation_popup(&*window, placement)
    });
    match presented {
        Ok(Ok(presence)) => Some(PopupWindow {
            handle,
            _presence: presence,
        }),
        Ok(Err(error)) => {
            tracing::warn!(code = error.code(), "dictation popup unavailable");
            let _ = handle.update(cx, |_, window, cx| {
                crate::ui::windows::close_window_checked(window, cx);
            });
            None
        }
        Err(_) => None,
    }
}

#[derive(Clone, Copy)]
struct Look {
    mode: DictationPopupMode,
    position: DictationPopupPosition,
}

impl Look {
    fn of(controller: &DictationController, cx: &App) -> Self {
        let config = &controller.app_config(cx).dictation;
        Self {
            mode: config.popup,
            position: config.position,
        }
    }
}

/// The content size for a state, below any notch clearance. Sizes snap.
pub(crate) fn content_size(
    session: Option<&Session>,
    mode: DictationPopupMode,
    has_text: bool,
) -> Size<Pixels> {
    let Some(session) = session else {
        return size(px(300.), px(44.));
    };
    if session.languages_open {
        return size(px(360.), px(356.));
    }
    match session.phase {
        Phase::Done(_) => size(px(220.), px(44.)),
        Phase::Failed(_) => size(px(360.), px(44.)),
        _ if mode == DictationPopupMode::WithText && has_text => size(px(400.), px(112.)),
        _ => size(px(300.), px(44.)),
    }
}

/// The colours of one popup: the theme's visor, or black in the notch.
#[derive(Clone, Copy)]
pub(crate) struct Palette {
    pub ground: Hsla,
    pub rim: Hsla,
    pub ink: Hsla,
    pub muted: Hsla,
    pub accent: Hsla,
    pub chip: Hsla,
    pub recording: Hsla,
}

impl Palette {
    pub(crate) fn new(notch: bool, cx: &App) -> Self {
        let colours = brand(cx);
        if notch {
            // The notch panel is black in every theme (D24).
            Self {
                ground: rgb(0x000000).into(),
                rim: rgb(0x000000).into(),
                ink: rgb(0xf4f2f8).into(),
                muted: rgb(0xa8a3b3).into(),
                accent: rgb(0xb79cff).into(),
                chip: rgb(0x2a2733).into(),
                recording: rgb(0xf06a6a).into(),
            }
        } else {
            Self {
                ground: colours.visor,
                rim: colours.visor_rim,
                ink: colours.visor_foreground,
                muted: colours.visor_foreground.opacity(0.68),
                accent: colours.visor_accent,
                chip: colours.accent_soft,
                recording: colours.visor_recording,
            }
        }
    }
}

/// One row of the translation list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LanguageRow {
    Heading(Key),
    DontTranslate,
    Language(String),
}

/// Don't translate, then Your languages, Recent and All languages (D26),
/// filtered by `query`, at most `limit` languages.
pub(crate) fn language_rows(
    preferred: &[String],
    recent: &[String],
    query: &str,
    locale: Locale,
    limit: usize,
) -> Vec<LanguageRow> {
    let query = query.trim().to_lowercase();
    let matches = |tag: &str| {
        query.is_empty()
            || tag.to_lowercase().starts_with(&query)
            || crate::ui::format::language_display_name_in(locale, tag)
                .to_lowercase()
                .contains(&query)
    };
    let mut rows = Vec::new();
    if query.is_empty() {
        rows.push(LanguageRow::DontTranslate);
    }
    let mut shown: Vec<String> = Vec::new();
    let all: Vec<String> = crate::ui::format::LANGUAGE_NAMES
        .iter()
        .map(|(code, _)| (*code).to_owned())
        .collect();
    for (heading, tags) in [
        (Key::DictationPopupYourLanguages, preferred),
        (Key::DictationPopupRecent, recent),
        (Key::DictationPopupAllLanguages, all.as_slice()),
    ] {
        let section: Vec<String> = tags
            .iter()
            .filter(|tag| matches(tag) && !shown.iter().any(|seen| seen.eq_ignore_ascii_case(tag)))
            .take(limit.saturating_sub(shown.len()))
            .cloned()
            .collect();
        if section.is_empty() {
            continue;
        }
        rows.push(LanguageRow::Heading(heading));
        for tag in section {
            shown.push(tag.clone());
            rows.push(LanguageRow::Language(tag));
        }
    }
    rows
}

pub struct DictationPopup {
    controller: Entity<DictationController>,
    notch: bool,
    search: Entity<InputState>,
    applied: Size<Pixels>,
    focus: FocusHandle,
    _subscriptions: [Subscription; 2],
}

impl DictationPopup {
    pub fn new(
        controller: Entity<DictationController>,
        notch: bool,
        window: &mut gpui::Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let search = cx.new(|cx| {
            InputState::new(window, cx).placeholder(i18n::t(Key::DictationPopupSearch, cx))
        });
        let watch = cx.observe_in(&controller, window, |this, _, window, cx| {
            this.follow(window, cx);
            cx.notify();
        });
        let typed =
            cx.subscribe_in(
                &search,
                window,
                |this, _, event: &InputEvent, _, cx| match event {
                    InputEvent::Change => cx.notify(),
                    InputEvent::PressEnter { .. } => this.pick_first(cx),
                    _ => {}
                },
            );
        Self {
            controller,
            notch,
            search,
            applied: content_size(None, DictationPopupMode::WithText, false),
            focus: cx.focus_handle(),
            _subscriptions: [watch, typed],
        }
    }

    fn has_text(session: &Session) -> bool {
        !session.partial.trim().is_empty()
    }

    /// Snaps the window to the state's size and moves focus with the
    /// language list: typing goes to its search only while it is open.
    fn follow(&mut self, window: &mut gpui::Window, cx: &mut Context<Self>) {
        let controller = self.controller.read(cx);
        let Some(session) = controller.session() else {
            return;
        };
        let look = Look::of(controller, cx);
        let overlay: Rc<dyn RecordingOverlay> = controller.overlay().clone();
        let open = session.languages_open;
        let wanted = content_size(Some(session), look.mode, Self::has_text(session));
        if wanted != self.applied {
            let clearance = window.viewport_size().height - self.applied.height;
            self.applied = wanted;
            window.resize(size(wanted.width, wanted.height + clearance.max(px(0.))));
            if let Err(error) =
                overlay.reposition_dictation_popup(&*window, placement(look.position))
            {
                tracing::debug!(code = error.code(), "repositioning the dictation popup");
            }
        }
        let searching = self.search.read(cx).focus_handle(cx).is_focused(window);
        if open && !searching {
            let _ = overlay.focus_for_user_request(&*window);
            self.search.update(cx, |search, cx| {
                search.set_value("", window, cx);
                search.focus(window, cx);
            });
        } else if !open && searching {
            let _ = overlay.return_user_focus(&*window);
            self.focus.focus(window, cx);
        }
    }

    fn key_down(&mut self, event: &KeyDownEvent, _: &mut gpui::Window, cx: &mut Context<Self>) {
        if event.keystroke.key == "escape" {
            self.controller.update(cx, |ctl, cx| ctl.escape(cx));
            cx.stop_propagation();
        }
    }

    /// Enter in the search picks the first language shown.
    fn pick_first(&mut self, cx: &mut Context<Self>) {
        let first = self.rows(cx).into_iter().find_map(|row| match row {
            LanguageRow::DontTranslate => Some(None),
            LanguageRow::Language(tag) => Some(Some(tag)),
            LanguageRow::Heading(_) => None,
        });
        if let Some(target) = first {
            self.controller
                .update(cx, |ctl, cx| ctl.set_translate(target, cx));
        }
    }

    fn rows(&self, cx: &App) -> Vec<LanguageRow> {
        let config = self.controller.read(cx).app_config(cx);
        language_rows(
            &config.effective_preferred_languages(),
            &config.dictation.recent_translate_languages,
            &self.search.read(cx).value(),
            i18n::locale(cx),
            9,
        )
    }

    fn language_list(
        &self,
        selected: Option<String>,
        palette: Palette,
        cx: &App,
    ) -> gpui::AnyElement {
        let locale = i18n::locale(cx);
        let rows = self.rows(cx);
        let empty = !rows
            .iter()
            .any(|row| !matches!(row, LanguageRow::Heading(_)));
        let list = rows.into_iter().enumerate().map(|(index, row)| match row {
            LanguageRow::Heading(key) => div()
                .pt(kit::SPACE_2)
                .px(kit::SPACE_2)
                .text_role(TextRole::Caption)
                .text_color(palette.muted)
                .child(i18n::t_in(locale, key))
                .into_any_element(),
            LanguageRow::DontTranslate | LanguageRow::Language(_) => {
                let (target, label, code) = match &row {
                    LanguageRow::Language(tag) => (
                        Some(tag.clone()),
                        crate::ui::format::language_display_name_in(locale, tag),
                        tag.to_uppercase(),
                    ),
                    _ => (
                        None,
                        i18n::t_in(locale, Key::DictationPopupDontTranslate).into(),
                        String::new(),
                    ),
                };
                let checked = target.as_deref().map(str::to_lowercase)
                    == selected.as_deref().map(str::to_lowercase);
                let controller = self.controller.clone();
                Button::new(("dictation-popup-language", index))
                    .ghost()
                    .small()
                    .w_full()
                    .accessibility_label(label.clone())
                    .toggled(checked)
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .items_center()
                            .gap(kit::SPACE_2)
                            .text_color(palette.ink)
                            .child(div().flex_1().min_w_0().truncate().child(label))
                            .child(
                                div()
                                    .flex_none()
                                    .text_role(TextRole::Mono)
                                    .text_color(palette.muted)
                                    .child(code),
                            )
                            .child(
                                svg()
                                    .path(IconName::Check.path())
                                    .size(px(14.))
                                    .flex_none()
                                    .text_color(palette.accent)
                                    .when(!checked, |icon| icon.invisible()),
                            ),
                    )
                    .on_click(move |_, _, cx| {
                        controller.update(cx, |ctl, cx| ctl.set_translate(target.clone(), cx));
                    })
                    .into_any_element()
            }
        });
        div()
            .id("dictation-popup-languages")
            .role(Role::Group)
            .aria_label(i18n::t_in(locale, Key::DictationPopupTranslateInto))
            .flex()
            .flex_col()
            .gap_0()
            .p(kit::SPACE_2)
            .child(
                Input::new(&self.search)
                    .small()
                    .aria_label(i18n::t_in(locale, Key::DictationPopupSearch)),
            )
            .children(list)
            .when(empty, |el| {
                el.child(
                    div()
                        .p(kit::SPACE_2)
                        .text_role(TextRole::Caption)
                        .text_color(palette.muted)
                        .child(i18n::t_in(locale, Key::DictationPopupNoMatch)),
                )
            })
            .into_any_element()
    }
}

/// The face at the popup's left, drawn in the popup's own palette so the
/// notch keeps light features on black.
pub(crate) fn popup_face(phase: Phase, palette: Palette) -> gpui::Div {
    let eye = || {
        div()
            .w(px(3.))
            .h(rems(0.5625))
            .rounded_full()
            .bg(palette.ink)
    };
    let mouth = match phase {
        Phase::Arming | Phase::Listening => div()
            .size(px(5.))
            .rounded_full()
            .bg(palette.recording)
            .into_any_element(),
        Phase::Writing => kit::bro_mark(px(6.), palette.ink, palette.accent).into_any_element(),
        Phase::Done(_) => svg()
            .path(assets::VISOR_SMILE_WIDE)
            .w(px(11.))
            .h(rems(0.375))
            .text_color(palette.accent)
            .into_any_element(),
        Phase::Failed(_) => div()
            .flex()
            .flex_col()
            .items_center()
            .gap(px(1.))
            .child(
                div()
                    .w(px(2.))
                    .h(rems(0.25))
                    .rounded_full()
                    .bg(palette.recording),
            )
            .child(div().size(px(2.)).rounded_full().bg(palette.recording))
            .into_any_element(),
    };
    div()
        .flex_none()
        .w(px(20.))
        .flex()
        .flex_col()
        .items_center()
        .gap(px(2.))
        .child(div().flex().gap(px(3.)).child(eye()).child(eye()))
        .child(mouth)
}

/// Level bars: flat at zero, scaled by the reported step otherwise.
pub(crate) fn level_bars(level: u8, palette: Palette) -> gpui::Div {
    const SHAPE: [f32; 9] = [0.35, 0.6, 0.85, 1.0, 0.7, 1.0, 0.85, 0.6, 0.35];
    let scale = f32::from(level.min(LEVEL_STEPS)) / f32::from(LEVEL_STEPS);
    div()
        .flex()
        .items_center()
        .gap(px(2.))
        .h(rems(1.))
        .children(SHAPE.iter().map(|shape| {
            let height = (16. * shape * scale).max(3.);
            div()
                .w(px(3.))
                .h(rems(height / 16.))
                .rounded_full()
                .bg(palette.ink)
        }))
}

pub(crate) fn done_key(done: Done) -> Key {
    match done {
        Done::Pasted => Key::DictationPopupPasted,
        Done::Copied => Key::DictationPopupCopied,
        Done::Saved => Key::DictationPopupSaved,
    }
}

pub(crate) fn failure_key(failure: Failure) -> Key {
    match failure {
        Failure::NoSound => Key::DictationPopupNoSound,
        Failure::Microphone => Key::DictationPopupMicrophone,
        Failure::Agent => Key::DictationPopupAgent,
        Failure::Meeting => Key::DictationPopupMeeting,
        Failure::KeptInRecent => Key::DictationPopupKept,
        Failure::Failed => Key::DictationPopupFailed,
    }
}

/// The preview, ending in its tentative words (italic, muted). Only the
/// latest part shows, so the popup never grows past two lines.
fn preview(text: &str, palette: Palette) -> gpui::Div {
    const SHOWN: usize = 110;
    let text = text.trim();
    let start = text
        .char_indices()
        .rev()
        .nth(SHOWN)
        .map_or(0, |(index, _)| index);
    let shown = if start > 0 {
        format!("…{}", &text[start..])
    } else {
        text.to_owned()
    };
    let words: Vec<&str> = shown.split_whitespace().collect();
    let split = words.len().saturating_sub(2);
    let (committed, tail) = (words[..split].join(" "), words[split..].join(" "));
    div()
        .w_full()
        .whitespace_normal()
        .text_role(TextRole::Body)
        .italic()
        .text_color(palette.ink)
        .child(committed)
        .child(" ")
        .child(div().text_color(palette.muted).child(tail))
}

impl Focusable for DictationPopup {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for DictationPopup {
    fn render(&mut self, _: &mut gpui::Window, cx: &mut Context<Self>) -> impl IntoElement {
        let locale = i18n::locale(cx);
        let palette = Palette::new(self.notch, cx);
        let controller = self.controller.read(cx);
        let mode = Look::of(controller, cx).mode;
        let shell = div()
            .id("dictation-popup")
            .debug_selector(|| "dictation-popup".into())
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::key_down))
            .size_full()
            .flex()
            .flex_col()
            .justify_end()
            .bg(palette.ground)
            .text_color(palette.ink)
            .when_else(
                self.notch,
                |el| el.rounded_b(px(16.)),
                |el| el.rounded(px(22.)).border_1().border_color(palette.rim),
            );
        let Some(session) = controller.session() else {
            return shell;
        };
        let phase = session.phase;
        let active = session.is_active();
        let text = (mode == DictationPopupMode::WithText && Self::has_text(session))
            .then(|| session.partial.clone());
        let (signal, label): (gpui::AnyElement, SharedString) = match phase {
            Phase::Arming => (
                level_bars(0, palette).into_any_element(),
                i18n::t_in(locale, Key::DictationPopupArming).into(),
            ),
            Phase::Listening => (
                level_bars(session.level, palette).into_any_element(),
                i18n::t_in(locale, Key::DictationPopupListening).into(),
            ),
            Phase::Writing => {
                let words = i18n::t_in(locale, Key::DictationPopupWriting);
                (
                    div()
                        .text_role(TextRole::Label)
                        .child(words)
                        .into_any_element(),
                    words.into(),
                )
            }
            Phase::Done(done) => {
                let words = i18n::t_in(locale, done_key(done));
                (
                    div()
                        .text_role(TextRole::Label)
                        .child(words)
                        .into_any_element(),
                    words.into(),
                )
            }
            Phase::Failed(failure) => {
                let words = i18n::t_in(locale, failure_key(failure));
                (
                    div()
                        .min_w_0()
                        .truncate()
                        .text_role(TextRole::Label)
                        .child(words)
                        .into_any_element(),
                    words.into(),
                )
            }
        };
        let chip = (active && phase != Phase::Writing).then(|| {
            let words: SharedString = match &session.translate {
                Some(tag) => tag.to_uppercase().into(),
                None => i18n::t_in(locale, Key::DictationPopupOriginal).into(),
            };
            let translating = session.translate.is_some();
            let open = session.languages_open;
            let controller = self.controller.clone();
            Button::new("dictation-popup-translate")
                .ghost()
                .xsmall()
                .accessibility_label(i18n::fmt_in(
                    locale,
                    Key::DictationPopupTranslateAria,
                    &[("target", &words)],
                ))
                .tooltip(i18n::t_in(locale, Key::DictationPopupTranslateTitle))
                .toggled(open)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(3.))
                        .px(px(6.))
                        .rounded_full()
                        .bg(palette.chip)
                        .text_color(palette.accent)
                        .text_role(TextRole::Mono)
                        .when(translating, |el| {
                            el.child(
                                svg()
                                    .path(IconName::ArrowRight.path())
                                    .size(px(11.))
                                    .text_color(palette.accent),
                            )
                        })
                        .child(words)
                        .child(
                            svg()
                                .path(IconName::ChevronDown.path())
                                .size(px(11.))
                                .text_color(palette.accent),
                        ),
                )
                .on_click(move |_, _, cx| {
                    controller.update(cx, |ctl, cx| {
                        let open = ctl.session().is_some_and(|s| s.languages_open);
                        ctl.set_languages_open(!open, cx);
                    });
                })
        });
        let cancel = active.then(|| {
            let controller = self.controller.clone();
            Button::new("dictation-popup-cancel")
                .ghost()
                .xsmall()
                .icon(crate::ui::icons::DISMISS)
                .accessibility_label(i18n::t_in(locale, Key::DictationPopupCancel))
                .tooltip(i18n::t_in(locale, Key::DictationPopupCancelTitle))
                .on_click(move |_, _, cx| controller.update(cx, |ctl, cx| ctl.cancel(cx)))
        });
        let bar = div()
            .id("dictation-popup-bar")
            .spoken(Role::Status, label)
            .flex_none()
            .h(rems(2.75))
            .px(kit::SPACE_3)
            .flex()
            .items_center()
            .gap(kit::SPACE_2)
            .child(popup_face(phase, palette))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .justify_center()
                    .child(signal),
            )
            .children(chip)
            .children(cancel);
        let body = if session.languages_open {
            Some(self.language_list(session.translate.clone(), palette, cx))
        } else {
            text.map(|text| {
                div()
                    .px(kit::SPACE_4)
                    .pt(kit::SPACE_3)
                    .child(preview(&text, palette))
                    .into_any_element()
            })
        };
        shell.children(body).child(bar)
    }
}
