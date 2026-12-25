//! A drag source that stays above System Settings while the user grants access.

use std::{path::PathBuf, time::Duration};

use broscribe_platform::SettingsPane;
use broscribe_platform::overlay::{DictationOverlayPlacement, RecordingOverlay};
use gpui::component::button::ButtonVariants as _;
use gpui::component::{ActiveTheme as _, Sizable as _};
use gpui::{
    App, AppContext as _, Context, InteractiveElement as _, IntoElement, ParentElement as _,
    Render, Role, StatefulInteractiveElement as _, Styled as _, Task, WeakEntity, Window, div, px,
    rems, size,
};

use super::popup::{Panel, open_panel};
use crate::dictation::{DictationController, Notice};
use crate::i18n::{self, Key};
use crate::ui::brand::brand;
use crate::ui::kit::{self, Button};
use crate::ui::type_scale::{TextRole, TextRoleExt as _};
use crate::ui::{icons, text_line};

pub(crate) struct PermissionBar {
    pub notice: Notice,
    panel: Panel,
    _watch: Task<()>,
}

impl PermissionBar {
    pub fn open(
        pane: SettingsPane,
        path: PathBuf,
        overlay: &dyn RecordingOverlay,
        cx: &mut Context<DictationController>,
    ) -> Option<Self> {
        let (notice, instruction) = match pane {
            SettingsPane::Accessibility => {
                (Notice::Accessibility, Key::DictationPermissionAccessibility)
            }
            SettingsPane::InputMonitoring => (
                Notice::InputMonitoring,
                Key::DictationPermissionInputMonitoring,
            ),
            _ => return None,
        };
        let rem = cx.theme().font_size.max(px(16.));
        let controller = cx.weak_entity();
        let panel = open_panel(
            overlay,
            DictationOverlayPlacement::Bottom,
            size(rem * 41., rem * 5.),
            cx,
            |_, cx| {
                cx.new(|_| BarView {
                    controller,
                    instruction,
                    app: PermissionApp(path),
                })
            },
        )?;
        // System Settings can remain frontmost throughout. Drop this task
        // with the bar so idle dictation has no timer.
        let watch = cx.spawn(async move |controller, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                if controller
                    .update(cx, DictationController::check_permission_bar)
                    .is_err()
                {
                    break;
                }
            }
        });
        Some(Self {
            notice,
            panel,
            _watch: watch,
        })
    }

    pub fn close(self, cx: &mut App) {
        self.panel.close(cx);
    }
}

struct BarView {
    controller: WeakEntity<DictationController>,
    instruction: Key,
    app: PermissionApp,
}

/// Inside the panel GPUI shows the logo. Outside it the system gets the
/// running bundle's file URL, even for an app moved out of /Applications.
#[derive(Clone)]
struct PermissionApp(PathBuf);

impl Render for PermissionApp {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        kit::bro_logo(px(44.), cx)
    }
}

impl PermissionApp {
    fn payload(&self) -> gpui::ExternalDragPayload {
        gpui::ExternalDragPayload::Files(gpui::FileDragPaths::new([(self.0.clone(), true)]))
    }
}

impl Render for BarView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let locale = i18n::locale(cx);
        let colours = brand(cx);
        let close = i18n::t_in(locale, Key::CommonClose);
        let app = div()
            .id("dictation-permission-app")
            .debug_selector(|| "dictation-permission-app".into())
            .flex()
            .flex_1()
            .items_center()
            .gap(kit::SPACE_3)
            .min_w_0()
            .cursor(gpui::CursorStyle::OpenHand)
            .on_drag(self.app.clone(), |app, _, _, cx| cx.new(|_| app.clone()))
            .external_drag_payload(|app: &PermissionApp, _, _| Some(app.payload()))
            .child(
                div()
                    .relative()
                    .flex_none()
                    .p(kit::SPACE_1)
                    .child(kit::dashed_border(
                        colours.visor_accent,
                        rems(0.08),
                        Some(kit::RADIUS_INSET),
                    ))
                    .child(kit::bro_logo(px(44.), cx)),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .min_w_0()
                    .gap(kit::SPACE_HALF)
                    .child(
                        text_line(
                            "dictation-permission-help",
                            Role::Label,
                            i18n::t_in(locale, self.instruction),
                        )
                        .text_role(TextRole::Label)
                        .whitespace_normal(),
                    )
                    .child(
                        text_line(
                            "dictation-permission-hint",
                            Role::Label,
                            i18n::t_in(locale, Key::DictationPermissionHint),
                        )
                        .text_role(TextRole::Caption)
                        .text_color(cx.theme().muted_foreground)
                        .whitespace_normal(),
                    ),
            );
        div()
            .size_full()
            .flex()
            .items_center()
            .gap(kit::SPACE_3)
            .px(kit::SPACE_3)
            .rounded(kit::RADIUS_CARD)
            .border_1()
            .border_color(colours.visor_rim)
            .bg(colours.visor)
            .text_color(colours.visor_foreground)
            .child(app)
            .child(
                kit::text_action(
                    "dictation-permission-reveal",
                    i18n::t_in(locale, Key::PlatformRevealMacos),
                    cx,
                    |this, _, cx| cx.reveal_path(&this.app.0),
                )
                .self_center(),
            )
            .child(
                Button::new("dictation-permission-close")
                    .ghost()
                    .small()
                    .icon(icons::DISMISS)
                    .accessibility_label(close)
                    .tooltip(close)
                    .on_click(cx.listener(|this, _, _, cx| {
                        let _ = this
                            .controller
                            .update(cx, DictationController::close_permission_bar);
                    })),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_drag_exports_the_running_app_as_a_directory() {
        let path = PathBuf::from("/Synthetic/My Copy.app");
        let gpui::ExternalDragPayload::Files(files) = PermissionApp(path.clone()).payload();
        assert_eq!(files.entries(), [(path, true)]);
    }
}
