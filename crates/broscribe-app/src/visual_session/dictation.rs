//! One explicit request from a listening shortcut through Review and Allow.
//! The recording path never creates this view or waits for its checks.

use super::{
    ChooserEvent, DictationHost, Live, Purpose, Scope, VisualChooser, VisualContextRequests,
    VisualPicker, VisualSelection, VisualSession,
};
use crate::i18n::{self, Key};
use crate::state::AppState;
use broscribe_platform::WindowInspector;
use futures::future::{Either, select};
use gpui::{App, AppContext as _, Context, Entity, Task, WeakEntity, Window};
use std::{rc::Rc, time::Duration};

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
    _visibility: Task<()>,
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
    // Covering part of the window need not cause a GPUI draw or an
    // activation event. While consent or terms are on screen, sample
    // the stack and original document without redrawing or reading text.
    fn watch_visibility(
        selection: &VisualSelection,
        window: &Window,
        cx: &Context<Self>,
    ) -> Task<()> {
        let session = selection.scope.session.clone();
        let area = selection.scope.target.area();
        let probe = selection.probe.clone();
        let interrupt = selection.picker.interrupt.clone();
        let slots = selection.picker.probes.clone();
        let clock = cx.background_executor().clone();
        cx.spawn_in(window, async move |view, cx| {
            loop {
                clock.timer(Duration::from_millis(200)).await;
                if !session.active() {
                    return;
                }
                let shown = cx.update(|window, cx| {
                    let view = view.upgrade()?;
                    let view = view.read(cx);
                    let panel = view.panel.as_ref()?;
                    if panel.scope.session != session {
                        return None;
                    }
                    // The timer can run between Allow and the first paint.
                    // The reader can't start until that paint completes.
                    if panel.frame.is_none() {
                        return Some(false);
                    }
                    if !panel.shown(window) {
                        return None;
                    }
                    let live = view.preview_host.as_ref()?.live(window, cx)?;
                    (!panel.one_shot() || live.indicator == Some(&panel.scope))
                        .then(|| view.spelling.as_ref().is_some_and(|s| s.copy_requested()))
                });
                let Ok(Some(copy_requested)) = shown else {
                    break;
                };
                // A stuck call keeps the profile's slot, never the consent
                // or the GPUI window. No second sample queues behind it.
                let (Some(slot), Some(area)) = (slots.acquire(), area) else {
                    break;
                };
                let probe = probe.clone();
                let current = session.clone();
                let cancel = interrupt.clone();
                let limit = Duration::from_millis(500);
                let deadline = clock.now() + limit;
                let timeout = clock.timer(limit);
                let worker_clock = clock.clone();
                let check = cx.background_spawn(async move {
                    let _slot = slot;
                    if current.active()
                        && !probe.editor_visible(area, || {
                            current.active() && worker_clock.now() < deadline
                        })
                    {
                        // Invalidate in-flight reads before waiting on GPUI.
                        cancel();
                    }
                });
                match select(check, timeout).await {
                    Either::Left(_) if clock.now() < deadline => {}
                    _ => break,
                }
                // A check already in flight at click time cannot authorize
                // copying. Require this sample as well as a checked presentation.
                if copy_requested && session.active() {
                    let _ = view.update(cx, |view, cx| {
                        if view
                            .panel
                            .as_ref()
                            .is_some_and(|p| p.scope.session == session)
                            && let Some(controls) = &mut view.spelling
                        {
                            controls.confirm_copy();
                            cx.notify();
                        }
                    });
                }
            }
            interrupt();
        })
    }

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
            mut escape,
            picker,
            inspector,
        } = choice;
        let chooser = cx.new(|cx| VisualChooser::dictation(picker, inspector, window, cx));
        let events = cx.subscribe_in(&chooser, window, move |this, source, event, window, cx| {
            if !this
                .chooser
                .as_ref()
                .is_some_and(|(active, _)| active == source)
            {
                return;
            }
            this.chooser = None;
            cx.notify();
            if let ChooserEvent::Review(selection) = event {
                let host = Editor {
                    state: state.clone(),
                    _escape: escape.take(),
                    _visibility: Self::watch_visibility(selection, window, cx),
                    scope: selection.scope().clone(),
                    requests: selection.picker.requests.clone(),
                    observe: observe.clone(),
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
            }
        });
        self.chooser = Some((chooser, events));
        cx.notify();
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
                state.visual_picker(Purpose::Dictation, cx)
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
