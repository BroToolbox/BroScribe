//! A fresh, nonactivating window per explicit request. Only the single
//! reader worker is reused. No old window surface can appear on reopening.

use super::{ContextReader, DictationSurface, Scope, VisualCapture, VisualSession, dictation};
use crate::state::AppState;
use crate::ui::{assets, theme, windows::close_window_checked};
use broscribe_platform::WindowInspector;
use broscribe_platform_native::NativePlatform;
use gpui::{
    AnyWindowHandle, App, AppContext as _, Bounds, Context, Entity, FocusHandle, Task, WeakEntity,
    Window, WindowBounds, WindowKind, WindowOptions,
    component::{Root, WindowExt as _},
    px, size,
};
use std::{cell::RefCell, rc::Rc, time::Duration};

/// Keep one per profile. No automatic opening on the microphone path.
pub struct DictationPanel {
    state: WeakEntity<AppState>,
    reader: Rc<RefCell<Option<ContextReader>>>,
    inspector: Box<dyn Fn() -> Box<dyn WindowInspector>>,
}

pub(super) struct Opening {
    capture: VisualCapture,
    choice: dictation::Choice,
    pub(super) focus: FocusHandle,
    _timeout: Task<()>,
}

impl DictationPanel {
    /// Keep the native reader across requests, but never reuse the
    /// inspector bound to a previous popup. No chooser opens here.
    pub fn native(state: &Entity<AppState>) -> Option<Self> {
        Some(Self::with_adapters(
            state,
            NativePlatform::dictation_context_reader()?,
            NativePlatform::window_inspector,
        ))
    }

    pub(crate) fn with_adapters(
        state: &Entity<AppState>,
        reader: ContextReader,
        inspector: impl Fn() -> Box<dyn WindowInspector> + 'static,
    ) -> Self {
        Self {
            state: state.downgrade(),
            reader: Rc::new(RefCell::new(Some(reader))),
            inspector: Box::new(inspector),
        }
    }

    /// Call from a user action only. The caller must independently verify
    /// the editor, region and visible indicator as for choose_dictation.
    pub fn open(
        &self,
        observe: impl Fn(&Scope, &Window, &App) -> DictationSurface + 'static,
        cx: &mut App,
    ) -> Option<AnyWindowHandle> {
        let state = self.state.upgrade()?;
        let mut available = self.reader.try_borrow_mut().ok()?;
        available.as_ref()?;
        let app = state.read(cx);
        if !dictation::permitted(app, cx) {
            state.update(cx, |state, _| state.visual_policy.revoke());
            return None;
        }
        let controller = app.dictation()?.read(cx);
        let capture = controller.session()?.visual_capture()?;
        let end = capture.end.upgrade()?;
        let (pid, editor_window) = capture.editor_window()?;
        let overlay = controller.overlay().clone();
        let choice = dictation::Choice::pin(&state, (self.inspector)(), observe, cx);
        let escape = choice.escape.clone()?;
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                None,
                size(px(540.), px(500.)),
                cx,
            ))),
            kind: WindowKind::PopUp,
            show: false,
            focus: false,
            is_resizable: false,
            is_minimizable: false,
            titlebar: None,
            ..assets::window_options(cx)
        };
        let slot = self.reader.clone();
        let handle = cx
            .open_window_sync(options, |window, cx| {
                theme::follow_appearance(window, cx);
                let view = cx.new(|cx| {
                    let reader = available.take().expect("checked before opening");
                    drop(available);
                    let mut view = VisualSession::new(reader, window, cx);
                    let stopped = cx.observe_release_in(&end, window, |view, _, window, cx| {
                        view.revoke(window, cx);
                    });
                    cx.on_release(move |view, _| {
                        drop(stopped);
                        if let Some(reader) = &mut view.reader {
                            reader.revoke();
                        }
                        *slot.borrow_mut() = view.reader.take();
                    })
                    .detach();
                    view.await_focus(capture, choice, window, cx);
                    view
                });
                // The same Escape owner moves from startup to chooser to
                // consent and preview. Its release also covers revocation
                // during a draw, when GPUI can suppress view notifications.
                cx.observe_release_in(&escape, window, |_, window, cx| {
                    let dialog =
                        window.root::<Root>().flatten().is_some() && window.has_active_dialog(cx);
                    close_window_checked(window, cx);
                    if dialog {
                        // The first Close dispatches Cancel to the modal.
                        // Finish closing this spent popup only if it agreed.
                        window.defer(cx, |window, cx| {
                            if !window.has_active_dialog(cx) {
                                close_window_checked(window, cx);
                            }
                        });
                    }
                })
                .detach();
                cx.new(|cx| Root::new(view, window, cx))
            })
            .ok()?;
        let root = handle.entity(cx).ok()?;
        let handle: AnyWindowHandle = handle.into();
        handle
            .update(cx, |_, window, cx| {
                match overlay.present_dictation_preview(&*window, pid, editor_window) {
                    Ok(presence) => {
                        cx.observe_release(&root, move |_, _| drop(presence))
                            .detach();
                        Some(handle)
                    }
                    Err(_) => {
                        close_window_checked(window, cx);
                        None
                    }
                }
            })
            .ok()?
    }
}

impl VisualSession {
    fn await_focus(
        &mut self,
        capture: VisualCapture,
        choice: dictation::Choice,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        let limit = cx.background_executor().timer(Duration::from_secs(2));
        let timeout = cx.spawn_in(window, async move |this, cx| {
            limit.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.opening.is_some() {
                    this.revoke(window, cx);
                }
            });
        });
        self.opening = Some(Opening {
            capture,
            choice,
            focus,
            _timeout: timeout,
        });
    }

    // AppKit can make the panel key before GPUI has received either
    // notification. Never reselect the shortcut at notification time.
    pub(super) fn present_when_ready(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if window.is_window_active()
            && window.is_visible()
            && let Some(opening) = self.opening.take()
        {
            // Require accessibility support, even when no assistive
            // technology is connected yet.
            if window.is_a11y_enabled()
                && opening.capture.active()
                && let Some((pid, _)) = opening.capture.editor_window()
                && let Some(choice) = opening.choice.bind_panel(window, pid)
            {
                self.mount_dictation(choice, window, cx);
            } else {
                cx.notify();
            }
        }
    }
}
