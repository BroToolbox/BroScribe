//! A single transient slide below the consent controls. No production
//! meeting host supplies sharing evidence or a document reader yet.

use super::*;
use crate::state::AppState;
use crate::ui::format::format_clock_seconds;
use broscribe_platform::WindowInspector;
use broscribe_platform::visual_context::{Method, Slide, WindowCandidate};
use gpui::Div;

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

impl VisualSession {
    /// Start from an explicit user action. The host must independently
    /// check the selected document, crop, sharing and indicator at display.
    pub fn choose_presentation(
        &mut self,
        state: &Entity<AppState>,
        share: &mut PresentationShare,
        inspector: Box<dyn WindowInspector>,
        host: impl FnOnce(&Scope) -> Rc<dyn PreviewHost> + 'static,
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
        let picker = state.update(cx, |state, cx| {
            state.visual_picker(VisualSource::Presentation(share), cx)
        });
        let chooser =
            cx.new(|cx| VisualChooser::loading(Purpose::Meeting, picker, inspector, window, cx));
        self.mount_chooser(
            chooser,
            move |this, selection, window, cx| {
                this.offer_meeting(selection, host(selection.scope()), window, cx);
            },
            window,
            cx,
        );
    }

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
        let preview = match self.poll(live, window, cx) {
            Preview::Slide(method, slide) => slide_lines(method, slide, cx),
            Preview::Empty => div().min_w_0().flex_none().child(
                text_line(
                    "slide-empty",
                    Role::Label,
                    i18n::t(Key::VisualSlideEmpty, cx),
                )
                .min_w_0()
                .text_role(TextRole::Body),
            ),
            Preview::Pending => {
                self.wake_on_check(cx);
                return None;
            }
            Preview::Inactive | Preview::Terms(..) => return None,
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
    let method = match method {
        Method::Accessibility => Key::VisualSlideAccessibility,
        Method::LocalOcr => Key::VisualSlideOcr,
    };
    let mut time = format_clock_seconds(slide.first_seen.as_secs());
    if slide.last_seen.as_secs() != slide.first_seen.as_secs() {
        time.push('–');
        time.push_str(&format_clock_seconds(slide.last_seen.as_secs()));
    }
    let heading = i18n::fmt(method, &[("time", &time)], cx);
    // Keep attribution and uncertainty visible. Excerpts may ellipsize,
    // but their complete bounded text is available as non-live labels.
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
