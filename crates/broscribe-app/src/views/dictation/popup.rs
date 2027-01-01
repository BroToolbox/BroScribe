//! The dictation popup: a nonactivating floating pill at the bottom or top
//! of the screen, or a black panel that grows out of the camera notch
//! (`PopStates`, D19, D24).
//!
//! Reduced motion holds everywhere (K11): no spinner, blinking cursor, timer
//! or animated wave. The level bars move only when the agent reports a new
//! level step, and the popup snaps to each state's size.

use std::rc::Rc;

use broscribe_core::dictation_config::{DictationPopupMode, DictationPopupPosition};
use broscribe_platform::overlay::{
    DictationOverlayPlacement, OverlayFocus, OverlayPresence, RecordingOverlay,
};
use gpui::component::button::{ButtonCustomVariant, ButtonVariants as _};
use gpui::component::input::{InputEvent, InputState};
use gpui::component::{ActiveTheme as _, IconName, IconNamed as _, Sizable as _};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, AppContext as _, Bounds, Context, Entity, FocusHandle, Focusable, FontStyle,
    HighlightStyle, Hsla, InteractiveElement as _, IntoElement, KeyDownEvent, ParentElement as _,
    Pixels, Render, Role, ScrollHandle, SharedString, Size, StatefulInteractiveElement as _,
    Styled as _, StyledText, Subscription, WindowBackgroundAppearance, WindowBounds, WindowHandle,
    WindowKind, WindowOptions, div, px, rems, rgb, size, svg,
};

use crate::dictation::{
    DictationController, Done, Failure, LEVEL_STEPS, LiveInput, Phase, Session,
};
use crate::i18n::{self, Key, Locale};
use crate::ui::brand::brand;
use crate::ui::kit::{self, Button, Input};
use crate::ui::type_scale::{TextRole, TextRoleExt as _};
use crate::ui::{Spoken as _, assets};

/// Shared nonactivating window and its native placement observer.
pub(super) struct Panel {
    handle: WindowHandle<gpui::component::Root>,
    _presence: Box<dyn OverlayPresence>,
}

impl Panel {
    pub(super) fn close(self, cx: &mut App) {
        let handle: gpui::AnyWindowHandle = self.handle.into();
        let _ = handle.update(cx, |_, window, cx| {
            crate::ui::windows::close_window_checked(window, cx);
        });
    }
}

pub struct PopupWindow {
    panel: Panel,
    view: Entity<DictationPopup>,
}

impl PopupWindow {
    /// Hands the keyboard back if the list took it, then closes the window.
    /// Never call it while the popup's own window is updating (from its
    /// click handlers): defer it to the end of the effect cycle.
    pub fn close(self, cx: &mut App) {
        let view = self.view.clone();
        // Through the untyped handle: the checked close reads the root view,
        // which a typed update would hold.
        let window: gpui::AnyWindowHandle = self.panel.handle.into();
        let _ = window.update(cx, |_, window, cx| {
            view.update(cx, |view, cx| view.release_keyboard(window, cx));
            crate::ui::windows::close_window_checked(window, cx);
        });
    }

    #[cfg(test)]
    pub(crate) fn handle(&self) -> WindowHandle<gpui::component::Root> {
        self.panel.handle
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
/// BroScribe; `None` where the platform cannot float it. Reads the
/// controller, so it runs outside the controller's own updates.
pub(crate) fn open(controller: Entity<DictationController>, cx: &mut App) -> Option<PopupWindow> {
    let (overlay, look) = {
        let ctl = controller.read(cx);
        (ctl.overlay().clone(), Look::of(ctl, cx))
    };
    let placement = placement(look.position);
    let notch = placement == DictationOverlayPlacement::Notch
        && overlay.notch_geometry_at_pointer().is_some();
    let size = content_size(None, look.mode, false, cx);
    let mut popup = None;
    let panel = open_panel(overlay.as_ref(), placement, size, cx, |window, cx| {
        let view = cx.new(|cx| DictationPopup::new(controller, notch, window, cx));
        popup = Some(view.clone());
        view
    })?;
    Some(PopupWindow {
        panel,
        view: popup?,
    })
}

/// Create hidden so the platform can place and show the panel without
/// first activating BroScribe or flashing a window on another display.
pub(super) fn open_panel<V: Render + 'static>(
    overlay: &dyn RecordingOverlay,
    placement: DictationOverlayPlacement,
    size: Size<Pixels>,
    cx: &mut App,
    build: impl FnOnce(&mut gpui::Window, &mut App) -> Entity<V>,
) -> Option<Panel> {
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
    let opened = cx.open_window_sync(options, |window, cx| {
        crate::ui::theme::follow_appearance(window, cx);
        let view = build(window, cx);
        cx.new(|cx| gpui::component::Root::new(view, window, cx))
    });
    let handle = match opened {
        Ok(handle) => handle,
        Err(error) => {
            tracing::warn!(%error, "opening the dictation panel");
            return None;
        }
    };
    let presented = handle.update(cx, |_, window, _| {
        overlay.present_dictation_popup(&*window, placement)
    });
    match presented {
        Ok(Ok(presence)) => Some(Panel {
            handle,
            _presence: presence,
        }),
        Ok(Err(error)) => {
            tracing::warn!(code = error.code(), "dictation panel unavailable");
            let window: gpui::AnyWindowHandle = handle.into();
            let _ = window.update(cx, |_, window, cx| {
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

// The native panel must reserve the same space as the bar at every reading size.
const BAR_REMS: f32 = 2.75;

/// The content size for a state, below any notch clearance. Sizes snap.
pub(crate) fn content_size(
    session: Option<&Session>,
    mode: DictationPopupMode,
    has_text: bool,
    cx: &App,
) -> Size<Pixels> {
    let bar = cx.theme().font_size.max(px(16.)) * BAR_REMS;
    let compact = size(px(360.), bar);
    let Some(session) = session else {
        return compact;
    };
    if session.languages_open {
        return size(px(360.), px(312.) + bar);
    }
    match session.phase {
        Phase::Done(Done::Saved) => size(px(220.), bar),
        Phase::Done(_) | Phase::Failed(_) => compact,
        _ if mode == DictationPopupMode::WithText && has_text => size(px(400.), px(68.) + bar),
        _ => compact,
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
    /// A row under the pointer, and the keyboard's row.
    pub hover: Hsla,
    /// The search field's fill.
    pub field: Hsla,
}

impl Palette {
    pub(crate) fn new(notch: bool, cx: &App) -> Self {
        let colours = brand(cx);
        if notch {
            // The notch panel is black in every theme (D24), so none of its
            // colours come from the theme.
            Self {
                ground: rgb(0x000000).into(),
                rim: rgb(0x000000).into(),
                ink: rgb(0xf4f2f8).into(),
                muted: rgb(0xa8a3b3).into(),
                accent: rgb(0xb79cff).into(),
                chip: rgb(0x2a2733).into(),
                recording: rgb(0xf06a6a).into(),
                hover: rgb(0x1f1d26).into(),
                field: rgb(0x16151b).into(),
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
                hover: colours.visor_foreground.opacity(0.08),
                field: colours.visor_foreground.opacity(0.06),
            }
        }
    }

    /// A ghost button drawn in this palette rather than the theme's.
    fn ghost(self, cx: &App) -> ButtonCustomVariant {
        ButtonCustomVariant::new(cx)
            .color(self.ground.opacity(0.))
            .foreground(self.ink)
            .hover(self.hover)
            .active(self.chip)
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
    applied_position: DictationPopupPosition,
    focus: FocusHandle,
    /// The language list is open here.
    list_open: bool,
    /// The search got the keyboard when the list opened. Tracked here, not
    /// read from the focus, because clicking a row moves focus first.
    picker_focused: bool,
    /// The keyboard's row among the pickable rows.
    selected: usize,
    list_scroll: ScrollHandle,
    _subscriptions: [Subscription; 4],
}

/// The rows of the list a person can pick, with their row index.
fn pickable(rows: &[LanguageRow]) -> Vec<(usize, Option<String>)> {
    rows.iter()
        .enumerate()
        .filter_map(|(index, row)| match row {
            LanguageRow::DontTranslate => Some((index, None)),
            LanguageRow::Language(tag) => Some((index, Some(tag.clone()))),
            LanguageRow::Heading(_) => None,
        })
        .collect()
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
        let live = cx.subscribe_in(&controller, window, |this, _, _: &LiveInput, window, cx| {
            this.follow(window, cx);
            cx.notify();
        });
        let typed = cx.subscribe_in(&search, window, |this, _, event: &InputEvent, _, cx| {
            if let InputEvent::Change = event {
                this.selected = 0;
                this.list_scroll.scroll_to_item(0);
                cx.notify();
            }
        });
        let activation = cx.observe_window_activation(window, |this, window, cx| {
            if !window.is_window_active() && this.picker_focused {
                this.picker_focused = false;
                this.controller
                    .update(cx, |ctl, _| ctl.set_picker_focus(false));
                cx.notify();
            }
        });
        let applied_position = Look::of(controller.read(cx), cx).position;
        Self {
            controller,
            notch,
            search,
            applied: content_size(None, DictationPopupMode::WithText, false, cx),
            applied_position,
            focus: cx.focus_handle(),
            list_open: false,
            picker_focused: false,
            selected: 0,
            list_scroll: ScrollHandle::new(),
            _subscriptions: [watch, live, typed, activation],
        }
    }

    fn has_text(session: &Session) -> bool {
        !session.partial.trim().is_empty()
    }

    /// Whether the open list shows its search (it has the keyboard).
    #[cfg(test)]
    pub(crate) fn searching(&self) -> bool {
        self.list_open && self.picker_focused
    }

    /// Whether it is drawn as part of the camera notch.
    #[cfg(test)]
    pub(crate) fn in_notch(&self) -> bool {
        self.notch
    }

    fn overlay(&self, cx: &App) -> Rc<dyn RecordingOverlay> {
        self.controller.read(cx).overlay().clone()
    }

    /// Snaps the window to the state's size and moves the keyboard with the
    /// language list.
    fn follow(&mut self, window: &mut gpui::Window, cx: &mut Context<Self>) {
        let (wanted, open, position) = {
            let controller = self.controller.read(cx);
            let Some(session) = controller.session() else {
                return;
            };
            let look = Look::of(controller, cx);
            (
                content_size(Some(session), look.mode, Self::has_text(session), cx),
                session.languages_open,
                look.position,
            )
        };
        let overlay = self.overlay(cx);
        if wanted != self.applied || position != self.applied_position {
            if wanted != self.applied {
                let clearance = window.viewport_size().height - self.applied.height;
                self.applied = wanted;
                window.resize(size(wanted.width, wanted.height + clearance.max(px(0.))));
            }
            self.applied_position = position;
            match overlay.reposition_dictation_popup(&*window, placement(position)) {
                // It moved to the pointer's display, which may have no notch.
                Ok(()) => {
                    self.notch = position == DictationPopupPosition::Notch
                        && overlay.notch_geometry_at_pointer().is_some();
                }
                Err(error) => {
                    tracing::debug!(code = error.code(), "repositioning the dictation popup");
                }
            }
        }
        if open && !self.list_open {
            self.list_open = true;
            self.selected = 0;
            self.list_scroll.scroll_to_item(0);
            self.claim_keyboard(&overlay, window, cx);
        } else if !open && self.list_open {
            self.list_open = false;
            self.release_keyboard(window, cx);
        }
    }

    /// Asks for the keyboard for the search. Only a panel that really became
    /// key takes Esc from the global shortcut; otherwise (BroScribe in the
    /// background) the list works by pointer and Esc still cancels.
    fn claim_keyboard(
        &mut self,
        overlay: &Rc<dyn RecordingOverlay>,
        window: &mut gpui::Window,
        cx: &mut Context<Self>,
    ) {
        let focused = matches!(
            overlay.focus_for_user_request(&*window),
            Ok(OverlayFocus::Native)
        );
        self.picker_focused = focused;
        self.search.update(cx, |search, cx| {
            search.set_value("", window, cx);
            if focused {
                search.focus(window, cx);
            }
        });
        self.controller
            .update(cx, |ctl, _| ctl.set_picker_focus(focused));
    }

    /// Hands the keyboard back to where it was, if the list took it.
    pub(crate) fn release_keyboard(&mut self, window: &mut gpui::Window, cx: &mut Context<Self>) {
        if !std::mem::take(&mut self.picker_focused) {
            return;
        }
        if let Err(error) = self.overlay(cx).return_user_focus(&*window) {
            tracing::debug!(
                code = error.code(),
                "returning focus from the dictation popup"
            );
        }
        self.focus.focus(window, cx);
    }

    fn key_down(&mut self, event: &KeyDownEvent, _: &mut gpui::Window, cx: &mut Context<Self>) {
        if event.keystroke.key == "escape" {
            self.controller.update(cx, |ctl, cx| ctl.escape(cx));
            cx.stop_propagation();
        }
    }

    /// Up and Down move through the list, Enter picks; before the search
    /// field sees them.
    fn list_keys(&mut self, event: &KeyDownEvent, _: &mut gpui::Window, cx: &mut Context<Self>) {
        if !self.list_open || event.keystroke.modifiers.modified() {
            return;
        }
        let (rows, _) = self.rows(cx);
        let pickable = pickable(&rows);
        if pickable.is_empty() {
            return;
        }
        let last = pickable.len() - 1;
        match event.keystroke.key.as_str() {
            "down" => self.selected = (self.selected.min(last) + 1).min(last),
            "up" => self.selected = self.selected.min(last).saturating_sub(1),
            "enter" => {
                let target = pickable[self.selected.min(last)].1.clone();
                cx.stop_propagation();
                self.controller
                    .update(cx, |ctl, cx| ctl.set_translate(target, cx));
                return;
            }
            _ => return,
        }
        cx.stop_propagation();
        self.list_scroll.scroll_to_item(pickable[self.selected].0);
        cx.notify();
    }

    fn rows(&self, cx: &App) -> (Vec<LanguageRow>, Vec<String>) {
        let config = self.controller.read(cx).app_config(cx);
        let query = if self.picker_focused {
            self.search.read(cx).value().to_string()
        } else {
            String::new()
        };
        let preferred = config.effective_preferred_languages();
        let rows = language_rows(
            &preferred,
            &config.dictation.recent_translate_languages,
            &query,
            i18n::locale(cx),
            usize::MAX,
        );
        (rows, preferred)
    }

    fn language_list(
        &self,
        selected: Option<String>,
        palette: Palette,
        cx: &App,
    ) -> gpui::AnyElement {
        let locale = i18n::locale(cx);
        let (rows, preferred) = self.rows(cx);
        let keyboard_row = self
            .picker_focused
            .then(|| pickable(&rows))
            .and_then(|pickable| {
                pickable
                    .get(self.selected.min(pickable.len().saturating_sub(1)))
                    .map(|(index, _)| *index)
            });
        let empty = rows.is_empty();
        let in_yours = i18n::t_in(locale, Key::SelectLanguageInYourLanguages);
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
                // Your languages carry ★, said as "In Your languages".
                let yours = target
                    .as_deref()
                    .is_some_and(|tag| preferred.iter().any(|p| p.eq_ignore_ascii_case(tag)));
                let spoken: SharedString = if yours {
                    format!("{label}, {in_yours}").into()
                } else {
                    label.clone().into()
                };
                let checked = target.as_deref().map(str::to_lowercase)
                    == selected.as_deref().map(str::to_lowercase);
                let controller = self.controller.clone();
                Button::new(("dictation-popup-language", index))
                    .custom(palette.ghost(cx))
                    .tab_stop(false)
                    .small()
                    .w_full()
                    .accessibility_label(spoken)
                    .toggled(checked)
                    .when(keyboard_row == Some(index), |row| row.bg(palette.hover))
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .items_center()
                            .gap(kit::SPACE_2)
                            .text_color(palette.ink)
                            .child(div().flex_1().min_w_0().truncate().child(if yours {
                                format!("★ {label}")
                            } else {
                                label.to_string()
                            }))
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
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap_1()
            .p(kit::SPACE_2)
            // Typing needs the keyboard; without it the list is picked by pointer.
            .when(self.picker_focused, |el| {
                el.child(
                    div().flex_none().text_color(palette.ink).child(
                        Input::new(&self.search)
                            .small()
                            .bg(palette.field)
                            .border_color(palette.chip)
                            .text_color(palette.ink)
                            .aria_label(i18n::t_in(locale, Key::DictationPopupSearch)),
                    ),
                )
            })
            // The search owns the list: Up and Down move through it, so the
            // rows are no Tab stops.
            .child(
                kit::scroll_y("dictation-popup-language-rows")
                    .track_scroll(&self.list_scroll)
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .children(list),
            )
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
        .flex_none()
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
        Done::Copied(reason) => super::copy_key(reason),
        Done::Protected => Key::DictationProtected,
        Done::Saved => Key::DictationPopupSaved,
        Done::Temporary => Key::DictationTemporaryReady,
    }
}

pub(crate) fn failure_key(failure: Failure) -> Key {
    match failure {
        Failure::NoSound => Key::DictationPopupNoSound,
        Failure::NoInput => Key::DictationPopupNoInput,
        Failure::NoSpeech => Key::DictationPopupNoSpeech,
        Failure::Microphone => Key::DictationPopupMicrophone,
        Failure::Agent => Key::DictationPopupAgent,
        Failure::UpdateAgent => Key::DictationTemporaryUpdate,
        Failure::TemporaryIncomplete => Key::DictationTemporaryIncomplete,
        Failure::ShortcutInterrupted => Key::DictationShortcutInterrupted,
        Failure::ShortcutSaved => Key::DictationShortcutSaved,
        Failure::Meeting => Key::DictationPopupMeeting,
        Failure::MeetingStopped => Key::DictationPopupMeetingStopped,
        Failure::Delivery => Key::DictationDeliveryFailed,
        Failure::ReviewRewrite => Key::DictationPopupReviewRewrite,
        Failure::KeptInRecent => Key::DictationPopupKept,
        Failure::Failed => Key::DictationPopupFailed,
    }
}

pub(crate) fn input_key(session: &Session) -> Key {
    if session.channel_fallback {
        return match (session.first_signal_ms.is_some(), session.mic_fallback) {
            (false, false) => Key::DictationPopupPreparingMix,
            (false, true) => Key::DictationPopupPreparingDefaultMix,
            (true, false) => Key::DictationPopupReadyMix,
            (true, true) => Key::DictationPopupReadyDefaultMix,
        };
    }
    match (session.phase, session.mic_fallback) {
        (Phase::Arming, true) => Key::DictationPopupPreparingDefault,
        (Phase::Arming, false) => Key::DictationPopupArming,
        (_, true) if session.first_signal_ms.is_some() => Key::DictationPopupReadyDefault,
        _ if session.first_signal_ms.is_some() => Key::DictationPopupReady,
        _ => Key::DictationPopupListening,
    }
}

pub(crate) fn writing_key(session: &Session) -> Key {
    if session.awaiting_spelling() {
        Key::DictationPopupReviewSpelling
    } else {
        Key::DictationPopupWriting
    }
}

/// The preview, ending in its tentative words (italic, muted); the words
/// before them stay upright. Only the latest part shows, so the popup never
/// grows past two lines.
fn preview(text: &str, palette: Palette) -> gpui::Div {
    let (shown, tentative) = preview_text(text);
    let highlight = HighlightStyle {
        font_style: Some(FontStyle::Italic),
        color: Some(palette.muted),
        ..HighlightStyle::default()
    };
    div()
        .w_full()
        .whitespace_normal()
        .text_role(TextRole::Body)
        .text_color(palette.ink)
        .child(StyledText::new(shown).with_highlights([(tentative, highlight)]))
}

/// The preview's visible text and the byte range of its last two words.
pub(crate) fn preview_text(text: &str) -> (String, std::ops::Range<usize>) {
    const SHOWN: usize = 110;
    const TENTATIVE: usize = 2;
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
    let tail = shown
        .char_indices()
        .filter(|&(index, c)| {
            !c.is_whitespace()
                && shown[..index]
                    .chars()
                    .next_back()
                    .is_none_or(char::is_whitespace)
        })
        .map(|(index, _)| index)
        .rev()
        .nth(TENTATIVE - 1)
        .unwrap_or(0);
    let end = shown.len();
    (shown, tail..end)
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
            .capture_key_down(cx.listener(Self::list_keys))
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
        let active = session.can_cancel();
        let text = (mode == DictationPopupMode::WithText && Self::has_text(session))
            .then(|| session.partial.clone());
        let terminal = |key| {
            let words = i18n::t_in(locale, key);
            (
                div()
                    .min_w_0()
                    .truncate()
                    .text_role(TextRole::Label)
                    .child(words)
                    .into_any_element(),
                SharedString::from(words),
            )
        };
        let (signal, label): (gpui::AnyElement, SharedString) = match phase {
            Phase::Arming | Phase::Listening => {
                let words = i18n::t_in(locale, input_key(session));
                (
                    div()
                        .flex()
                        .min_w_0()
                        .items_center()
                        .gap(kit::SPACE_2)
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_role(TextRole::Caption)
                                .child(words),
                        )
                        .when(phase == Phase::Listening, |el| {
                            el.child(level_bars(session.level, palette))
                        })
                        .into_any_element(),
                    words.into(),
                )
            }
            Phase::Writing => terminal(writing_key(session)),
            Phase::Done(done) => terminal(done_key(done)),
            Phase::Failed(failure) => terminal(failure_key(failure)),
        };
        let can_translate =
            active && !session.literal && phase != Phase::Writing && session.can_verify_target();
        let chip = can_translate.then(|| {
            let words: SharedString = match &session.translate {
                Some(tag) => tag.to_uppercase().into(),
                None => i18n::t_in(locale, Key::DictationPopupOriginal).into(),
            };
            let translating = session.translate.is_some();
            let open = session.languages_open;
            let controller = self.controller.clone();
            Button::new("dictation-popup-translate")
                .custom(palette.ghost(cx))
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
        let terms = controller.preview_available(cx).then(|| {
            let controller = self.controller.clone();
            let serial = session.serial;
            let label = i18n::t_in(locale, Key::DictationPopupTerms);
            Button::new("dictation-popup-terms")
                .custom(palette.ghost(cx))
                .xsmall()
                .accessibility_label(label)
                .tooltip(label)
                .child(
                    svg()
                        .path(IconName::FileText.path())
                        .size(px(14.))
                        .text_color(palette.ink),
                )
                .on_click(move |_, _, cx| {
                    DictationController::open_preview(&controller, serial, cx)
                })
        });
        let cancel = active.then(|| {
            let controller = self.controller.clone();
            let (action, hint) = if session.awaiting_spelling() {
                (
                    Key::DictationPopupCloseReview,
                    Key::DictationPopupCloseReview,
                )
            } else {
                (Key::DictationPopupCancel, Key::DictationPopupCancelTitle)
            };
            Button::new("dictation-popup-cancel")
                .custom(palette.ghost(cx))
                .xsmall()
                .child(
                    svg()
                        .path(crate::ui::icons::DISMISS.path())
                        .size(px(14.))
                        .text_color(palette.ink),
                )
                .accessibility_label(i18n::t_in(locale, action))
                .tooltip(i18n::t_in(locale, hint))
                .on_click(move |_, _, cx| controller.update(cx, |ctl, cx| ctl.cancel(cx)))
        });
        let bar = div()
            .id("dictation-popup-bar")
            .spoken(Role::Status, label)
            .flex_none()
            .h(rems(BAR_REMS))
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
            .when(active && session.literal, |bar| {
                let label = i18n::t_in(locale, Key::DictationPopupLiteral);
                bar.child(
                    div()
                        .id("dictation-popup-literal")
                        .spoken(Role::Label, label)
                        .text_role(TextRole::Caption)
                        .child(label),
                )
            })
            .children(terms)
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
