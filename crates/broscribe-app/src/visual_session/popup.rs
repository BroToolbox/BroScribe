//! A fresh, nonactivating window per explicit request. Only the single
//! reader worker is reused. No old window surface can appear on reopening.

use super::{
    ContextReader, PresentationShare, VisualCapture, VisualSession, VisualSource, dictation,
    presentation,
};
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
pub struct DictationPanel(Popup);

/// One test-host worker per profile. No production share source is installed.
pub struct PresentationPanel(Popup);

struct Popup {
    state: WeakEntity<AppState>,
    reader: Rc<RefCell<Option<ContextReader>>>,
    inspector: Box<dyn Fn() -> Box<dyn WindowInspector>>,
}

enum Choice {
    Dictation(dictation::Choice),
    Presentation(presentation::Choice),
}

pub(super) struct Opening {
    capture: VisualCapture,
    choice: Choice,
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
        Self(Popup {
            state: state.downgrade(),
            reader: Rc::new(RefCell::new(Some(reader))),
            inspector: Box::new(inspector),
        })
    }

    /// Call from a user action only. Bind the shortcut, editor and panel
    /// inside the host, without relying on a caller's visibility claim.
    pub fn open(&self, cx: &mut App) -> Option<AnyWindowHandle> {
        self.0.open(VisualSource::Dictation, cx)
    }
}

impl PresentationPanel {
    pub fn native(state: &Entity<AppState>) -> Option<Self> {
        Some(Self(Popup {
            state: state.downgrade(),
            reader: Rc::new(RefCell::new(Some(
                NativePlatform::presentation_context_reader()?,
            ))),
            inspector: Box::new(NativePlatform::window_inspector),
        }))
    }

    /// Only on user request. The source must retain the uninterrupted share
    /// and drop it immediately on stop, switch or loss of sharing evidence.
    pub fn open(&self, share: &mut PresentationShare, cx: &mut App) -> Option<AnyWindowHandle> {
        self.0.open(VisualSource::Presentation(share), cx)
    }
}

impl Popup {
    fn open(&self, source: VisualSource<'_>, cx: &mut App) -> Option<AnyWindowHandle> {
        let state = self.state.upgrade()?;
        let mut available = self.reader.try_borrow_mut().ok()?;
        available.as_ref()?;
        let app = state.read(cx);
        // Pin both the source and the capture before waiting for a window.
        let (capture, (pid, document), overlay, choice, close) = match source {
            VisualSource::Dictation => {
                if !dictation::permitted(app, cx) {
                    state.update(cx, |state, _| state.visual_policy.revoke());
                    return None;
                }
                let controller = app.dictation()?.read(cx);
                let capture = controller.session()?.visual_capture()?;
                let target = capture.editor_window()?;
                let overlay = controller.overlay().clone();
                let choice = dictation::Choice::pin(&state, (self.inspector)(), cx);
                let escape = choice.escape.clone()?;
                (capture, target, overlay, Choice::Dictation(choice), escape)
            }
            VisualSource::Presentation(share) => {
                let capture = app.daemon()?.read(cx).visual_capture()?;
                let choice = presentation::Choice::pin(
                    &state,
                    share,
                    (self.inspector)(),
                    NativePlatform::app_ui_reader(),
                    cx,
                )?;
                let close = choice.close.clone();
                let target = (choice.shared.pid, choice.shared.window_id);
                (
                    capture,
                    target,
                    NativePlatform::recording_overlay(),
                    Choice::Presentation(choice),
                    close,
                )
            }
        };
        let end = capture.end.upgrade()?;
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
                // The same lifetime moves from startup to chooser to
                // consent and preview. Its release also covers revocation
                // during a draw, when GPUI can suppress view notifications.
                cx.observe_release_in(&close, window, |_, window, cx| {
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
                match overlay.present_document_preview(&*window, pid, document) {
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
        choice: Choice,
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
    // notification. Never reselect the source at notification time.
    pub(super) fn present_when_ready(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if window.is_window_active()
            && window.is_visible()
            && let Some(opening) = self.opening.take()
        {
            // Require accessibility support, even when no assistive
            // technology is connected yet.
            if window.is_a11y_enabled() && opening.capture.active() {
                match opening.choice {
                    Choice::Dictation(mut choice) => {
                        if let Some(observe) = choice.bind_panel(window, opening.capture) {
                            return self.mount_dictation(choice, observe, window, cx);
                        }
                    }
                    Choice::Presentation(choice) => return choice.mount(self, window, cx),
                }
            }
            cx.notify();
        }
    }
}
