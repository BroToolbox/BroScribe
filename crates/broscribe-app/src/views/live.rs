//! `Route::Live` (D13): the recording in the main window.
//!
//! The page hosts the recording panel in its Live layout
//! ([`RecordingPanel::embedded`]), so the Live view, the recording controls
//! window and the compact panel are three surfaces of one session: they share
//! the agent's state and requests, and none of them owns capture. The panel is
//! made the first time the page is shown with the agent attached.

use std::cell::Cell;
use std::rc::Rc;

use gpui::component::ActiveTheme as _;
use gpui::{
    App, AppContext as _, Context, Entity, FocusHandle, Focusable, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, Role, Styled as _, Window, div,
};

use crate::i18n::{self, Key};
use crate::state::AppState;
use crate::ui::text_line;
use crate::ui::type_scale::{TextRole, TextRoleExt as _};
use crate::views::panel::RecordingPanel;

pub struct LiveView {
    state: Entity<AppState>,
    panel: Option<Entity<RecordingPanel>>,
    active: bool,
    focus: FocusHandle,
    /// Set while a close the user confirmed runs the window's close guards
    /// again.
    close_approved: Rc<Cell<bool>>,
}

impl LiveView {
    pub fn new(state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        Self {
            state,
            panel: None,
            active: false,
            focus: cx.focus_handle(),
            close_approved: Rc::default(),
        }
    }

    /// Start recording from the keyboard or menu, as the view's Start
    /// button would; `false` when the view can't take it.
    pub fn begin_recording(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.panel.as_ref().is_some_and(|panel| {
            panel.update(cx, |panel, cx| panel.live_begin_recording(window, cx))
        })
    }

    /// Bookmark from the keyboard or menu, as the visor's Bookmark would;
    /// `false` when nothing is recording here.
    pub fn bookmark(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.panel
            .as_ref()
            .is_some_and(|panel| panel.update(cx, |panel, cx| panel.live_bookmark(window, cx)))
    }

    /// A typed title or note, tag or participant draft not sent yet.
    pub fn has_unsaved_edits(&self, cx: &App) -> bool {
        self.panel
            .as_ref()
            .is_some_and(|panel| panel.read(cx).has_unsaved_edits(cx))
    }

    /// Whether the main window may close now: with drafts it asks first
    /// and closes once the user discards them.
    pub fn should_close(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(panel) = self.panel.clone() else {
            return true;
        };
        if self.close_approved.replace(false) || !panel.read(cx).has_unsaved_edits(cx) {
            return true;
        }
        if gpui::component::WindowExt::has_active_dialog(window, cx) {
            return false;
        }
        let approved = self.close_approved.clone();
        panel.update(cx, |panel, cx| {
            panel.confirm_draft_close(Key::PanelDiscardClose, window, cx, move |window, cx| {
                approved.set(true);
                crate::ui::windows::close_window_checked(window, cx);
                approved.set(false);
            });
        });
        false
    }

    /// The route changed: the Live layout ticks and reads the calendar only
    /// while it is shown. Leaving it never touches the recording.
    pub fn set_active(&mut self, active: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.active = active;
        if active {
            self.ensure_panel(window, cx);
        }
        if let Some(panel) = &self.panel {
            panel.update(cx, |panel, cx| panel.present_live(active, window, cx));
        }
    }

    fn ensure_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.panel.is_some() {
            return;
        }
        let state = self.state.read(cx);
        let (Some(daemon), Some(notifications), Some(agent)) = (
            state.daemon().cloned(),
            state.notifications(),
            state.agent_starter(),
        ) else {
            return;
        };
        let state = self.state.clone();
        self.panel =
            Some(cx.new(|cx| {
                RecordingPanel::embedded(daemon, notifications, state, agent, window, cx)
            }));
        cx.notify();
    }

    /// The embedded recording panel, once made.
    #[cfg(test)]
    pub(crate) fn panel(&self) -> Option<&Entity<RecordingPanel>> {
        self.panel.as_ref()
    }
}

impl Focusable for LiveView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for LiveView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.active && self.panel.is_none() {
            // The agent attached after the page was shown.
            let state = self.state.read(cx);
            if state.daemon().is_some()
                && state.notifications().is_some()
                && state.agent_starter().is_some()
            {
                cx.defer_in(window, |this, window, cx| {
                    if this.active {
                        this.set_active(true, window, cx);
                    }
                });
            }
        }
        let content = match &self.panel {
            Some(panel) => panel.clone().into_any_element(),
            // Without the agent's client there is nothing to record with.
            None => div()
                .p_4()
                .child(
                    text_line(
                        "live-unavailable",
                        Role::Status,
                        i18n::t(Key::PanelLiveDisconnected, cx),
                    )
                    .text_role(TextRole::Body)
                    .text_color(cx.theme().muted_foreground),
                )
                .into_any_element(),
        };
        div()
            .size_full()
            .min_h_0()
            .flex()
            .flex_col()
            .track_focus(&self.focus)
            .child(content)
    }
}
