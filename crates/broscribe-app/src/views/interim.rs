//! The localized interim `Dictation` page introduced in P2-1 until its full
//! feature view lands (P10-U2).

use gpui::component::ActiveTheme as _;
use gpui::{
    App, Context, FocusHandle, Focusable, InteractiveElement as _, IntoElement, ParentElement as _,
    Render, Role, Styled as _, Window, div,
};

use crate::i18n::{self, Key};
use crate::ui::kit;
use crate::ui::type_scale::{TextRole, TextRoleExt as _};
use crate::ui::{heading, text_line};

/// Interim `Route::Dictation` placeholder page.
pub struct DictationView {
    focus: FocusHandle,
}

impl DictationView {
    pub fn new(cx: &mut Context<Self>) -> Self {
        Self {
            focus: cx.focus_handle(),
        }
    }

    fn dictation_page(&self, cx: &Context<Self>) -> impl IntoElement {
        let body = div()
            .p(kit::SPACE_6)
            .flex()
            .flex_col()
            .items_start()
            .gap(kit::SPACE_4)
            .child(
                heading(
                    "dictation-page-heading",
                    i18n::t(Key::InterimDictationHeading, cx),
                )
                .text_role(TextRole::Title),
            )
            .child(
                text_line(
                    "dictation-page-body",
                    Role::Label,
                    i18n::t(Key::InterimDictationBody, cx),
                )
                .text_role(TextRole::Body)
                .whitespace_normal()
                .text_color(cx.theme().muted_foreground),
            );
        kit::scroll_y("dictation-page")
            .text_region(i18n::t(Key::NavDictation, cx))
            .debug_selector(|| "dictation-page".into())
            .flex_1()
            .min_h_0()
            .min_w_0()
            .w_full()
            .child(body)
    }
}

impl Focusable for DictationView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for DictationView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .min_h_0()
            .flex()
            .flex_col()
            .track_focus(&self.focus)
            .child(self.dictation_page(cx))
    }
}
