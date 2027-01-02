//! Consent and controls for a single on-screen selection. Native document
//! text reading remains off. Participant readers never enter this path.

mod chooser;
pub use chooser::{ChooserEvent, VisualChooser};
mod dictation;
pub use dictation::DictationSurface;
mod popup;
pub use popup::{DictationPanel, PresentationPanel};
mod picker;
pub use picker::{Area, VisualSelection, WindowList};
mod policy;
pub(crate) use policy::VisualPolicy;
pub use policy::VisualSource;
mod presentation;
pub use presentation::PresentationShare;
mod review;
mod spelling;
mod visibility;

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::{Arc, OnceLock, Weak},
    time::{Duration, Instant},
};

use broscribe_core::config::VisualContextRequests;
use broscribe_ipc::protocol::CaptureInterval;

use broscribe_platform::visual_context::{
    ContextReader, DictationRead, DocumentProbe, Live, Preview, Purpose, Scope, SessionId, Target,
    WindowCandidate,
};
use gpui::{
    App, AppContext as _, Bounds, Context, Entity, FocusHandle, InteractiveElement as _,
    IntoElement, ParentElement as _, Pixels, Render, Role, Styled as _, Subscription, Window,
    WindowId, div,
};

use crate::i18n::{self, Key};
use crate::ui::type_scale::{TextRole, TextRoleExt as _};
use crate::ui::{kit, text_line};

/// Owned only by the recording or dictation controller. Dropping this
/// invalidates worker requests immediately, even before GPUI delivers the
/// release callback that clears the panel and returns keyboard focus.
pub(crate) struct CaptureOwner {
    recording: Option<(Instant, Duration)>,
    lifetime: Arc<()>,
    dictation_read: DictationRead,
    review_until: Arc<OnceLock<Instant>>,
    end: Entity<()>,
    profile: gpui::EntityId,
    interval: CaptureInterval,
}

impl CaptureOwner {
    pub(crate) fn requested_terms(&self) -> bool {
        self.dictation_read.spent()
    }

    // Called only after the user chose review on a presented, one-shot
    // result. A pending acquisition must never cross the listening boundary.
    pub(crate) fn begin_review(&self, deadline: Instant) -> bool {
        self.requested_terms() && self.review_until.set(deadline).is_ok()
    }

    pub(crate) fn reviewing(&self) -> bool {
        self.review_until
            .get()
            .is_some_and(|end| Instant::now() < *end)
    }

    pub(crate) fn new<T: 'static>(
        interval: CaptureInterval,
        elapsed: Option<Duration>,
        cx: &mut Context<T>,
    ) -> Self {
        Self {
            recording: elapsed.map(|at| (Instant::now(), at)),
            lifetime: Arc::new(()),
            dictation_read: DictationRead::default(),
            review_until: Default::default(),
            end: cx.new(|_| ()),
            // Each controller is tied to one app profile. Do not send a
            // data directory or a recording ID to a document adapter.
            profile: cx.entity_id(),
            interval,
        }
    }

    pub(crate) fn handle(&self) -> VisualCapture {
        VisualCapture {
            recording: self.recording,
            lifetime: Arc::downgrade(&self.lifetime),
            dictation_read: self.dictation_read.clone(),
            review_until: self.review_until.clone(),
            end: self.end.downgrade(),
            profile: self.profile.to_string(),
            interval: self.interval.clone(),
            editor: None,
        }
    }
}

/// Only AppState can bind the controller to checked preferences.
pub(crate) struct VisualCapture {
    pub(crate) recording: Option<(Instant, Duration)>,
    lifetime: Weak<()>,
    dictation_read: DictationRead,
    review_until: Arc<OnceLock<Instant>>,
    end: gpui::WeakEntity<()>,
    profile: String,
    interval: CaptureInterval,
    editor: Option<picker::Editor>,
}

impl VisualCapture {
    fn purpose(&self) -> Purpose {
        match self.interval {
            CaptureInterval::Meeting(_) => Purpose::Meeting,
            CaptureInterval::Dictation(_) => Purpose::Dictation,
        }
    }

    pub(crate) fn active(&self) -> bool {
        self.lifetime.strong_count() != 0
    }
}

/// Keep this handle through native selection. A delayed picker result may
/// not move to a new capture or use different preferences.
pub struct VisualPicker {
    // Bound by the synthetic recording host only. Never pass a journal
    // identity to a document inspector or infer it from the active window.
    save: Option<review::Destination>,
    session: SessionId,
    interrupt: Arc<dyn Fn() + Send + Sync>,
    ends: [gpui::WeakEntity<()>; 2],
    lease: Rc<Subscription>,
    probes: picker::Probes,
    profile: String,
    purpose: Purpose,
    editor: Option<picker::Editor>,
    shared_window: Option<WindowCandidate>,
    requests: VisualContextRequests,
}

impl VisualPicker {
    fn new(
        capture: VisualCapture,
        binding: policy::Binding,
        shared_window: Option<WindowCandidate>,
        requests: VisualContextRequests,
        current: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Self {
        let purpose = capture.purpose();
        let interrupt = binding.expire.clone();
        let session = SessionId::new(
            capture.lifetime,
            capture.dictation_read,
            capture.recording,
            binding.token,
            move || {
                if current() {
                    return true;
                }
                // A later restore must never revive this choice, even if the
                // watcher coalesces the edit or never delivers a notification.
                (binding.expire)();
                false
            },
        );
        Self {
            save: None,
            session,
            interrupt,
            ends: [capture.end, binding.end],
            lease: binding.lease,
            probes: binding.probes,
            profile: capture.profile,
            purpose,
            editor: capture.editor,
            shared_window,
            requests,
        }
    }

    pub fn active(&self) -> bool {
        self.session.active()
    }

    fn scope(&self, target: Target, allow_local_ocr: bool) -> Scope {
        Scope {
            session: self.session.clone(),
            profile: self.profile.clone(),
            purpose: self.purpose,
            target,
            allow_local_ocr,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Asking,
    Allowed,
    Paused,
}

// A double tap on Review can finish over the new Allow button. On macOS,
// pressing Control mid-click can also change the button and reset the count
// on release. Check both events before accepting a new permission.
fn single_activation(event: &gpui::ClickEvent) -> bool {
    event.standard_click()
        && event.click_count() == 1
        && !matches!(event, gpui::ClickEvent::Mouse(click) if click.down.click_count != 1)
}

fn purpose_label(purpose: Purpose, cx: &App) -> &'static str {
    i18n::t(
        match purpose {
            Purpose::Dictation => Key::VisualDictation,
            Purpose::Meeting => Key::VisualMeeting,
        },
        cx,
    )
}

/// Evidence for one draw, including GPUI layers in the same native window.
/// A normal hitbox observes the stack without blocking the controls below it.
#[derive(Default)]
struct PanelFrame {
    selection: bool,
    single_button: bool,
    keyboard_option: bool,
    proposal: bool,
    controls: RefCell<Vec<gpui::Hitbox>>,
    clipped: Cell<bool>,
    painted: Cell<bool>,
}

impl PanelFrame {
    fn check(&self, bounds: Bounds<Pixels>, window: &Window) {
        // Compare edges directly. Reconstructing widths from the intersection
        // loses precision at fractional scales.
        let visible = window
            .fully_visible_bounds()
            .intersect(&window.content_mask().bounds);
        let fits = !bounds.is_empty()
            && bounds.left() >= visible.left()
            && bounds.right() <= visible.right()
            && bounds.top() >= visible.top()
            && bounds.bottom() <= visible.bottom();
        if !fits {
            self.clipped.set(true);
        }
    }

    fn observe(&self, bounds: Vec<Bounds<Pixels>>, window: &mut Window) {
        for b in bounds {
            self.check(b, window);
            self.controls
                .borrow_mut()
                .push(window.insert_hitbox(b, gpui::HitboxBehavior::Normal));
        }
    }

    fn shown(&self, window: &Window, actions: usize) -> bool {
        let controls = self.controls.borrow();
        self.painted.get()
            && !self.clipped.get()
            // Status, purpose, source, method, buttons and any proposed edit.
            && controls.len() == 4 + actions + usize::from(self.proposal) + usize::from(self.keyboard_option) + usize::from(self.selection)
            && controls.iter().all(|hit| hit.is_hovered_at(hit.bounds.center(), window))
    }
}

struct Panel {
    scope: Scope,
    requests: Arc<VisualContextRequests>,
    probe: Arc<DocumentProbe>,
    phase: Phase,
    // An opt-in during consent, effective only after the native handoff.
    slide_keyboard: bool,
    handoff: Option<gpui::Task<()>>,
    // Each presentation gets its own focus handle and element namespace.
    // Replacing a request with an identical one invalidates old button events.
    root: FocusHandle,
    safe: FocusHandle,
    action: FocusHandle,
    opener: Option<gpui::WeakFocusHandle>,
    frame: Option<Rc<PanelFrame>>,
}

impl Panel {
    fn may_offer(&self, live: Live<'_>) -> bool {
        self.requests.as_ref() == live.requests && live.may_offer(&self.scope)
    }

    fn one_shot(&self) -> bool {
        self.phase == Phase::Allowed && self.scope.purpose == Purpose::Dictation
    }

    fn returned_keyboard(&self) -> bool {
        self.slide_keyboard && self.phase != Phase::Asking
    }

    fn awaiting_handoff(&self) -> bool {
        self.handoff.is_some()
    }

    fn visible(&self, window: &Window) -> bool {
        (window.is_window_active() || self.returned_keyboard()) && window.is_visible()
    }

    fn shown(&self, window: &Window) -> bool {
        self.visible(window)
            && self.frame.as_ref().is_some_and(|frame| {
                frame.shown(window, if frame.single_button { 1 } else { 2 })
                    && (frame.single_button || self.action.is_rendered(window))
            })
            && self.safe.is_rendered(window)
    }

    fn restore(&self, window: &mut Window, cx: &mut App) {
        if (self.safe.is_focused(window) || self.root.contains_focused(window, cx))
            && let Some(opener) = self
                .opener
                .as_ref()
                .and_then(gpui::WeakFocusHandle::upgrade)
            && opener.is_rendered(window)
        {
            opener.focus(window, cx);
        }
    }
}

/// Supply fresh evidence for the original editor or shared presentation.
/// A meeting host must also verify that sharing is still active.
/// Verify visibility and the indicator independently. Return None on
/// uncertainty and revoke synchronously on loss, even between frames.
pub trait PreviewHost {
    fn live(&self, window: &Window, cx: &App) -> Option<Live<'_>>;
}

pub use PreviewHost as DictationHost;

/// The same watch spans consent, the preview and a possible pause. Dropping
/// the host cancels it, including when a reader reports an inactive preview.
struct MonitoredPreview {
    host: Rc<dyn PreviewHost>,
    review: Option<review::Review>,
    slides: Option<Rc<dyn broscribe_platform::DocumentPanelProbe>>,
    _visibility: gpui::Task<()>,
}

/// Keep one reader across requests. The host must revoke synchronously on
/// unmount, session, focus, permission, document or policy changes, even if
/// the original target returns before the next poll.
pub struct VisualSession {
    // Returned to the panel owner on release, so a stalled native call
    // cannot cause a second worker to start when the user tries again.
    reader: Option<ContextReader>,
    opening: Option<popup::Opening>,
    owner: WindowId,
    chooser: Option<(Entity<VisualChooser>, Subscription)>,
    panel: Option<Panel>,
    ends: Option<([Subscription; 2], Rc<Subscription>)>,
    started: bool,
    preview: Option<MonitoredPreview>,
    spelling: Option<spelling::Controls>,
    redraw: Option<gpui::Task<()>>,
    _activation: Subscription,
    _visibility: Subscription,
    _closed: Subscription,
}

impl VisualSession {
    pub fn new(mut reader: ContextReader, window: &mut Window, cx: &mut Context<Self>) -> Self {
        // A transferred worker must never bring a grant with it.
        reader.revoke();
        let owner = window.window_handle().window_id();
        let weak = cx.weak_entity();
        Self {
            reader: Some(reader),
            opening: None,
            owner,
            chooser: None,
            panel: None,
            ends: None,
            started: false,
            preview: None,
            spelling: None,
            redraw: None,
            _activation: cx.observe_window_activation(window, |this, window, cx| {
                if this.panel.as_ref().is_some_and(Panel::awaiting_handoff) {
                    return;
                }
                if !window.is_window_active() {
                    // A slide viewer may own the keyboard only after a
                    // deliberate handoff. Keep checking both windows.
                    if !this.panel.as_ref().is_some_and(Panel::returned_keyboard)
                        || this
                            .preview
                            .as_ref()
                            .and_then(|p| p.host.live(window, cx))
                            .is_none()
                    {
                        this.revoke(window, cx);
                    }
                } else {
                    if let Some(panel) = &mut this.panel
                        && panel.returned_keyboard()
                    {
                        panel.slide_keyboard = false;
                    }
                    this.present_when_ready(window, cx);
                }
            }),
            _visibility: cx.observe_window_visibility(window, |this, visibility, window, cx| {
                if this.panel.as_ref().is_some_and(Panel::awaiting_handoff) {
                    return;
                }
                if !visibility.is_visible() {
                    this.revoke(window, cx);
                } else {
                    this.present_when_ready(window, cx);
                }
            }),
            _closed: cx.on_window_closed(move |cx, id| {
                if id == owner {
                    let _ = weak.update(cx, |this, cx| this.clear(cx));
                }
            }),
        }
    }

    fn mount_chooser(
        &mut self,
        chooser: Entity<VisualChooser>,
        review: impl FnOnce(&mut Self, &VisualSelection, &mut Window, &mut Context<Self>) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut review = Some(review);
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
            if let ChooserEvent::Review(selection) = event
                && let Some(review) = review.take()
            {
                review(this, selection, window, cx);
            }
        });
        self.chooser = Some((chooser, events));
        cx.notify();
    }

    /// Let the consent panel present a single dictation preview. It owns
    /// polling for this choice. No text is kept in the view between draws.
    pub fn offer_dictation(
        &mut self,
        selection: &VisualSelection,
        host: Rc<dyn DictationHost>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.offer_with_host(selection, Purpose::Dictation, host, window, cx)
    }

    fn offer_with_host(
        &mut self,
        selection: &VisualSelection,
        purpose: Purpose,
        host: Rc<dyn PreviewHost>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(live) = (selection.scope().purpose == purpose)
            .then(|| host.live(window, cx))
            .flatten()
        else {
            self.revoke(window, cx);
            return false;
        };
        if !self.offer(selection, live, window, cx) {
            return false;
        }
        self.preview = Some(MonitoredPreview {
            host,
            review: selection
                .picker
                .save
                .clone()
                .filter(|_| purpose == Purpose::Meeting)
                .map(review::Review::new),
            slides: None,
            _visibility: Self::watch_visibility(selection, window, cx),
        });
        true
    }

    /// The selection comes from the user's picker. Never start a read here.
    pub fn offer(
        &mut self,
        selection: &VisualSelection,
        live: Live<'_>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let picker = &selection.picker;
        let selected = selection.scope();
        self.revoke(window, cx);
        if window.window_handle().window_id() != self.owner
            || !window.is_window_active()
            || !window.is_visible()
            || picker.session != selected.session
            || &picker.requests != live.requests
            || picker.profile != selected.profile
            || picker.purpose != selected.purpose
            || !selected.can_start()
            || !live.may_offer(selected)
        {
            return false;
        }
        let [Some(capture), Some(policy)] = picker.ends.each_ref().map(gpui::WeakEntity::upgrade)
        else {
            return false;
        };
        self.ends = Some((
            [capture, policy].map(|end| {
                let session = picker.session.clone();
                cx.observe_release_in(&end, window, move |this, _, window, cx| {
                    if this
                        .panel
                        .as_ref()
                        .is_some_and(|p| p.scope.session == session)
                    {
                        this.revoke(window, cx);
                    }
                })
            }),
            picker.lease.clone(),
        ));
        self.show(
            selected.clone(),
            Arc::new(picker.requests.clone()),
            selection.probe.clone(),
            Phase::Asking,
            window,
            cx,
        );
        true
    }

    fn show(
        &mut self,
        scope: Scope,
        requests: Arc<VisualContextRequests>,
        probe: Arc<DocumentProbe>,
        phase: Phase,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let opener = match self.panel.take() {
            Some(panel) => panel.opener,
            None => window.focused(cx).map(|handle| handle.downgrade()),
        };
        let safe = cx.focus_handle().tab_stop(true);
        safe.focus(window, cx);
        self.panel = Some(Panel {
            scope,
            requests,
            probe,
            phase,
            slide_keyboard: false,
            handoff: None,
            root: cx.focus_handle(),
            safe,
            action: cx.focus_handle().tab_stop(true),
            opener,
            frame: None,
        });
        cx.notify();
    }

    pub fn revoke(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((chooser, _)) = self.chooser.take() {
            chooser.update(cx, |chooser, cx| chooser.cancel(window, cx));
            cx.notify();
        }
        if let Some(panel) = &self.panel
            && window.window_handle().window_id() == self.owner
        {
            panel.restore(window, cx);
        }
        self.clear(cx);
    }

    fn clear(&mut self, cx: &mut Context<Self>) {
        if self.opening.take().is_some() {
            cx.notify();
        }
        self.chooser = None;
        if let Some(reader) = self.reader.as_mut() {
            reader.revoke();
        }
        self.preview = None;
        self.spelling = None;
        self.redraw = None;
        self.ends = None;
        self.started = false;
        if self.panel.take().is_some() {
            cx.notify();
        }
    }

    fn dismiss(&mut self, presented: &FocusHandle, window: &mut Window, cx: &mut Context<Self>) {
        let Some(panel) = self.panel.as_ref().filter(|p| &p.safe == presented) else {
            return;
        };
        if let Some(controls) = &self.spelling
            && let Some(controller) = controls.controller.upgrade()
        {
            controller.update(cx, |ctl, _| ctl.withdraw_spelling(&panel.scope.session));
        }
        self.revoke(window, cx);
    }

    fn advance(&mut self, presented: &FocusHandle, window: &mut Window, cx: &mut Context<Self>) {
        let Some(panel) = &self.panel else { return };
        if &panel.safe != presented {
            return;
        }
        if !panel.scope.session.active()
            || panel.one_shot()
            || !panel.scope.can_start()
            || window.window_handle().window_id() != self.owner
            || !panel.shown(window)
        {
            self.revoke(window, cx);
            return;
        }
        // The share or permission can disappear while someone considers
        // the prompt. Don't announce access before checking it again.
        // Pausing always drops the grant without waiting on the host.
        if panel.phase != Phase::Allowed
            && let Some(preview) = &self.preview
            && !preview
                .host
                .live(window, cx)
                .is_some_and(|live| panel.may_offer(live))
        {
            self.revoke(window, cx);
            return;
        }
        let next = match panel.phase {
            Phase::Asking => Phase::Allowed,
            Phase::Allowed => Phase::Paused,
            Phase::Paused => Phase::Asking,
        };
        if let Some(reader) = self.reader.as_mut() {
            reader.revoke();
        }
        self.started = false;
        self.redraw = None;
        if let Some(review) = self.preview.as_mut().and_then(|p| p.review.as_mut()) {
            review.clear();
        }
        let slide_keyboard = panel.slide_keyboard && next != Phase::Asking;
        let move_keyboard = panel.slide_keyboard && next != Phase::Paused;
        if move_keyboard
            && !self
                .preview
                .as_ref()
                .and_then(|preview| preview.slides.as_ref())
                .is_some_and(|slides| slides.set_slide_keyboard(slide_keyboard))
        {
            self.revoke(window, cx);
            return;
        }
        self.show(
            panel.scope.clone(),
            panel.requests.clone(),
            panel.probe.clone(),
            next,
            window,
            cx,
        );
        if let Some(panel) = &mut self.panel {
            panel.slide_keyboard = slide_keyboard;
            if move_keyboard {
                panel.wait_for_keyboard(window, cx);
            }
        }
    }

    /// Call on the owner loop with newly sampled evidence. Before first paint
    /// no read is possible. Losing an already presented indicator ends access.
    /// The host must independently verify accessibility and lack of occlusion.
    /// Each ready result is for this update only. Clear any prior display
    /// while the reader checks a queued or previously shown result.
    pub fn poll(
        &mut self,
        live: Live<'_>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Preview<'_> {
        let Some(panel) = &self.panel else {
            return Preview::Inactive;
        };
        if window.window_handle().window_id() != self.owner
            || !panel.visible(window)
            || !panel.may_offer(live)
            || (panel.frame.is_some() && !panel.shown(window))
        {
            self.revoke(window, cx);
            return Preview::Inactive;
        }
        if panel.frame.is_none() || panel.phase != Phase::Allowed {
            return Preview::Inactive;
        }
        let Some(reader) = self.reader.as_mut() else {
            return Preview::Inactive;
        };
        if !self.started {
            self.started = reader.start(&panel.scope, live, panel.probe.clone());
        } else if panel.scope.purpose == Purpose::Meeting {
            reader.refresh(live);
        }
        let preview = reader.preview(live);
        if matches!(preview, Preview::Inactive) {
            panel.restore(window, cx);
            self.started = false;
            self.panel = None;
            self.ends = None;
            self.preview = None;
            self.spelling = None;
            self.redraw = None;
            cx.notify();
        }
        preview
    }

    fn wake_on_check(&mut self, cx: &mut Context<Self>) {
        if let Some((ready, remaining)) = self
            .reader
            .as_mut()
            .and_then(ContextReader::take_preview_update)
        {
            let timeout = cx.background_executor().timer(remaining);
            self.redraw = Some(cx.spawn(async move |view, cx| {
                let _ = futures::future::select(ready, timeout).await;
                let _ = view.update(cx, |_, cx| cx.notify());
            }));
        }
    }

    fn dictation_line(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<String> {
        let host = self.preview.as_ref()?.host.clone();
        let panel = self.panel.as_ref().filter(|panel| panel.one_shot())?;
        panel.frame.as_ref()?;
        let Some(live) = host.live(window, cx) else {
            self.revoke(window, cx);
            return None;
        };
        if let Some(controls) = &self.spelling
            && let Some(controller) = controls.controller.upgrade()
            && controller
                .read(cx)
                .spelling_entry(&panel.scope.session)
                .is_some()
        {
            return self.spelling_line(&controller, live, window, cx);
        }
        let line = match self.poll(live, window, cx) {
            Preview::Terms(_, terms) => {
                i18n::fmt(Key::VisualTerms, &[("terms", &terms.join(" · "))], cx)
            }
            Preview::Empty => return Some(i18n::t(Key::VisualNoTerms, cx).to_owned()),
            Preview::Pending => {
                self.wake_on_check(cx);
                return None;
            }
            Preview::Inactive | Preview::Slide(..) => return None,
        };
        if let Some(controls) = &mut self.spelling {
            controls.offer();
        }
        self.redraw = None;
        Some(line)
    }
}

impl Render for VisualSession {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if window.window_handle().window_id() != self.owner {
            return div().into_any_element();
        }
        if let Some(opening) = &self.opening {
            return div()
                .track_focus(&opening.focus)
                .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                    if event.keystroke.key == "escape" && !event.keystroke.modifiers.modified() {
                        this.revoke(window, cx);
                        cx.stop_propagation();
                    }
                }))
                .into_any_element();
        }
        if let Some((chooser, _)) = &self.chooser {
            return chooser.clone().into_any_element();
        }
        if self.panel.as_ref().is_some_and(Panel::awaiting_handoff) {
            return div().into_any_element();
        }
        let terms = self.dictation_line(window, cx);
        let slide = self.presentation(window, cx);
        let Some(panel) = &mut self.panel else {
            return div().into_any_element();
        };
        let scope = &panel.scope;
        let target = &scope.target;
        let area = if let Some(region) = target.region {
            i18n::fmt(
                Key::VisualRegion,
                &[
                    ("x", &region.x.to_string()),
                    ("y", &region.y.to_string()),
                    ("width", &region.width.to_string()),
                    ("height", &region.height.to_string()),
                ],
                cx,
            )
        } else {
            i18n::t(Key::VisualWholeWindow, cx).to_owned()
        };
        let source = i18n::fmt(
            Key::VisualSource,
            &[
                ("app", &target.app_id),
                ("window", &target.window_id.to_string()),
                ("area", &area),
            ],
            cx,
        );
        let method = if scope.allow_local_ocr {
            Key::VisualOcr
        } else {
            Key::VisualAccessibility
        };
        let (status, safe, action) = match panel.phase {
            Phase::Asking => (Key::VisualAsk, Key::CommonCancel, Key::VisualAllow),
            Phase::Allowed => (Key::VisualAllowed, Key::VisualRevoke, Key::VisualPause),
            Phase::Paused => (Key::VisualPaused, Key::CommonClose, Key::VisualReview),
        };
        let stop = panel.safe.clone();
        let cancel = kit::button(
            "visual-stop",
            i18n::t(safe, cx),
            true,
            cx,
            move |this, window, cx| {
                this.dismiss(&stop, window, cx);
            },
        )
        .track_focus(&panel.safe);
        let presented = panel.safe.clone();
        let asking = panel.phase == Phase::Asking;
        let spelling = self.spelling.as_ref().and_then(spelling::Controls::action);
        let change = kit::Button::new(if spelling.is_some() {
            "visual-spelling"
        } else {
            "visual-change"
        })
        .label(i18n::t(spelling.unwrap_or(action), cx))
        .track_focus(&panel.action)
        .on_click(
            cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                if let Some(action) = spelling {
                    if single_activation(event) {
                        this.spelling_action(&presented, action, window, cx);
                    }
                } else if !asking || single_activation(event) {
                    this.advance(&presented, window, cx);
                }
                cx.stop_propagation();
            }),
        );
        let single_button = panel.one_shot() && spelling.is_none();
        let keyboard_option = asking && self.preview.as_ref().is_some_and(|p| p.slides.is_some());
        let proposal = spelling == Some(Key::VisualCopySpelling) && terms.is_some();
        let selectable = self.preview.as_ref().is_some_and(|p| p.review.is_some());
        let frame = Rc::new(PanelFrame {
            selection: selectable && slide.is_some(),
            single_button,
            keyboard_option,
            proposal,
            ..Default::default()
        });
        let first = panel.frame.replace(frame.clone()).is_none();
        let weak = cx.weak_entity();
        let id = panel.safe.clone();
        let drawn = frame.clone();
        // Hold the old focus through the frame swap. Changing pages intentionally
        // replaces the buttons. Keep Escape available without focusing an action
        // that a repeated Space or Enter could activate.
        let prior = window
            .focused(cx)
            .filter(|handle| selectable && panel.root.contains(handle, window));
        // Hit testing during paint sees the previous frame. Recheck after
        // GPUI swaps frames, even if the host never asks for another sample.
        window.defer(cx, move |window, cx| {
            let _ = weak.update(cx, |this, cx| {
                let Some(panel) = this.panel.as_ref().filter(|p| p.safe == id) else {
                    return;
                };
                if prior
                    .is_some_and(|handle| handle.is_focused(window) && !handle.is_rendered(window))
                {
                    panel.root.focus(window, cx);
                }
                if drawn.clipped.get() || !panel.shown(window) {
                    this.revoke(window, cx);
                } else if first && panel.phase == Phase::Allowed && this.preview.is_some() {
                    // Only request the first sample after Revoke has painted.
                    cx.notify();
                }
            });
        });
        let buttons = frame.clone();
        let actions = if single_button {
            div().flex().justify_end().child(cancel)
        } else {
            kit::confirm_actions(cancel, change, cx)
        };
        let lines = frame.clone();
        let keyboard = keyboard_option.then(|| {
            let id = panel.safe.clone();
            kit::Checkbox::new("visual-slide-keyboard")
                .label(i18n::t(Key::VisualSlideKeyboard, cx))
                .checked(panel.slide_keyboard)
                .on_change(cx.listener(move |this, checked, _, cx| {
                    if let Some(panel) = &mut this.panel
                        && panel.safe == id
                    {
                        panel.slide_keyboard = *checked;
                        cx.notify();
                    }
                }))
        });
        let purpose = if selectable {
            i18n::t(Key::VisualSelectionPurpose, cx)
        } else if self
            .spelling
            .as_ref()
            .is_some_and(spelling::Controls::requested)
        {
            i18n::t(Key::VisualSpellingRequested, cx)
        } else {
            purpose_label(scope.purpose, cx)
        };
        let disclosure = div()
            .flex()
            .flex_col()
            .min_w_0()
            .flex_none()
            .gap_2()
            .child(
                text_line("visual-status", Role::Status, i18n::t(status, cx))
                    .min_w_0()
                    .text_role(TextRole::Label),
            )
            .child(
                text_line("visual-purpose", Role::Label, purpose)
                    .min_w_0()
                    .text_role(TextRole::Body),
            )
            .child(
                text_line("visual-source", Role::Label, source)
                    .min_w_0()
                    .text_role(TextRole::Body),
            )
            .child(
                text_line("visual-method", Role::Label, i18n::t(method, cx))
                    .min_w_0()
                    .text_role(TextRole::Body),
            )
            .children(keyboard)
            .on_children_prepainted(move |bounds, window, _| lines.observe(bounds, window));
        let escape_id = panel.safe.clone();
        let cancel_id = panel.safe.clone();
        kit::card(&panel.safe, cx)
            .track_focus(&panel.root)
            .key_context("VisualSession")
            .w_full()
            .min_w_0()
            .flex_none()
            .on_key_down(
                cx.listener(move |this, event: &gpui::KeyDownEvent, window, cx| {
                    if event.keystroke.key == "escape" && !event.keystroke.modifiers.modified() {
                        this.dismiss(&escape_id, window, cx);
                        cx.stop_propagation();
                    }
                }),
            )
            .on_action(
                cx.listener(move |this, _: &gpui::base::actions::Cancel, window, cx| {
                    this.dismiss(&cancel_id, window, cx);
                    cx.stop_propagation();
                }),
            )
            .child(disclosure)
            .child(
                actions.on_children_prepainted(move |bounds, window, _| {
                    buttons.observe(bounds, window)
                }),
            )
            // Keep the revoke control in place while rechecking. A label
            // is accessible without queuing a live announcement of terms.
            .children(terms.map(|line| {
                let label = text_line("visual-terms", Role::Label, line)
                    .min_w_0()
                    .text_role(TextRole::Body);
                if proposal {
                    let diff = frame.clone();
                    div()
                        .child(label)
                        .on_children_prepainted(move |bounds, window, _| {
                            diff.observe(bounds, window)
                        })
                        .into_any_element()
                } else {
                    label.into_any_element()
                }
            }))
            .children(slide.map(|content| {
                if !selectable {
                    return content;
                }
                let selection = frame.clone();
                div()
                    .min_w_0()
                    .flex_none()
                    .child(content)
                    .on_children_prepainted(move |bounds, window, _| {
                        selection.observe(bounds, window)
                    })
            }))
            // The final child is outside the flex flow. A hidden ancestor
            // can still run prepaint but skip the paint pass.
            .child(
                gpui::canvas(
                    move |bounds, window, _| {
                        frame.check(bounds, window);
                        frame
                    },
                    |_, frame, _, _| frame.painted.set(true),
                )
                .absolute()
                .top_0()
                .left_0()
                .size_full(),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests;
