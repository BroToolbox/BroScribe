//! Localized interim shell pages (`Live`, `Import`, `Dictation`) introduced in
//! P2-1 until their full feature views land in later redesign phases.

use gpui::component::ActiveTheme as _;
use gpui::{
    App, AppContext as _, Context, Entity, FocusHandle, Focusable, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, Role, Styled as _, Subscription, Window, div,
};

use crate::i18n::{self, Key};
use crate::menu::ShowRecordingControls;
use crate::ui::kit::{self, ActionStyle, ActionVariant};
use crate::ui::record_control::{LiveRecordControls, RecordControl};
use crate::ui::type_scale::{TextRole, TextRoleExt as _};
use crate::ui::{heading, text_line};
use crate::views::library::LibraryView;

/// Interim `Route::Live` view holding session-bound live recording controls.
pub struct LiveView {
    controls: Entity<LiveRecordControls>,
    recording: bool,
    focus: FocusHandle,
    _watch: Subscription,
}

impl LiveView {
    pub fn new(control: &Entity<RecordControl>, cx: &mut Context<Self>) -> Self {
        let recording = control.read(cx).in_capture();
        let controls = cx.new(|cx| LiveRecordControls::new(control, cx));
        let watch = cx.observe(control, |this, control, cx| {
            let next = control.read(cx).in_capture();
            if this.recording != next {
                this.recording = next;
                cx.notify();
            }
        });
        Self {
            controls,
            recording,
            focus: cx.focus_handle(),
            _watch: watch,
        }
    }

    fn live_page(&self, cx: &Context<Self>) -> impl IntoElement {
        let body_key = if self.recording {
            Key::InterimLiveActiveBody
        } else {
            Key::InterimLiveIdleBody
        };
        let body = div()
            .p(kit::SPACE_6)
            .flex()
            .flex_col()
            .items_start()
            .gap(kit::SPACE_4)
            .child(
                heading("live-page-heading", i18n::t(Key::InterimLiveHeading, cx))
                    .text_role(TextRole::Title),
            )
            .child(
                text_line("live-page-body", Role::Label, i18n::t(body_key, cx))
                    .text_role(TextRole::Body)
                    .whitespace_normal()
                    .text_color(cx.theme().muted_foreground),
            )
            .child(self.controls.clone())
            .child(kit::design_button(
                "live-show-controls",
                i18n::t(Key::InterimLiveOpenControls, cx),
                ActionStyle::default(),
                cx,
                |_, window, cx| {
                    window.dispatch_action(Box::new(ShowRecordingControls), cx);
                },
            ));
        kit::scroll_y("live-page")
            .debug_selector(|| "live-page".into())
            .flex_1()
            .min_h_0()
            .min_w_0()
            .w_full()
            .child(body)
    }
}

impl Focusable for LiveView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for LiveView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .min_h_0()
            .flex()
            .flex_col()
            .track_focus(&self.focus)
            .child(self.live_page(cx))
    }
}

/// Interim `Route::Import` view preserving drop guidance and explicit picker
/// actions without opening native file dialogs on navigation.
pub struct ImportView {
    library: Entity<LibraryView>,
    focus: FocusHandle,
}

impl ImportView {
    pub fn new(library: Entity<LibraryView>, cx: &mut Context<Self>) -> Self {
        Self {
            library,
            focus: cx.focus_handle(),
        }
    }

    fn import_page(&self, cx: &Context<Self>) -> impl IntoElement {
        let body = div()
            .p(kit::SPACE_6)
            .flex()
            .flex_col()
            .items_start()
            .gap(kit::SPACE_4)
            .child(
                heading(
                    "import-page-heading",
                    i18n::t(Key::InterimImportHeading, cx),
                )
                .text_role(TextRole::Title),
            )
            .child(
                text_line(
                    "import-page-body",
                    Role::Label,
                    i18n::t(Key::InterimImportBody, cx),
                )
                .text_role(TextRole::Body)
                .whitespace_normal()
                .text_color(cx.theme().muted_foreground),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap(kit::SPACE_2)
                    .child(kit::design_button(
                        "import-choose-files",
                        i18n::t(Key::InterimImportChooseFiles, cx),
                        ActionStyle {
                            variant: ActionVariant::Primary,
                            ..ActionStyle::default()
                        },
                        cx,
                        |this: &mut Self, _, cx| {
                            this.library.update(cx, |library, cx| {
                                library.choose_recordings(cx);
                            });
                        },
                    ))
                    .child(kit::design_button(
                        "import-choose-folder",
                        i18n::t(Key::InterimImportChooseFolder, cx),
                        ActionStyle::default(),
                        cx,
                        |this: &mut Self, _, cx| {
                            this.library.update(cx, |library, cx| {
                                library.choose_folder(cx);
                            });
                        },
                    )),
            );
        kit::scroll_y("import-page")
            .debug_selector(|| "import-page".into())
            .flex_1()
            .min_h_0()
            .min_w_0()
            .w_full()
            .child(body)
    }
}

impl Focusable for ImportView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for ImportView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .min_h_0()
            .flex()
            .flex_col()
            .track_focus(&self.focus)
            .child(self.import_page(cx))
    }
}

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
