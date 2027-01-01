//! One explicit request from a listening shortcut through Review and Allow.
//! The recording path never creates this view or waits for its checks.

use super::{
    DictationHost, Live, Purpose, Scope, VisualChooser, VisualContextRequests, VisualPicker,
    VisualSession, VisualSource,
};
use crate::i18n::{self, Key};
use crate::state::AppState;
use broscribe_platform::WindowInspector;
use gpui::{App, AppContext as _, Context, Entity, Task, WeakEntity, Window};
use std::rc::Rc;

/// Fresh evidence independent of the picker and its saved coordinates.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DictationSurface {
    Unavailable,
    Editor,
    EditorWithIndicator,
}

pub(super) fn permitted(state: &AppState, cx: &App) -> bool {
    state.data_dir_watched()
        && state.settings_library_mismatch().is_none()
        && state.config().visual_context.dictation
        && state
            .dictation()
            .is_some_and(|controller| controller.read(cx).visual_access())
}

pub(super) type Observe = Rc<dyn Fn(&Scope, &Window, &App) -> DictationSurface>;

pub(super) struct Choice {
    state: WeakEntity<AppState>,
    pub(super) escape: Option<Entity<()>>,
    picker: Task<Option<VisualPicker>>,
    inspector: Box<dyn WindowInspector>,
}

struct Editor {
    state: WeakEntity<AppState>,
    _escape: Option<Entity<()>>,
    scope: Scope,
    requests: VisualContextRequests,
    observe: Observe,
}

impl DictationHost for Editor {
    fn live(&self, window: &Window, cx: &App) -> Option<Live<'_>> {
        let state = self.state.upgrade()?;
        let state = state.read(cx);
        if !self.scope.session.active()
            || self.scope.allow_local_ocr
            || !permitted(state, cx)
            || self.requests != state.config().visual_context
        {
            return None;
        }
        let indicator = match (self.observe)(&self.scope, window, cx) {
            DictationSurface::Unavailable => return None,
            DictationSurface::Editor => None,
            DictationSurface::EditorWithIndicator => Some(&self.scope),
        };
        Some(Live {
            current: Some(&self.scope),
            indicator,
            requests: &self.requests,
            accessibility_permission: true,
            local_ocr_permission: false,
            excluded: false,
            paused: false,
        })
    }
}

impl VisualSession {
    /// Call only from an explicit user action in this view's window.
    /// Supply a nonblocking, independent observation of the original editor,
    /// crop and control visibility. Report uncertainty as Unavailable and
    /// revoke on loss between draws or when removing the view.
    pub fn choose_dictation(
        &mut self,
        state: &Entity<AppState>,
        inspector: Box<dyn WindowInspector>,
        observe: impl Fn(&Scope, &Window, &App) -> DictationSurface + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if window.window_handle().window_id() != self.owner {
            return;
        }
        self.revoke(window, cx);
        if !window.is_window_active() || !window.is_visible() {
            return;
        }
        let choice = Choice::pin(state, inspector, cx);
        self.mount_dictation(choice, Rc::new(observe), window, cx);
    }

    pub(super) fn mount_dictation(
        &mut self,
        choice: Choice,
        observe: Observe,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Choice {
            state,
            escape,
            picker,
            inspector,
        } = choice;
        let chooser =
            cx.new(|cx| VisualChooser::loading(Purpose::Dictation, picker, inspector, window, cx));
        self.mount_chooser(
            chooser,
            move |this, selection, window, cx| {
                let host = Editor {
                    state: state.clone(),
                    _escape: escape,
                    scope: selection.scope().clone(),
                    requests: selection.picker.requests.clone(),
                    observe,
                };
                if this.offer_dictation(selection, Rc::new(host), window, cx)
                    && let Some(controller) = state
                        .upgrade()
                        .and_then(|s| s.read(cx).dictation().cloned())
                    && controller.read(cx).session().is_some_and(|s| !s.literal)
                {
                    this.spelling = Some(super::spelling::Controls::new(
                        &controller,
                        selection.scope().session.clone(),
                        cx,
                    ));
                }
            },
            window,
            cx,
        );
    }
}

impl Choice {
    /// Compare the independent shortcut identity with the checked selection.
    /// The UI checks the committed panel and its controls. The inspector
    /// checks the editor and crop off the UI thread, including between draws.
    pub(super) fn bind_panel(
        &mut self,
        window: &Window,
        capture: super::VisualCapture,
    ) -> Option<Observe> {
        let (editor_pid, _) = capture.editor_window()?;
        let current = self.inspector.bind_dictation_panel(window, editor_pid)?;
        Some(Rc::new(move |scope, window, cx| {
            if !capture.matches_editor(scope)
                || !window.is_window_active()
                || !window.is_visible()
                || !current.present()
            {
                return DictationSurface::Unavailable;
            }
            // Consent can be offered before the active indicator exists.
            // Panel::shown independently requires the painted controls.
            if current.has_indicator(
                i18n::t(Key::VisualAllowed, cx),
                i18n::t(Key::VisualRevoke, cx),
            ) {
                DictationSurface::EditorWithIndicator
            } else {
                DictationSurface::Editor
            }
        }))
    }

    pub(super) fn pin(
        state: &Entity<AppState>,
        inspector: Box<dyn WindowInspector>,
        cx: &mut App,
    ) -> Self {
        // Pin the capture now, before the first await. A later shortcut
        // cannot inherit this click, even in the same editor.
        let escape = state
            .read(cx)
            .dictation()
            .cloned()
            .and_then(|ctl| ctl.update(cx, |ctl, cx| ctl.visual_prompt(cx)));
        let picker = state.update(cx, |state, cx| {
            if permitted(state, cx) {
                state.visual_picker(VisualSource::Dictation, cx)
            } else {
                state.visual_policy.revoke();
                Task::ready(None)
            }
        });
        Self {
            state: state.downgrade(),
            escape,
            picker,
            inspector,
        }
    }
}
