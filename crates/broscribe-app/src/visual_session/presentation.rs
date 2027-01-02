//! A single transient slide below the consent controls. Only test hosts
//! supply window sharing events so far.

use super::*;
use crate::state::AppState;
use crate::ui::format::format_clock_seconds;
use broscribe_platform::visual_context::{Method, Slide, WindowCandidate};
use broscribe_platform::{AppUiReader, DocumentPanelProbe, WindowInspector};
use gpui::{Div, Task, WeakEntity};

/// Owned by the source of sharing events, never by the chooser or panel.
/// One uninterrupted share of a single whole window. The user can restrict
/// reading further to a crop. A display, partial share or uncertain source
/// cannot establish this lifetime.
pub struct PresentationShare {
    window: WindowCandidate,
    interrupt: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl PresentationShare {
    /// Create only for an independently confirmed share. Drop immediately
    /// on a stop, switch, window reuse or loss of the event source, even
    /// between draws. A later share requires a new owner and user action.
    pub fn new(window: WindowCandidate) -> Self {
        Self {
            window,
            interrupt: None,
        }
    }

    pub(super) fn bind(&mut self, interrupt: Arc<dyn Fn() + Send + Sync>) -> WindowCandidate {
        if let Some(previous) = self.interrupt.replace(interrupt) {
            previous();
        }
        self.window.clone()
    }
}

impl Drop for PresentationShare {
    fn drop(&mut self) {
        if let Some(interrupt) = self.interrupt.take() {
            interrupt();
        }
    }
}

pub(super) struct Choice {
    state: WeakEntity<AppState>,
    pub(super) shared: WindowCandidate,
    pub(super) close: Entity<()>,
    picker: Task<Option<VisualPicker>>,
    inspector: Box<dyn WindowInspector>,
    access: Box<dyn AppUiReader>,
}

impl Choice {
    pub(super) fn pin(
        state: &Entity<AppState>,
        share: &mut PresentationShare,
        inspector: Box<dyn WindowInspector>,
        access: Box<dyn AppUiReader>,
        cx: &mut App,
    ) -> Option<Self> {
        let app = state.read(cx);
        let requests = &app.config().visual_context;
        if !app.data_dir_watched()
            || app.settings_library_mismatch().is_some()
            || !requests.meetings
            || requests
                .excluded_apps
                .contains(&broscribe_core::config::VisualAppId::parse(&share.window.app_id).ok()?)
            || !access.is_trusted()
        {
            return None;
        }
        let shared = share.window.clone();
        let picker = state.update(cx, |state, cx| {
            state.visual_picker(VisualSource::Presentation(share), cx)
        });
        Some(Self {
            state: state.downgrade(),
            shared,
            close: cx.new(|_| ()),
            picker,
            inspector,
            access,
        })
    }

    pub(super) fn mount(
        mut self,
        view: &mut VisualSession,
        window: &mut Window,
        cx: &mut Context<VisualSession>,
    ) {
        // The same inspector checks both the panel and the slide on the
        // window stack before authorizing any selection or reading text.
        let Some(panel) = self.inspector.bind_document_panel(window, self.shared.pid) else {
            return;
        };
        let chooser = cx.new(|cx| {
            VisualChooser::loading(Purpose::Meeting, self.picker, self.inspector, window, cx)
                .accessibility_only()
        });
        view.mount_chooser(
            chooser,
            move |view, selection, window, cx| {
                let scope = selection.scope();
                if scope.allow_local_ocr
                    || scope.target.pid != self.shared.pid
                    || scope.target.window_id != self.shared.window_id
                    || scope.target.app_id != self.shared.app_id
                {
                    return;
                }
                let panel: Rc<dyn DocumentPanelProbe> = panel.into();
                let host = SharedWindow {
                    state: self.state,
                    _close: self.close,
                    scope: scope.clone(),
                    requests: selection.picker.requests.clone(),
                    panel: panel.clone(),
                    access: self.access,
                };
                if view.offer_meeting(selection, Rc::new(host), window, cx)
                    && let Some(preview) = &mut view.preview
                {
                    preview.slides = Some(panel);
                }
            },
            window,
            cx,
        );
    }
}

struct SharedWindow {
    state: WeakEntity<AppState>,
    _close: Entity<()>,
    scope: Scope,
    requests: VisualContextRequests,
    panel: Rc<dyn DocumentPanelProbe>,
    access: Box<dyn AppUiReader>,
}

impl PreviewHost for SharedWindow {
    fn live(&self, window: &Window, cx: &App) -> Option<Live<'_>> {
        let state = self.state.upgrade()?;
        let app = state.read(cx);
        // The session depends on both the original recording and the
        // source-owned share. Neither is kept alive by this popup.
        if !self.scope.session.active()
            || !app.data_dir_watched()
            || app.settings_library_mismatch().is_some()
            || self.requests != app.config().visual_context
            || !window.is_visible()
            || !self.access.is_trusted()
            || !self.panel.present()
        {
            return None;
        }
        let shown = self.panel.has_indicator(
            i18n::t(Key::VisualAllowed, cx),
            i18n::t(Key::VisualRevoke, cx),
        );
        Some(Live {
            current: Some(&self.scope),
            indicator: shown.then_some(&self.scope),
            requests: &self.requests,
            accessibility_permission: true,
            local_ocr_permission: false,
            excluded: false,
            paused: false,
        })
    }
}

impl Panel {
    pub(super) fn wait_for_keyboard(&mut self, window: &mut Window, cx: &Context<VisualSession>) {
        // AppKit briefly hides the popup while releasing the key. Allow
        // one visibility interval for both notifications before drawing
        // the indicator. No reader grant exists during this transition.
        let settle = cx.background_executor().timer(Duration::from_millis(200));
        let id = self.safe.clone();
        self.handoff = Some(cx.spawn_in(window, async move |view, cx| {
            settle.await;
            let _ = view.update_in(cx, |view, window, cx| {
                let Some(panel) = view.panel.as_mut().filter(|panel| panel.safe == id) else {
                    return;
                };
                if panel.slide_keyboard == window.is_window_active()
                    || !view
                        .preview
                        .as_ref()
                        .and_then(|p| p.host.live(window, cx))
                        .is_some_and(|live| panel.may_offer(live))
                {
                    view.revoke(window, cx);
                    return;
                }
                panel.handoff = None;
                cx.notify();
            });
        }));
    }
}

impl VisualSession {
    /// The host must revoke immediately on loss of sharing, including
    /// between samples. A refresh timer is not a visibility observation.
    pub fn offer_meeting(
        &mut self,
        selection: &VisualSelection,
        host: Rc<dyn PreviewHost>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.offer_with_host(selection, Purpose::Meeting, host, window, cx)
    }

    pub(super) fn presentation(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let panel = self.panel.as_ref()?;
        if panel.scope.purpose != Purpose::Meeting || panel.phase != Phase::Allowed {
            return None;
        }
        panel.frame.as_ref()?;
        let host = self.preview.as_ref()?.host.clone();
        let Some(live) = host.live(window, cx) else {
            self.revoke(window, cx);
            return None;
        };
        // Take the controls out while poll lends us the current sample.
        // Only a successful presentation may consume a queued action.
        let scope = panel.scope.clone();
        let mut review = self.preview.as_mut()?.review.take();
        let preview = match self.poll(live, window, cx) {
            Preview::Slide(method, slide) => Some(match review.as_mut() {
                Some(r) => r.present(&scope, method, slide, cx),
                None => slide_lines(method, slide, cx),
            }),
            Preview::Empty => {
                if let Some(r) = &mut review {
                    r.clear();
                }
                Some(
                    div().min_w_0().flex_none().child(
                        text_line(
                            "slide-empty",
                            Role::Label,
                            i18n::t(Key::VisualSlideEmpty, cx),
                        )
                        .min_w_0()
                        .text_role(TextRole::Body),
                    ),
                )
            }
            Preview::Pending | Preview::Inactive | Preview::Terms(..) => None,
        };
        self.preview.as_mut()?.review = review;
        let Some(preview) = preview else {
            self.wake_on_check(cx);
            return self.preview.as_ref()?.review.as_ref()?.pending(cx);
        };
        let remaining = self.reader.as_ref()?.meeting_refresh_in()?;
        let next = cx.background_executor().timer(remaining);
        self.redraw = Some(cx.spawn(async move |view, cx| {
            next.await;
            let _ = view.update(cx, |_, cx| cx.notify());
        }));
        Some(preview)
    }
}

fn slide_lines(method: Method, slide: &Slide, cx: &App) -> Div {
    let heading = slide_heading(method, slide.first_seen, slide.last_seen, cx);
    let cues = &slide.cues;
    let mut lines = div().flex().flex_col().min_w_0().flex_none().child(
        text_line("slide-source", Role::Label, heading)
            .min_w_0()
            .text_role(TextRole::Label),
    );
    for (id, key, values) in [
        ("slide-title", Key::VisualSlideTitle, cues.title.as_slice()),
        (
            "slide-tickets",
            Key::VisualSlideTickets,
            cues.tickets.as_slice(),
        ),
        ("slide-rows", Key::VisualSlideRows, cues.rows.as_slice()),
        ("slide-code", Key::VisualSlideCode, cues.code.as_slice()),
    ] {
        if !values.is_empty() {
            let line = i18n::fmt(key, &[("text", &values.join(" · "))], cx);
            lines = lines.child(
                text_line(id, Role::Label, line)
                    .min_w_0()
                    .truncate()
                    .text_role(TextRole::Body),
            );
        }
    }
    lines
}

pub(super) fn slide_heading(method: Method, first: Duration, last: Duration, cx: &App) -> String {
    let method = match method {
        Method::Accessibility => Key::VisualSlideAccessibility,
        Method::LocalOcr => Key::VisualSlideOcr,
    };
    let mut time = format_clock_seconds(first.as_secs());
    if last.as_secs() != first.as_secs() {
        time.push('–');
        time.push_str(&format_clock_seconds(last.as_secs()));
    }
    i18n::fmt(method, &[("time", &time)], cx)
}
