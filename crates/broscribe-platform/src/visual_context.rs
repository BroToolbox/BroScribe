//! Ephemeral, local-only document text. Participant tiles have a different
//! purpose, admission policy and cache. Nothing here accepts tile settings.

use crate::{AxRect, WindowInspector};
use broscribe_core::config::{VisualAppId, VisualContextRequests};
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak, mpsc};
use std::time::{Duration, Instant};

mod slide;
mod spelling;
mod terms;
pub use slide::{Slide, SlideCues};
pub use spelling::{DictationSample, SpellingChange, SpellingPreview};

const MAX_AGE: Duration = Duration::from_secs(3);
const MIN_INTERVAL: Duration = Duration::from_secs(2);
// Bound the age of all delivery checks, including time inside a stalled
// inspector and time waiting for the host to consume the result.
const MAX_HANDOFF: Duration = Duration::from_millis(250);
pub const MAX_TEXT_BYTES: usize = 16 * 1024;

/// Send once the native event source is listening. Dropping this sender
/// without sending declines the request.
pub type DesktopReady = futures::channel::oneshot::Sender<()>;

/// Cancellation hints only. Receiving no notification never proves the
/// desktop is unlocked, the target visible or the session still current.
pub trait DesktopInterruptions {
    /// Subscribe on the UI loop. The callback can run on any thread,
    /// including during registration or after removal. Signal readiness
    /// only after setup succeeds and interrupt if the source is lost.
    fn subscribe(
        &self,
        interrupt: Arc<dyn Fn() + Send + Sync>,
        ready: DesktopReady,
    ) -> Option<Box<dyn DesktopSubscription>>;
}

/// Drop on the UI loop to stop observing the desktop.
pub trait DesktopSubscription {}

/// Only for the user-initiated exclusion picker. This list cannot establish
/// the identity of a document or grant permission to read one.
pub fn open_app_ids(
    inspector: &dyn crate::WindowInspector,
) -> crate::Result<BTreeSet<VisualAppId>> {
    Ok(inspector
        .window_app_ids()?
        .into_iter()
        .filter_map(|id| id.try_into().ok())
        .collect())
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    Dictation,
    Meeting,
}

/// A window to show in a picker. Never sufficient evidence for reading.
/// Neither native window numbers nor process IDs identify an incarnation.
#[derive(Clone, PartialEq, Eq)]
pub struct WindowCandidate {
    pub app_id: String,
    pub pid: u32,
    pub window_id: u64,
}

impl WindowCandidate {
    fn matches(&self, target: &Target) -> bool {
        self.app_id == target.app_id && self.pid == target.pid && self.window_id == target.window_id
    }
}

/// The metadata source for one chosen row. Keep this exact instance from
/// selection through the last refresh. A new source could mistake a reused
/// window number or tab for the document that the user approved.
pub struct DocumentProbe {
    row: WindowCandidate,
    windows: Arc<dyn WindowInspector>,
    inspect: Mutex<InspectDocument>,
    watch_document: WatchDocument,
}

/// One selected row, reused on background workers through the last read.
/// Check the supplied lifetime and deadline between native calls.
pub type InspectDocument =
    Box<dyn FnMut(&WindowCandidate, &dyn Fn() -> bool) -> Option<Target> + Send>;

pub type AttachDocumentFocus = Box<dyn FnOnce() -> Option<Box<dyn DesktopSubscription>> + Send>;

/// Worker-only veto for either purpose. Compare fresh metadata against the first
/// inspection, even while the reader owns the mutable inspector. Never
/// acquire text or establish a new identity from a timer.
pub type WatchDocument = Box<dyn Fn(&dyn Fn() -> bool) -> bool + Send + Sync>;

/// Register for focus changes on the worker before establishing identity.
/// The UI must attach the prepared subscription before offering the area
/// form and retain it until the selection expires, including across pauses.
pub struct DocumentInspection {
    pub inspect: InspectDocument,
    pub attach: AttachDocumentFocus,
    pub watch_document: WatchDocument,
}

/// Compare native document metadata without keeping its original value.
/// Never put this in a target, a log, a file or a message.
#[derive(PartialEq, Eq)]
pub struct DocumentFingerprint(String);

impl DocumentFingerprint {
    pub fn from_metadata(bytes: &[u8]) -> Self {
        Self(broscribe_core::schema::sha256_hex(bytes))
    }
}

impl DocumentProbe {
    /// The callback must observe the whole window afresh without fetching
    /// text or pixels, even after the user has narrowed the selection.
    pub fn new(
        row: WindowCandidate,
        windows: Arc<dyn WindowInspector>,
        inspect: InspectDocument,
        watch_document: WatchDocument,
    ) -> Arc<Self> {
        Arc::new(Self {
            row,
            windows,
            inspect: Mutex::new(inspect),
            watch_document,
        })
    }

    /// Check the exact crop first. Never wait for an identity check
    /// before rejecting a panel or window that has been covered.
    pub fn document_visible(&self, area: DocumentArea, current: impl Fn() -> bool) -> bool {
        current()
            && self.area_clear(area)
            && current()
            && (self.watch_document)(&current)
            && current()
    }

    fn listed(&self) -> bool {
        let Ok(rows) = self.windows.document_windows() else {
            return false;
        };
        let mut matches = rows
            .iter()
            .filter(|row| row.window_id == self.row.window_id);
        matches.next() == Some(&self.row) && matches.next().is_none()
    }

    /// Worker only. Check the stack for this row without touching the
    /// document inspector, which may be busy acquiring text. A clear
    /// area alone never establishes identity or authorizes a read.
    pub fn area_clear(&self, area: DocumentArea) -> bool {
        self.windows.document_area_clear(&self.row, area)
    }

    /// Worker only. Before area selection, establish identity and size.
    /// On Review and every read, also check exactly the requested pixels.
    pub fn observe(
        &self,
        area: Option<DocumentArea>,
        current: impl Fn() -> bool,
    ) -> Option<Target> {
        let mut inspect = self.inspect.try_lock().ok()?;
        if !current() || !self.listed() || !current() {
            return None;
        }
        let target = inspect(&self.row, &current)?;
        if !self.row.matches(&target) || target.region.is_some() {
            return None;
        }
        if let Some(area) = area
            && (!current() || !self.area_clear(area))
        {
            return None;
        }
        (current() && self.listed() && current()).then_some(target)
    }
}

/// Window-relative native pixels. No coordinates on the desktop.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Region {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// No titles or URLs. A native adapter must change the incarnation on
/// window reuse, document/tab switches or a change of coordinate space.
#[derive(Clone, PartialEq, Eq)]
pub struct Target {
    /// Keep the native spelling for exact identity checks. Only the
    /// exclusion lookup folds case.
    pub app_id: String,
    pub pid: u32,
    pub window_id: u64,
    /// Only for dictation. Re-observe the original field at each check.
    pub editor: Option<crate::FocusedControl>,
    pub incarnation: u64,
    pub width: u32,
    pub height: u32,
    /// None selects the exact window. Never fall back to a larger area.
    pub region: Option<Region>,
}

/// Just the dimensions and crop for a window stack check. The worker does
/// not need to keep an editor handle or learn the user's profile.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct DocumentArea {
    width: u32,
    height: u32,
    pixels: Region,
}

impl Target {
    pub fn area(&self) -> Option<DocumentArea> {
        let pixels = self.region.unwrap_or(Region {
            x: 0,
            y: 0,
            width: self.width,
            height: self.height,
        });
        (pixels.width > 0
            && pixels.height > 0
            && pixels.x.checked_add(pixels.width)? <= self.width
            && pixels.y.checked_add(pixels.height)? <= self.height)
            .then_some(DocumentArea {
                width: self.width,
                height: self.height,
                pixels,
            })
    }
}

impl DocumentArea {
    /// Project once into the same desktop coordinates as the other windows.
    /// Reject a resize or unknown backing scale. Keep partial points at
    /// Retina crop edges, where rounding could hide a one-pixel overlap.
    pub fn project(self, window: AxRect, scale: u32) -> Option<AxRect> {
        let scale = f64::from(scale);
        if !window.is_valid()
            || window.width * scale != f64::from(self.width)
            || window.height * scale != f64::from(self.height)
        {
            return None;
        }
        let area = AxRect {
            x: window.x + f64::from(self.pixels.x) / scale,
            y: window.y + f64::from(self.pixels.y) / scale,
            width: f64::from(self.pixels.width) / scale,
            height: f64::from(self.pixels.height) / scale,
        };
        window.contains_rect(area).then_some(area)
    }
}

/// Make one per audio interval. All pickers for that interval must share
/// it, even after a grant is withdrawn or the preferences are reloaded.
#[derive(Clone, Default)]
pub struct DictationRead(Arc<AtomicBool>);

impl DictationRead {
    pub fn spent(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }

    fn claim(&self) -> bool {
        !self.0.swap(true, Ordering::Relaxed)
    }
}

/// A selection expires when either the recording interval or the checked
/// privacy settings change. Neither a picker nor a stalled adapter can
/// keep either lifetime alive.
#[derive(Clone)]
pub struct SessionId {
    capture: Weak<()>,
    dictation_read: DictationRead,
    recording: Option<(Instant, Duration)>,
    policy: Weak<()>,
    settings: Arc<dyn Fn() -> bool + Send + Sync>,
}

impl SessionId {
    /// The host check must expire this policy on a mismatch. It must not
    /// own either lifetime or depend on the UI processing a notification.
    /// Meetings supply a monotonic anchor and the recording position
    /// (pauses excluded) for this uninterrupted capture interval.
    pub fn new(
        capture: Weak<()>,
        dictation_read: DictationRead,
        recording: Option<(Instant, Duration)>,
        policy: Weak<()>,
        settings: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Self {
        Self {
            capture,
            dictation_read,
            recording,
            policy,
            settings: Arc::new(settings),
        }
    }

    pub fn active(&self) -> bool {
        self.capture.strong_count() != 0 && self.policy.strong_count() != 0
    }

    /// Worker only. This may read settings and check the recording with
    /// the agent. UI code uses the cheap lifetime check and host evidence.
    pub fn settings_current(&self) -> bool {
        self.active() && (self.settings)() && self.active()
    }
}

impl PartialEq for SessionId {
    fn eq(&self, other: &Self) -> bool {
        self.capture.ptr_eq(&other.capture) && self.policy.ptr_eq(&other.policy)
    }
}

impl Eq for SessionId {}

#[derive(Clone, PartialEq, Eq)]
pub struct Scope {
    pub purpose: Purpose,
    /// Include in the consent and indicator. False forbids pixel access.
    pub allow_local_ocr: bool,
    pub profile: String,
    pub session: SessionId,
    pub target: Target,
}

impl Scope {
    /// A valid grant can keep presenting its result after spending the
    /// attempt. Only check this before offering or starting another grant.
    pub fn can_start(&self) -> bool {
        self.purpose == Purpose::Meeting || !self.session.dictation_read.spent()
    }

    /// Structural checks only. Still require live consent, permissions and
    /// independent native observations before reading or using a preview.
    pub fn valid(&self) -> bool {
        let t = &self.target;
        self.session.active()
            && !self.profile.trim().is_empty()
            && (self.purpose == Purpose::Dictation) == t.editor.is_some()
            && (self.purpose != Purpose::Meeting || self.session.recording.is_some())
            && t.pid != 0
            && t.window_id != 0
            && t.incarnation != 0
            && t.area().is_some()
    }
}

/// The host supplies fresh evidence on each operation, including every
/// preview. Missing, invalid or legacy preferences give no enabled purpose.
/// On a change (even a transient one), revoke immediately on the owner loop.
#[derive(Clone, Copy)]
pub struct Live<'a> {
    /// None if the session, focus, visibility or selection is uncertain.
    pub current: Option<&'a Scope>,
    /// The exact scope shown by the visible, accessible pause/revoke control.
    pub indicator: Option<&'a Scope>,
    /// Fresh preferences for this profile. Use the all-off default on error.
    pub requests: &'a VisualContextRequests,
    pub accessibility_permission: bool,
    pub local_ocr_permission: bool,
    /// Additional host restrictions can only deny access.
    pub excluded: bool,
    pub paused: bool,
}

impl Live<'_> {
    /// A consent prompt may precede the active indicator. This check alone
    /// never authorizes reading, including when a prompt was shown earlier.
    pub fn may_offer(self, scope: &Scope) -> bool {
        scope.valid()
            && self.accessibility_permission
            && (!scope.allow_local_ocr || self.local_ocr_permission)
            && !self.excluded
            && VisualAppId::parse(&scope.target.app_id)
                .is_ok_and(|id| !self.requests.excluded_apps.contains(&id))
            && !self.paused
            && match scope.purpose {
                Purpose::Dictation => self.requests.dictation,
                Purpose::Meeting => self.requests.meetings,
            }
            && self.current == Some(scope)
    }

    fn allows(self, scope: &Scope) -> bool {
        self.may_offer(scope) && self.indicator == Some(scope)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    Accessibility,
    LocalOcr,
}

/// Native evidence for one specific method. Unknowns fail closed.
pub struct Observation {
    pub target: Target,
    /// A valid selection whose visible range moved since acquisition.
    /// Never use this for lost identity, permission or visibility.
    pub range_changed: bool,
    /// False for hidden, minimized or even partially covered selections.
    pub unobscured: bool,
    pub permitted: bool,
    pub isolated: bool,
    pub protected: bool,
}

/// Only the owner holds a strong reference to this grant. A stalled worker
/// cannot keep it alive or accidentally adopt a later grant for the same scope.
pub struct Request {
    scope: Scope,
    probe: Arc<DocumentProbe>,
    grant: Weak<()>,
    deadline: Instant,
}

/// Matches one acquisition and all its display checks without retaining
/// access. A meeting refresh gets a new identity within the same consent.
pub struct GrantId(Weak<()>);

impl PartialEq for GrantId {
    fn eq(&self, other: &Self) -> bool {
        self.0.ptr_eq(&other.0)
    }
}

impl Eq for GrantId {}

impl Request {
    pub fn grant_id(&self) -> GrantId {
        GrantId(self.grant.clone())
    }

    pub fn scope(&self) -> &Scope {
        &self.scope
    }

    pub fn current(&self) -> bool {
        self.scope.session.active()
            && self.grant.strong_count() != 0
            && Instant::now() < self.deadline
    }

    /// Worker only. Recheck authority at acquisition even when a native
    /// method has to wait for the OS after the initial inspection.
    pub fn settings_current(&self) -> bool {
        self.current() && self.scope.session.settings_current() && self.current()
    }
}

/// Called only on the dedicated worker. Inspect metadata without reading
/// content or prompting. Return None on ambiguity, error or permission loss.
/// The adapter must also check Request::settings_current and the native target at
/// acquisition, bound its work and text, and keep pixels local and ephemeral.
/// Accessibility must never acquire pixels. Only a successful empty read
/// with OCR consent can lead to a separate LocalOcr request. Never capture
/// the desktop or read an enclosing document to simulate a region.
pub trait LocalTextReader: Send {
    fn inspect(&mut self, request: &Request, method: Method) -> Option<Observation>;
    fn read(&mut self, request: &Request, method: Method) -> Option<String>;
}

struct Text {
    method: Method,
    content: Content,
}

enum Content {
    Meeting(Option<Box<Slide>>),
    Dictation(Vec<String>),
}

impl Text {
    fn preview(&self) -> Preview<'_> {
        match &self.content {
            Content::Meeting(Some(slide)) => Preview::Slide(self.method, slide),
            Content::Dictation(terms) if !terms.is_empty() => Preview::Terms(self.method, terms),
            _ => Preview::Empty,
        }
    }
}

impl Request {
    /// Repeat the original chooser's identity and visibility checks on
    /// the worker. Native adapters use this at acquisition, after any
    /// wait between the method inspection and the actual content call.
    pub fn confirmed_target(&self) -> Option<Target> {
        let target = &self.scope.target;
        // A method's own checks cannot stand in for the chooser's view of
        // the document. Reapply the exact crop only after checking its area.
        let mut observed = self
            .probe
            .observe(Some(target.area()?), || self.current())?;
        observed.region = target.region;
        (observed == *target && self.current()).then_some(observed)
    }

    fn check(&self, reader: &mut dyn LocalTextReader, method: Method) -> Option<Observation> {
        self.current().then_some(())?;
        let seen = reader.inspect(self, method)?;
        (seen.target == self.scope.target
            && seen.unobscured
            && seen.permitted
            && seen.isolated
            && !seen.protected
            && self.current())
        .then_some(seen)
    }

    fn before_use(&self, reader: &mut dyn LocalTextReader, method: Method) -> Option<Observation> {
        self.settings_current().then_some(())?;
        self.confirmed_target()?;
        let seen = self.check(reader, method)?;
        self.settings_current().then_some(seen)
    }

    fn run(&self, reader: &mut dyn LocalTextReader) -> Option<Text> {
        for method in [Method::Accessibility, Method::LocalOcr] {
            // Bracket each attempt independently. Keep the method-specific
            // checks adjacent to acquisition, even if a window query stalls.
            if self.before_use(reader, method)?.range_changed {
                return None;
            }
            // Date the actual read, including a separate OCR attempt. A
            // worker queue or a slow check before display must not move it.
            let acquired = Instant::now();
            let value = reader.read(self, method)?;
            if value.len() > MAX_TEXT_BYTES {
                return None;
            }
            if self.check(reader, method)?.range_changed {
                return None;
            }
            self.confirmed_target()?;
            self.settings_current().then_some(())?;
            if !self.scope.allow_local_ocr || !value.trim().is_empty() || method == Method::LocalOcr
            {
                // Decide on OCR from the original response. Filtering a
                // nonempty selection must never authorize a pixel read.
                let content = match self.scope.purpose {
                    Purpose::Meeting => {
                        let (anchor, elapsed) = self.scope.session.recording?;
                        let at = elapsed.checked_add(acquired.checked_duration_since(anchor)?)?;
                        Content::Meeting(Slide::extract(&value, at))
                    }
                    Purpose::Dictation => Content::Dictation(terms::extract(&value)),
                };
                return Some(Text { method, content });
            }
        }
        None
    }
}

struct Job {
    request: Request,
    work: Work,
    done: futures::channel::oneshot::Sender<()>,
}

enum Work {
    Acquire(mpsc::SyncSender<Option<Text>>),
    // The text stays with the owner. Never fetch pixels or text again
    // just because a reply spent time waiting for the host.
    Check(Method, mpsc::SyncSender<DisplayCheck>),
}

struct DisplayCheck {
    started: Instant,
    range_changed: bool,
}

enum Read {
    Pending(mpsc::Receiver<Option<Text>>, Instant),
    Checking(Presentation),
    Complete(Text, Instant),
}

struct Presentation {
    text: Text,
    first_shown: Option<Instant>,
    checked: mpsc::Receiver<DisplayCheck>,
    deadline: Instant,
}

struct Grant {
    scope: Scope,
    probe: Arc<DocumentProbe>,
    generation: Arc<()>,
    read: Read,
    // Only during refresh. Never present the previous sample while pending.
    previous: Option<Box<Slide>>,
}

/// Borrowed only for the current host update. No Debug, serialization,
/// outbound approval or permission to persist the text.
pub enum Preview<'a> {
    Inactive,
    Pending,
    Empty,
    /// Likely visual cues only. Display with the selection, method and
    /// uncertainty. Never treat this as speech or as speaker evidence.
    Slide(Method, &'a Slide),
    /// Dictation returns at most eight distinct spelling candidates.
    Terms(Method, &'a [String]),
}

/// One owner per app, reused across sessions. A hung adapter can only stall
/// this worker. Neither submitting, checking nor dropping waits for it.
pub struct ContextReader {
    active: Option<Grant>,
    update: Option<(futures::channel::oneshot::Receiver<()>, Instant)>,
    // The worker owns the slot. Its exit disconnects even a queued reply.
    next: Weak<Mutex<Option<Job>>>,
    wake: mpsc::SyncSender<()>,
}

impl Drop for ContextReader {
    fn drop(&mut self) {
        self.revoke();
    }
}

impl ContextReader {
    pub fn new(mut reader: impl LocalTextReader + 'static) -> std::io::Result<Self> {
        let queue = Arc::new(Mutex::new(None::<Job>));
        let next = Arc::downgrade(&queue);
        let (wake, incoming) = mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("local-visual-context".into())
            .spawn(move || {
                for () in incoming {
                    // Release the slot before even the first native probe.
                    let Some(Job {
                        request,
                        work,
                        done,
                    }) = queue.lock().unwrap().take()
                    else {
                        continue;
                    };
                    match work {
                        Work::Acquire(reply) => {
                            let _ = reply.try_send(request.run(&mut reader));
                        }
                        Work::Check(method, reply) => {
                            let started = Instant::now();
                            if let Some(seen) = request.before_use(&mut reader, method) {
                                let _ = reply.try_send(DisplayCheck {
                                    started,
                                    range_changed: seen.range_changed,
                                });
                            }
                        }
                    }
                    // Wake only after the reply was sent or disconnected.
                    // Neither the notification nor a timeout authorizes use.
                    let _ = done.send(());
                }
            })?;
        Ok(Self {
            active: None,
            update: None,
            next,
            wake,
        })
    }

    /// An explicit user action. A failed replacement also revokes the old grant.
    pub fn start(&mut self, selected: &Scope, live: Live<'_>, probe: Arc<DocumentProbe>) -> bool {
        self.revoke();
        if !live.allows(selected) || !probe.row.matches(&selected.target) {
            return false;
        }
        // Spend the single attempt before queuing it. A timeout or pause
        // must not let another selection read a different document.
        if selected.purpose == Purpose::Dictation && !selected.session.dictation_read.claim() {
            return false;
        }
        let generation = Arc::new(());
        let Some(read) = self.submit(selected, &generation, &probe) else {
            return false;
        };
        self.active = Some(Grant {
            scope: selected.clone(),
            probe,
            generation,
            read,
            previous: None,
        });
        true
    }

    fn submit(
        &mut self,
        scope: &Scope,
        generation: &Arc<()>,
        probe: &Arc<DocumentProbe>,
    ) -> Option<Read> {
        let deadline = Instant::now() + MAX_AGE;
        let (reply, result) = mpsc::sync_channel(1);
        self.enqueue(scope, generation, probe, deadline, Work::Acquire(reply))?;
        Some(Read::Pending(result, deadline))
    }

    fn enqueue(
        &mut self,
        scope: &Scope,
        generation: &Arc<()>,
        probe: &Arc<DocumentProbe>,
        deadline: Instant,
        work: Work,
    ) -> Option<()> {
        let request = Request {
            scope: scope.clone(),
            probe: probe.clone(),
            grant: Arc::downgrade(generation),
            deadline,
        };
        let (done, ready) = futures::channel::oneshot::channel();
        self.update = Some((ready, deadline));
        *self.next.upgrade()?.lock().unwrap() = Some(Job {
            request,
            work,
            done,
        });
        // A full channel already has a wake for the latest selection.
        if let Err(mpsc::TrySendError::Disconnected(())) = self.wake.try_send(()) {
            return None;
        }
        Some(())
    }

    /// Also used for pause and loss of authority. Resuming requires start.
    pub fn revoke(&mut self) {
        self.active = None;
        self.update = None;
        if let Some(queue) = self.next.upgrade() {
            queue.lock().unwrap().take();
        }
    }

    /// After a pending preview, request one redraw on completion,
    /// disconnection or the original deadline, whichever comes first.
    /// A redraw must supply fresh evidence and call preview again.
    pub fn take_preview_update(
        &mut self,
    ) -> Option<(futures::channel::oneshot::Receiver<()>, Duration)> {
        let (ready, deadline) = self.update.take()?;
        Some((ready, deadline.saturating_duration_since(Instant::now())))
    }

    /// Schedule the next sample from the first presentation, so unrelated
    /// redraws can't indefinitely postpone it. This never authorizes a read.
    pub fn meeting_refresh_in(&self) -> Option<Duration> {
        let grant = self.active.as_ref()?;
        match grant.read {
            Read::Complete(_, at) if grant.scope.purpose == Purpose::Meeting => {
                Some(MIN_INTERVAL.saturating_sub(at.elapsed()))
            }
            _ => None,
        }
    }

    fn take_authorized(&mut self, live: Live<'_>) -> Option<Grant> {
        // On denial, revoke must drop the only strong generation before
        // touching the slot. The worker may be claiming it right now.
        if !live.allows(&self.active.as_ref()?.scope) {
            self.revoke();
            return None;
        }
        self.active.take()
    }

    /// Dictation is one-shot. Meeting refreshes replace the preview and
    /// never build up a backlog of observations. Call preview after this to
    /// service any pending result, whether or not a refresh was due.
    pub fn refresh(&mut self, live: Live<'_>) -> bool {
        // A refresh must not consume the one approval intended for preview.
        let Some(mut grant) = self.take_authorized(live) else {
            return false;
        };
        if grant.scope.purpose != Purpose::Meeting
            || !matches!(grant.read, Read::Complete(_, at) if at.elapsed() >= MIN_INTERVAL)
        {
            self.active = Some(grant);
            return false;
        }
        // The next slide may have a different visible text range. Only a
        // new acquisition may replace that range, never a repaint. Keep
        // the original scope and document probe across all refreshes.
        grant.generation = Arc::new(());
        let Some(read) = self.submit(&grant.scope, &grant.generation, &grant.probe) else {
            drop(grant);
            self.revoke();
            return false;
        };
        if let Read::Complete(
            Text {
                content: Content::Meeting(previous),
                ..
            },
            _,
        ) = grant.read
        {
            grant.previous = previous;
        }
        grant.read = read;
        self.active = Some(grant);
        true
    }

    fn advance(&mut self, mut grant: Grant) -> Option<Grant> {
        let (mut text, first_shown, deadline) = match grant.read {
            Read::Pending(ref result, deadline) => match result.try_recv() {
                Ok(Some(text)) if Instant::now() < deadline => (text, None, deadline),
                Err(mpsc::TryRecvError::Empty) if Instant::now() < deadline => return Some(grant),
                _ => return None,
            },
            // An idle preview has no reusable approval. Its next check must
            // not reset the meeting's refresh interval.
            Read::Complete(text, at) => (text, Some(at), Instant::now() + MAX_AGE),
            Read::Checking(mut p) => {
                let result = p.checked.try_recv();
                let now = Instant::now();
                if now >= p.deadline {
                    return None;
                }
                grant.read = match result {
                    Ok(check) if now.duration_since(check.started) < MAX_HANDOFF => {
                        if check.range_changed {
                            // Never redisplay stale cues or acquire on a repaint.
                            // Only meetings have a scheduled next sample.
                            let Content::Meeting(slide) = &mut p.text.content else {
                                return None;
                            };
                            *slide = None;
                        }
                        self.update = None;
                        Read::Complete(p.text, p.first_shown.unwrap_or(now))
                    }
                    Err(mpsc::TryRecvError::Empty) => Read::Checking(p),
                    _ => return None,
                };
                return Some(grant);
            }
        };
        let previous = grant.previous.take();
        if let Content::Meeting(Some(slide)) = &mut text.content {
            if first_shown.is_some() {
                slide.changed = false;
            } else if let Some(prior) = previous
                && prior.cues == slide.cues
            {
                slide.first_seen = prior.first_seen;
                slide.changed = false;
            }
        }
        let (reply, checked) = mpsc::sync_channel(1);
        self.enqueue(
            &grant.scope,
            &grant.generation,
            &grant.probe,
            deadline,
            Work::Check(text.method, reply),
        )?;
        grant.read = Read::Checking(Presentation {
            text,
            first_shown,
            checked,
            deadline,
        });
        Some(grant)
    }

    /// Ask for one presentation. The first poll after acquisition or a
    /// previous presentation starts a metadata-only check on the worker.
    /// Do not retain a previous preview while pending. Always supply fresh
    /// host evidence, including on the poll that consumes the approval.
    pub fn preview(&mut self, live: Live<'_>) -> Preview<'_> {
        let Some(grant) = self.take_authorized(live) else {
            return Preview::Inactive;
        };
        self.present(grant)
    }

    fn present(&mut self, grant: Grant) -> Preview<'_> {
        let Some(next) = self.advance(grant).filter(|g| g.scope.session.active()) else {
            self.revoke();
            return Preview::Inactive;
        };
        match &self.active.insert(next).read {
            Read::Complete(text, _) => text.preview(),
            Read::Pending(..) | Read::Checking(_) => Preview::Pending,
        }
    }
}

#[cfg(test)]
mod tests;
