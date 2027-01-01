//! Desktop dictation (design §3.2): the global shortcuts, the private agent
//! connection that owns each capture, text delivery, chimes and the popup.
//!
//! One controller runs per app, in a normal launch and in an accessory
//! (menu-bar-only) launch alike, so the shortcuts work while BroScribe is in
//! the background. It registers only the enabled shortcuts and never sees
//! other keys: the platform monitor reports shortcut actions only.

pub mod chime;
pub mod link;
mod practice;
pub mod shortcuts;
mod spelling;

pub(crate) use practice::PracticeResult;

use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use broscribe_core::dictation::{
    DictationDeliveryRecord, DictationEntry, DictationId, DictationStore,
};
use broscribe_core::dictation_config::{DictationAfterAction, DictationConfig, DictationPopupMode};
use broscribe_ipc::dictation::{DictationEvent, DictationMode, DictationStart};
use broscribe_ipc::{Call, IpcError};
use broscribe_platform::overlay::{OverlayCapability, RecordingOverlay};
use broscribe_platform::{
    CopyReason, CuePlayer, DeliveryOptions, DeliveryOutcome, DesktopShortcuts, DictationOutput,
    GlobalHotkeyMonitor, HostPlatform, HotkeyAction, HotkeyBindings, HotkeyCallback,
    HotkeyCapabilities, HotkeyKind, HotkeyPermissions, HotkeyRegistrationIssue, HotkeySubscription,
    PermissionState, SettingsPane, SystemSettingsOpener, TargetApp,
};
use futures::StreamExt as _;
use futures::channel::mpsc;
use gpui::{App, AppContext as _, Context, Entity, EventEmitter, Subscription, Task, WeakEntity};

use self::chime::Cue;
use self::link::{DictationLink, LinkCommand, LinkEvent, LinkSession};
use crate::state::AppState;
use crate::views::dictation::permissions::PermissionBar;
use crate::visual_session::{CaptureOwner, DictationPanel, VisualCapture};

pub use broscribe_core::dictation::{INTERNAL_TARGET, TEST_TARGET};
/// Audio level steps the popup draws; levels between steps repaint nothing.
pub const LEVEL_STEPS: u8 = 6;
/// How long a finished dictation's result stays in the popup.
const RESULT_HOLD: Duration = Duration::from_millis(1600);
/// The longest recents list the app reads (`history_max` tops out at 100).
const RECENTS_CAP: usize = 100;
/// How long past its own length the start chime may hold the microphone.
const CUE_GRACE: Duration = Duration::from_millis(400);

/// The platform services dictation uses, injected so tests use fakes.
pub struct DictationPlatform {
    pub monitor: Box<dyn GlobalHotkeyMonitor>,
    pub settings: Arc<dyn SystemSettingsOpener>,
    pub output: Arc<dyn DictationOutput>,
    pub cues: Arc<dyn CuePlayer>,
    pub overlay: Rc<dyn RecordingOverlay>,
    pub link: Arc<dyn DictationLink>,
    pub host: HostPlatform,
}

impl DictationPlatform {
    pub fn native(data_dir: std::path::PathBuf) -> Self {
        use broscribe_platform_native::NativePlatform;
        Self {
            monitor: NativePlatform::global_hotkey_monitor(),
            settings: Arc::new(NativePlatform::system_settings()),
            output: Arc::from(NativePlatform::dictation_output()),
            cues: NativePlatform::cue_player(),
            overlay: NativePlatform::recording_overlay(),
            link: Arc::new(link::SocketLink::new(data_dir)),
            host: NativePlatform::host_platform(),
        }
    }
}

/// What started a dictation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    /// Try it, from the Dictation tab or Settings › Dictation.
    Test,
    /// One temporary capture for a specific editor, with no external delivery.
    Temporary(gpui::EntityId),
    Shortcut(HotkeyKind),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Done {
    Pasted,
    /// Stable code shared with the saved outcome and CLI JSON.
    Copied(&'static str),
    Protected,
    /// Try it only saves the result.
    Saved,
    Temporary,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    /// Nothing was heard.
    NoSound,
    NoInput,
    NoSpeech,
    Microphone,
    Agent,
    UpdateAgent,
    TemporaryIncomplete,
    /// A meeting recording took the microphone; the text so far is in Recent.
    Meeting,
    /// A meeting recording took the microphone before any text was heard.
    MeetingStopped,
    ShortcutInterrupted,
    ShortcutSaved,
    /// Processing failed; the text heard so far is in Recent.
    KeptInRecent,
    ReviewRewrite,
    Delivery,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// The chime plays and the microphone opens.
    Arming,
    Listening,
    Writing,
    Done(Done),
    Failed(Failure),
}

/// What went wrong with a Recent row's action, shown on the Dictation tab.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecentIssue {
    Play,
    Remove,
}

/// Why Recent could not be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecentsFailure {
    /// The history file is damaged or from a newer BroScribe: nothing can be
    /// read or added until the user clears it or updates.
    Damaged,
    /// Reading may work later.
    Unavailable,
}

pub struct Session {
    pub(crate) serial: u64,
    pub origin: Origin,
    /// Resolved before the start chime, independent of later settings edits.
    pub literal: bool,
    /// Notes and shortcut practice own their controls inside the app.
    embedded: bool,
    target: Option<TargetApp>,
    pub phase: Phase,
    /// The latest preview of what was said.
    pub partial: String,
    /// The audio level in `0..=LEVEL_STEPS`.
    pub level: u8,
    /// The translation target shown, `None` to keep the spoken language.
    pub translate: Option<String>,
    /// The target the agent holds; `translate` returns to it when the agent
    /// refuses a later pick.
    translate_agreed: Option<String>,
    /// Picks sent and not yet answered.
    translate_pending: usize,
    /// User explicitly picked "Don't translate" during Arming while config has
    /// a default target; send `dictation.translate(None)` as soon as capture
    /// starts so the agent does not keep its configured default.
    translate_clear_on_start: bool,
    /// Target picked during Arming, persisted to MRU once startup succeeds.
    translate_remember_on_start: Option<String>,
    pub languages_open: bool,
    /// The popup's language search holds the keyboard, so Esc is the list's.
    pub picker_has_focus: bool,
    commands: Option<link::LinkCommands>,
    triggered: Instant,
    started: Option<DictationId>,
    /// Opening our language picker can move focus before the first
    /// microphone signal. Closing it must not re-enable this shortcut.
    visual_eligible: bool,
    visual_capture: Option<CaptureOwner>,
    spelling: Option<spelling::Review>,
    // A review panel can own the keyboard until after native close,
    // even if recognition supplies no proposal.
    review_copy_only: bool,
    visual_prompt: Option<Subscription>,
    pub first_signal_ms: Option<u64>,
    pub mic_fallback: bool,
    pub channel_fallback: bool,
    finish_requested: bool,
    /// The agent sent the dictation's end; the connection closing after it
    /// says nothing more.
    ipc_ended: bool,
    /// The text is committed and being delivered: Esc can no longer take it
    /// back, and the result settles exactly once.
    pub delivering: bool,
}

impl Session {
    /// Only a live shortcut dictation with confirmed microphone input
    /// can be the source of a request to read document text.
    pub(crate) fn visual_capture(&self) -> Option<VisualCapture> {
        self.visual_capture
            .as_ref()?
            .handle()
            .for_editor(self.target.as_ref()?)
    }

    pub fn is_active(&self) -> bool {
        matches!(
            self.phase,
            Phase::Arming | Phase::Listening | Phase::Writing
        )
    }

    pub fn is_test(&self) -> bool {
        self.origin == Origin::Test
    }

    pub(crate) fn can_verify_target(&self) -> bool {
        self.target
            .as_ref()
            .is_some_and(TargetApp::can_verify_for_dictation)
    }

    /// Esc or the popup can still stop capture or dismiss the review.
    pub fn can_cancel(&self) -> bool {
        self.is_active() && !self.delivering
    }

    /// The original is saved. Only the decision to copy is outstanding.
    pub(crate) fn awaiting_spelling(&self) -> bool {
        self.spelling.as_ref().is_some_and(|r| r.entry.is_some())
    }

    fn uses_global_escape(&self) -> bool {
        !self.embedded
            && self.can_cancel()
            && self.visual_prompt.is_none()
            && !(self.languages_open && self.picker_has_focus)
    }

    fn writing(&mut self) {
        self.visual_capture = None;
        self.phase = Phase::Writing;
        self.level = 0;
        self.languages_open = false;
        self.picker_has_focus = false;
    }

    fn send(&self, command: LinkCommand) {
        if let Some(commands) = &self.commands {
            commands.send(command);
        }
    }
}

/// Why dictation may not work right now, in the order the app shows them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Notice {
    Agent,
    InputMonitoring,
    Accessibility,
    Microphone,
    ShortcutsUnavailable,
    ShortcutInterrupted,
    ShortcutTaken(shortcuts::Shortcut),
}

// Both producers use one FIFO. A completion cannot overtake a portal
// interruption already queued while the UI was handling other events.
enum Input {
    Hotkey(HotkeyAction, Instant),
    Link(u64, LinkEvent, Instant),
    TargetDecision {
        serial: u64,
        dictation_id: DictationId,
        attempt: u64,
        allowed: bool,
    },
}

pub struct DictationController {
    /// Weak: the app state holds this controller.
    state: WeakEntity<AppState>,
    data_dir: PathBuf,
    platform: DictationPlatform,
    hotkeys: Option<Box<dyn HotkeySubscription>>,
    /// The bindings the platform accepted.
    registered: Option<HotkeyBindings>,
    /// Bindings the platform refused, not retried until they change or the
    /// permissions are read again.
    refused: Option<HotkeyBindings>,
    hotkey_issues: Vec<HotkeyRegistrationIssue>,
    hotkeys_unavailable: bool,
    input_tx: mpsc::UnboundedSender<Input>,
    /// Whether the global Escape shortcut is armed.
    cancel_armed: bool,
    /// Settings › Dictation is recording a shortcut: shortcut actions wait.
    recording_shortcut: bool,
    practice: Option<practice::Practice>,
    practice_boundary: Option<Instant>,
    permissions: HotkeyPermissions,
    permission_bar: Option<PermissionBar>,
    capabilities: HotkeyCapabilities,
    session: Option<Session>,
    /// Serialize accepted picks across sessions in the order the agent confirmed them.
    translate_save: Option<Task<()>>,
    serial: u64,
    last_failure: Option<Failure>,
    /// Retain the notice independently of a later agent failure until next start.
    shortcut_interrupted: bool,
    recents: Option<Vec<DictationEntry>>,
    replay_candidates: std::collections::HashSet<DictationId>,
    recents_failure: Option<RecentsFailure>,
    recents_generation: u64,
    recents_revision: u64,
    fresh: Option<DictationId>,
    recent_issue: Option<RecentIssue>,
    popup: Option<crate::views::dictation::popup::PopupWindow>,
    preview: Option<Rc<DictationPanel>>,
    /// The kept audio playing and the player claim it holds.
    playing: Option<(DictationId, u64)>,
    #[cfg(test)]
    delivery_hold: Option<futures::channel::oneshot::Receiver<()>>,
    _watch: Subscription,
    _input_loop: Task<()>,
}

/// The audio level or the live preview changed. Only the popup shows them, so
/// they do not notify the controller's other observers.
pub struct LiveInput;

impl EventEmitter<LiveInput> for DictationController {}

/// Delivered to the originating view, never stored on the app-wide controller.
#[derive(Clone)]
pub(crate) struct TemporaryText {
    pub owner: gpui::EntityId,
    pub id: DictationId,
    pub text: String,
    pub original: Option<String>,
    pub incomplete: bool,
    pub target_blocked: bool,
}

impl EventEmitter<TemporaryText> for DictationController {}

impl DictationController {
    pub fn new(
        state: Entity<AppState>,
        platform: DictationPlatform,
        cx: &mut Context<Self>,
    ) -> Self {
        let (input_tx, mut inputs) = mpsc::unbounded();
        let input_loop = cx.spawn(async move |this, cx| {
            while let Some(input) = inputs.next().await {
                if this
                    .update(cx, |this, cx| match input {
                        Input::Hotkey(action, at) => this.hotkey(action, at, cx),
                        Input::Link(serial, event, at) => this.link_event(serial, event, at, cx),
                        Input::TargetDecision {
                            serial,
                            dictation_id,
                            attempt,
                            allowed,
                        } => {
                            if let Some(session) = &this.session
                                && session.serial == serial
                                && session.started.as_ref() == Some(&dictation_id)
                                && !session.ipc_ended
                                && session.can_cancel()
                            {
                                session.send(LinkCommand::TargetDecision {
                                    attempt,
                                    allowed: allowed && !this.shortcut_interrupted,
                                });
                            }
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        });
        let watch = cx.observe(&state, |this, _, cx| {
            this.sync_shortcuts(cx);
            // Privacy preferences can change while the meter is quiet.
            if this.preview.is_some()
                && this
                    .session
                    .as_ref()
                    .is_some_and(|s| s.visual_capture.is_some())
            {
                cx.emit(LiveInput);
            }
        });
        let data_dir = state.read(cx).paths().data_dir.clone();
        let mut this = Self {
            permissions: platform.monitor.permissions(),
            permission_bar: None,
            capabilities: platform.monitor.capabilities(),
            state: state.downgrade(),
            data_dir,
            platform,
            hotkeys: None,
            registered: None,
            refused: None,
            hotkey_issues: Vec::new(),
            hotkeys_unavailable: false,
            input_tx,
            cancel_armed: false,
            recording_shortcut: false,
            practice: None,
            practice_boundary: None,
            session: None,
            translate_save: None,
            serial: 0,
            last_failure: None,
            shortcut_interrupted: false,
            recents: None,
            replay_candidates: Default::default(),
            recents_failure: None,
            recents_generation: 0,
            recents_revision: 0,
            fresh: None,
            recent_issue: None,
            popup: None,
            preview: if cfg!(all(
                debug_assertions,
                feature = "dictation-preview",
                not(test)
            )) {
                DictationPanel::native(&state).map(Rc::new)
            } else {
                None
            },
            playing: None,
            #[cfg(test)]
            delivery_hold: None,
            _watch: watch,
            _input_loop: input_loop,
        };
        this.sync_shortcuts(cx);
        this.refresh_recents(cx);
        this
    }

    /// Creates the app's controller and hands it to the app state.
    pub fn install(state: &Entity<AppState>, cx: &mut App) -> Entity<Self> {
        let data_dir = state.read(cx).paths().data_dir.clone();
        let platform = DictationPlatform::native(data_dir);
        let controller = cx.new(|cx| Self::new(state.clone(), platform, cx));
        state.update(cx, |state, _| state.attach_dictation(controller.clone()));
        controller
    }

    fn config<'a>(&self, cx: &'a App) -> &'a DictationConfig {
        &self.app_config(cx).dictation
    }

    pub fn app_config<'a>(&self, cx: &'a App) -> &'a broscribe_core::config::Config {
        static CLOSING: std::sync::OnceLock<broscribe_core::config::Config> =
            std::sync::OnceLock::new();
        match self.state.upgrade() {
            Some(state) => state.read(cx).config(),
            // Only while the app shuts down.
            None => CLOSING.get_or_init(broscribe_core::config::Config::default),
        }
    }

    pub fn host(&self) -> HostPlatform {
        self.platform.host
    }

    pub(crate) fn system_settings(&self) -> &dyn SystemSettingsOpener {
        self.platform.settings.as_ref()
    }

    /// Only a deliberate click may prompt or show an app to drag.
    pub(crate) fn open_permission(&mut self, pane: SettingsPane, cx: &mut Context<Self>) {
        self.close_permission_bar(cx);
        let settings = self.platform.settings.clone();
        if matches!(
            pane,
            SettingsPane::Accessibility | SettingsPane::InputMonitoring
        ) {
            // A global shortcut can start dictation after the button rendered.
            // Never cover the active popup's recording indicator or Cancel.
            if self.is_active() {
                return;
            }
            if let Some(path) = settings.permission_app() {
                self.permission_bar = PermissionBar::open(pane, path, self.overlay().as_ref(), cx);
            }
        }
        cx.background_spawn(async move {
            if let Err(error) = settings.request_and_open(pane) {
                tracing::warn!(code = error.code(), "opening system settings");
            }
        })
        .detach();
    }

    pub(crate) fn close_permission_bar(&mut self, cx: &mut Context<Self>) {
        if let Some(bar) = self.permission_bar.take() {
            cx.defer(move |cx| bar.close(cx));
        }
    }

    /// The bar stays up while System Settings is active. Only retry refused
    /// shortcuts when access changes, never on every tick.
    pub(crate) fn check_permission_bar(&mut self, cx: &mut Context<Self>) {
        if self.sample_permissions() != self.permissions {
            self.refresh_permissions(cx);
        }
        if let Some(bar) = &self.permission_bar
            && !self.notices(cx).contains(&bar.notice)
        {
            self.close_permission_bar(cx);
        }
    }

    pub fn desktop_shortcuts(&self) -> Option<DesktopShortcuts> {
        if self.hotkeys_unavailable && self.platform.monitor.desktop_managed() {
            return Some(DesktopShortcuts::Unavailable);
        }
        self.hotkeys.as_ref()?.desktop_shortcuts()
    }

    /// The portal can lose a release and has no temporary Escape binding.
    /// Tie the stop control to the recording it was drawn for.
    pub fn desktop_stop_id(&self) -> Option<u64> {
        let session = self.session.as_ref()?;
        (matches!(session.origin, Origin::Shortcut(_))
            && matches!(session.phase, Phase::Arming | Phase::Listening)
            && self.desktop_shortcuts().is_some())
        .then_some(session.serial)
    }

    pub fn try_or_stop(&mut self, stop_id: Option<u64>, cx: &mut Context<Self>) {
        if let Some(serial) = stop_id {
            if self.desktop_stop_id() == Some(serial) {
                self.finish(cx);
            }
        } else {
            self.try_it(cx);
        }
    }

    pub fn session(&self) -> Option<&Session> {
        self.session.as_ref()
    }

    pub(crate) fn has_preview_panel(&self) -> bool {
        self.preview.is_some()
    }

    /// Offering the chooser must not poll the OS on every meter update.
    /// Opening it still checks live permissions, settings and the editor.
    pub(crate) fn preview_available(&self, cx: &App) -> bool {
        if !self.has_preview_panel() || self.permissions.accessibility != PermissionState::Allowed {
            return false;
        }
        let Some(session) = self.session.as_ref() else {
            return false;
        };
        let Some(state) = self.state.upgrade() else {
            return false;
        };
        let state = state.read(cx);
        let requests = &state.config().visual_context;
        state.data_dir_watched()
            && state.daemon().is_some()
            && requests.dictation
            && session.phase == Phase::Listening
            && session.visual_prompt.is_none()
            && session.visual_capture().is_some()
            && state.settings_library_mismatch().is_none()
            && session
                .target
                .as_ref()
                .and_then(|t| t.bundle_id.as_deref())
                .and_then(|id| broscribe_core::config::VisualAppId::parse(id).ok())
                .is_some_and(|id| !requests.excluded_apps.contains(&id))
    }

    pub(crate) fn open_preview(controller: &Entity<Self>, serial: u64, cx: &mut App) {
        let current = controller.read(cx);
        let Some(state) = current.state.upgrade() else {
            return;
        };
        if state.read(cx).dictation() != Some(controller)
            || current
                .session()
                .is_none_or(|session| session.serial != serial)
        {
            return;
        }
        // A permission change since the button was painted must also
        // retire the capture. Opening the panel takes Escape on this
        // controller, so release the update before calling open.
        let panel = controller.update(cx, |this, cx| {
            this.refresh_permissions(cx);
            if this.preview_available(cx) {
                this.preview.clone()
            } else {
                None
            }
        });
        if let Some(panel) = panel {
            panel.open(cx);
        }
    }

    /// Escape belongs to the chooser through consent and preview. Replacing
    /// the subscription prevents an old panel from rearming the shortcut.
    pub(crate) fn visual_prompt(&mut self, cx: &mut Context<Self>) -> Option<Entity<()>> {
        let session = self.session.as_mut().filter(|s| s.can_cancel())?;
        let owner = cx.new(|_| ());
        session.visual_prompt = Some(cx.observe_release(&owner, |this, _, cx| {
            if let Some(session) = &mut this.session {
                session.visual_prompt = None;
                let waiting = session.spelling.take().is_some_and(|r| r.entry.is_some());
                if waiting {
                    // Closing a proposal must never paste or copy anything.
                    this.settle(Phase::Done(Done::Saved), cx);
                }
                this.sync_cancel_hotkey();
                cx.emit(LiveInput);
            }
        }));
        self.sync_cancel_hotkey();
        cx.emit(LiveInput);
        Some(owner)
    }

    /// Sample without prompting. The cached shortcut status can predate
    /// the request. A spent attempt can still display its checked reply.
    pub(crate) fn visual_access(&self) -> bool {
        self.session
            .as_ref()
            .is_some_and(|s| s.visual_capture.is_some() || s.reviewing_spelling())
            && self.platform.monitor.permissions().accessibility == PermissionState::Allowed
    }

    pub fn is_active(&self) -> bool {
        self.session.as_ref().is_some_and(Session::is_active)
    }

    /// Whether this computer can show the floating popup at all.
    pub fn popup_supported(&self) -> bool {
        self.platform.overlay.capability() == OverlayCapability::NonactivatingPanel
    }

    /// Whether the display under the pointer has a camera notch.
    pub fn has_notch(&self) -> bool {
        self.platform.overlay.notch_geometry_at_pointer().is_some()
    }

    pub fn overlay(&self) -> &Rc<dyn RecordingOverlay> {
        &self.platform.overlay
    }

    pub fn capabilities(&self) -> &HotkeyCapabilities {
        &self.capabilities
    }

    /// Recent dictations, newest first; `None` until first read.
    pub fn recents(&self) -> Option<&[DictationEntry]> {
        self.recents.as_deref()
    }

    pub fn can_retranscribe(&self, entry: &DictationEntry, cx: &App) -> bool {
        self.replay_candidates.contains(&entry.id)
            && entry
                .recording_expiry(self.config(cx).keep_audio, broscribe_core::schema::now())
                .ok()
                .flatten()
                .is_some()
    }

    /// Change the identity of row actions when the displayed data changes,
    /// independently of when a background read started.
    pub fn recents_revision(&self) -> u64 {
        self.recents_revision
    }

    /// Why the last read of Recent failed; [`Self::recents`] is then `None`.
    pub fn recents_failure(&self) -> Option<RecentsFailure> {
        self.recents_failure
    }

    /// The entry the last dictation saved, highlighted in Recent.
    pub fn fresh(&self) -> Option<&DictationId> {
        self.fresh.as_ref()
    }

    /// The Recent entry whose kept audio is playing.
    pub fn playing(&self) -> Option<&DictationId> {
        self.playing.as_ref().map(|(id, _)| id)
    }

    pub fn recent_issue(&self) -> Option<RecentIssue> {
        self.recent_issue
    }

    #[cfg(test)]
    pub(crate) fn popup_window(&self) -> Option<gpui::AnyWindowHandle> {
        self.popup.as_ref().map(|popup| popup.handle().into())
    }

    /// Holds the next delivery until the returned sender fires or drops.
    #[cfg(test)]
    pub(crate) fn hold_next_delivery(&mut self) -> futures::channel::oneshot::Sender<()> {
        let (release, hold) = futures::channel::oneshot::channel();
        self.delivery_hold = Some(hold);
        release
    }

    // ---------------------------------------------------------------------
    // Shortcuts
    // ---------------------------------------------------------------------

    /// Registers exactly the enabled shortcuts, and none when all are off.
    /// The cache follows what the platform accepted.
    fn sync_shortcuts(&mut self, cx: &mut Context<Self>) {
        let wanted = shortcuts::bindings(self.config(cx), self.platform.host);
        if self.registered == Some(wanted) {
            self.refused = None;
            if std::mem::take(&mut self.hotkeys_unavailable) {
                cx.notify();
            }
            return;
        }
        if self.refused == Some(wanted) {
            return;
        }
        self.hotkey_issues.clear();
        if wanted == HotkeyBindings::default() {
            // Settle an active shortcut session before dropping its monitor so
            // a Hold release or Escape is never lost.
            if self.session.as_ref().is_some_and(|s| {
                s.can_cancel()
                    && (self.practice.is_some() || matches!(s.origin, Origin::Shortcut(_)))
            }) {
                self.cancel(cx);
            }
            // Dropping the subscription releases every registration.
            self.hotkeys = None;
            self.registered = Some(wanted);
            self.refused = None;
            self.hotkeys_unavailable = false;
            self.cancel_armed = false;
            cx.notify();
            return;
        }
        let report = match &self.hotkeys {
            Some(hotkeys) => hotkeys.set_bindings(wanted),
            None => {
                let actions = self.input_tx.clone();
                let callback: HotkeyCallback = Arc::new(move |action| {
                    let _ = actions.unbounded_send(Input::Hotkey(action, Instant::now()));
                });
                self.platform
                    .monitor
                    .start(wanted, callback)
                    .map(|(hotkeys, report)| {
                        self.hotkeys = Some(hotkeys);
                        // A new registration starts with Escape inactive.
                        self.cancel_armed = false;
                        report
                    })
            }
        };
        match report {
            Ok(report) => {
                // The portal's synchronous refusals are local validation
                // errors. Retrying them on focus would tear down good keys.
                if report.failed.is_empty() || self.platform.monitor.desktop_managed() {
                    self.registered = Some(wanted);
                    self.refused = None;
                } else {
                    // Partial refusals (e.g. Fn before Input Monitoring is
                    // granted) stay retryable via refresh_permissions().
                    self.registered = None;
                    self.refused = Some(wanted);
                }
                self.hotkeys_unavailable = false;
                self.hotkey_issues = report.failed;
            }
            Err(error) => {
                tracing::warn!(code = error.code(), "dictation shortcuts unavailable");
                self.refused = Some(wanted);
                self.hotkeys_unavailable = true;
            }
        }
        self.sync_cancel_hotkey();
        self.permissions = self.sample_permissions();
        cx.notify();
    }

    /// Use the same rule for registration and for events already in the queue.
    fn sync_cancel_hotkey(&mut self) {
        let arm = !self.recording_shortcut
            && self
                .session
                .as_ref()
                .is_some_and(Session::uses_global_escape);
        let Some(hotkeys) = &self.hotkeys else {
            self.cancel_armed = false;
            return;
        };
        if arm == self.cancel_armed {
            return;
        }
        match hotkeys.set_cancel_active(arm) {
            Ok(()) => self.cancel_armed = arm,
            Err(error) => tracing::warn!(code = error.code(), "dictation Escape shortcut"),
        }
    }

    /// Settings › Dictation records a shortcut: cancels any active dictation
    /// so no Hold release can be swallowed, ignores shortcut actions, and gives
    /// Escape to the recorder until it ends.
    pub fn set_recording_shortcut(&mut self, recording: bool, cx: &mut Context<Self>) {
        if self.recording_shortcut != recording {
            if recording && self.session.as_ref().is_some_and(Session::can_cancel) {
                self.cancel(cx);
            }
            self.recording_shortcut = recording;
            self.sync_cancel_hotkey();
        }
    }

    fn sample_permissions(&mut self) -> HotkeyPermissions {
        let permissions = self.platform.monitor.permissions();
        // A loss observed between two draws must end the selection even
        // if access returns before the next frame. Leave audio alone.
        if permissions.accessibility != PermissionState::Allowed
            && let Some(session) = self.session.as_mut()
        {
            session.visual_capture = None;
            if let Some(review) = &mut session.spelling {
                review.capture = None;
            }
        }
        permissions
    }

    /// Re-reads permissions without prompting (when a dictation view opens),
    /// and lets refused shortcuts be tried again.
    pub fn refresh_permissions(&mut self, cx: &mut Context<Self>) {
        let permissions = self.sample_permissions();
        if self.refused.take().is_some() {
            self.sync_shortcuts(cx);
        }
        if permissions != self.permissions {
            self.permissions = permissions;
            cx.notify();
        }
    }

    pub fn notices(&self, cx: &App) -> Vec<Notice> {
        let config = self.config(cx);
        let missing = |state: PermissionState| {
            matches!(
                state,
                PermissionState::Denied | PermissionState::NotDetermined
            )
        };
        let mut notices = Vec::new();
        if self.state.upgrade().is_some_and(|state| {
            state
                .read(cx)
                .daemon()
                .is_some_and(|daemon| !daemon.read(cx).connected)
        }) {
            notices.push(Notice::Agent);
        }
        if config.hold_enabled
            && self.capabilities.requires_input_monitoring
            && missing(self.permissions.input_monitoring)
        {
            notices.push(Notice::InputMonitoring);
        }
        if (config.after_action == DictationAfterAction::Paste
            || config.ai_enabled
            || config.translation_target().is_some())
            && self.capabilities.requires_accessibility_for_paste
            && missing(self.permissions.accessibility)
        {
            notices.push(Notice::Accessibility);
        }
        if self.last_failure == Some(Failure::Microphone) {
            notices.push(Notice::Microphone);
        }
        if self.session.is_none() && self.shortcut_interrupted {
            notices.push(Notice::ShortcutInterrupted);
        }
        if (self.hotkeys_unavailable
            || self.desktop_shortcuts() == Some(DesktopShortcuts::Unavailable))
            && shortcuts::any_enabled(config)
        {
            notices.push(Notice::ShortcutsUnavailable);
        }
        for issue in &self.hotkey_issues {
            if issue.permission_missing {
                continue;
            }
            notices.push(Notice::ShortcutTaken(match issue.kind {
                HotkeyKind::Hold => shortcuts::Shortcut::Hold,
                HotkeyKind::Toggle => shortcuts::Shortcut::Toggle,
                HotkeyKind::AiToggle => shortcuts::Shortcut::Ai,
            }));
        }
        notices
    }

    fn hotkey(&mut self, action: HotkeyAction, at: Instant, cx: &mut Context<Self>) {
        if action == HotkeyAction::RegistrationChanged {
            cx.notify();
            return;
        }
        if self.recording_shortcut
            || self
                .practice_boundary
                .is_some_and(|boundary| at <= boundary)
        {
            return;
        }
        if self.practice.is_some() {
            self.practice_hotkey(action, at, cx);
            return;
        }
        let active = self
            .session
            .as_ref()
            .filter(|s| s.is_active())
            .map(|s| s.origin);
        let hold = Origin::Shortcut(HotkeyKind::Hold);
        match (action, active) {
            (HotkeyAction::Interrupted(kind), Some(Origin::Shortcut(current))) => {
                if kind.is_some_and(|kind| kind != current) {
                    return;
                }
                let Some(session) = self.session.as_mut().filter(|s| s.can_cancel()) else {
                    return;
                };
                self.shortcut_interrupted = true;
                if let Some(review) = &mut session.spelling {
                    review.capture = None;
                }
                if session.commands.is_none() {
                    // The start chime has not yet opened the microphone.
                    self.fail(Failure::ShortcutInterrupted, cx);
                } else if session.phase != Phase::Writing {
                    self.finish(cx);
                }
            }
            (HotkeyAction::HoldDown, None) => {
                self.start_at(hold, at, cx);
            }
            (HotkeyAction::HoldUp, Some(origin)) if origin == hold => {
                self.finish(cx);
            }
            (HotkeyAction::Toggle, None) => {
                self.start_at(Origin::Shortcut(HotkeyKind::Toggle), at, cx);
            }
            (HotkeyAction::AiToggle, None) => {
                self.start_at(Origin::Shortcut(HotkeyKind::AiToggle), at, cx);
            }
            (HotkeyAction::Toggle | HotkeyAction::AiToggle, Some(origin)) if origin != hold => {
                self.finish(cx);
            }
            // During a hold the Fn monitor reports another key as Cancel and
            // forgets the hold, so no release follows: cancel outright.
            (HotkeyAction::Cancel, Some(origin)) if origin == hold => self.cancel(cx),
            (HotkeyAction::Cancel, Some(_))
                if self
                    .session
                    .as_ref()
                    .is_some_and(Session::uses_global_escape) =>
            {
                self.escape(cx);
            }
            _ => {}
        }
    }

    // ---------------------------------------------------------------------
    // A dictation
    // ---------------------------------------------------------------------

    /// Try it: starts a test that saves to Recent and pastes nowhere, or
    /// finishes the running test.
    pub fn try_it(&mut self, cx: &mut Context<Self>) {
        match self.session.as_ref().filter(|s| s.is_active()) {
            Some(session) if session.is_test() => self.finish(cx),
            Some(_) => {}
            None => self.start(Origin::Test, cx),
        }
    }

    pub fn start(&mut self, origin: Origin, cx: &mut Context<Self>) {
        self.start_at(origin, Instant::now(), cx);
    }

    fn start_at(&mut self, origin: Origin, triggered: Instant, cx: &mut Context<Self>) {
        self.start_capture(origin, triggered, false, cx);
    }

    /// Notes are always a local, literal, temporary session. In particular,
    /// never inherit a translation target or show a provider picker.
    pub(crate) fn start_note(&mut self, owner: gpui::EntityId, cx: &mut Context<Self>) {
        self.start_capture(Origin::Temporary(owner), Instant::now(), true, cx);
    }

    fn start_capture(
        &mut self,
        origin: Origin,
        triggered: Instant,
        embedded: bool,
        cx: &mut Context<Self>,
    ) {
        if self.is_active()
            || self
                .practice
                .is_some_and(|p| !embedded || origin != Origin::Temporary(p.owner))
        {
            return;
        }
        // The target is the app in front now, before anything of ours shows.
        // Without one, nothing is pasted or typed anywhere.
        let target = match origin {
            Origin::Test | Origin::Temporary(_) => None,
            Origin::Shortcut(_) => match self.platform.output.capture_target_at(triggered) {
                Ok(target) => Some(target),
                Err(error) => {
                    tracing::debug!(code = error.code(), "finding the app in front");
                    None
                }
            },
        };
        let config = self.config(cx).clone();
        let mode = match origin {
            Origin::Temporary(_) if embedded => DictationMode::Literal,
            Origin::Shortcut(HotkeyKind::Hold) if config.hold_literal => DictationMode::Literal,
            Origin::Shortcut(HotkeyKind::Toggle) if config.toggle_literal => DictationMode::Literal,
            Origin::Shortcut(HotkeyKind::Hold) => DictationMode::Hold,
            Origin::Test | Origin::Temporary(_) | Origin::Shortcut(HotkeyKind::Toggle) => {
                DictationMode::Toggle
            }
            Origin::Shortcut(HotkeyKind::AiToggle) => DictationMode::Ai,
        };
        let literal = mode == DictationMode::Literal;
        self.serial += 1;
        let serial = self.serial;
        let translate = config
            .translation_target()
            .filter(|_| !literal)
            .map(str::to_owned);
        let target_app = match origin {
            Origin::Test => Some(TEST_TARGET.to_owned()),
            Origin::Temporary(_) => None,
            Origin::Shortcut(_) => target.as_ref().map(|target| {
                if target.pid == std::process::id() {
                    INTERNAL_TARGET.to_owned()
                } else {
                    target.app_name.clone()
                }
            }),
        };
        self.session = Some(Session {
            serial,
            origin,
            literal,
            embedded,
            target,
            phase: Phase::Arming,
            partial: String::new(),
            level: 0,
            translate: translate.clone(),
            translate_agreed: translate,
            translate_pending: 0,
            translate_clear_on_start: false,
            translate_remember_on_start: None,
            languages_open: false,
            picker_has_focus: false,
            commands: None,
            triggered,
            started: None,
            // The chooser needs the keyboard. With Fn held, even Tab
            // cancels dictation independently of the Escape binding.
            visual_eligible: matches!(
                origin,
                Origin::Shortcut(HotkeyKind::Toggle | HotkeyKind::AiToggle)
            ) && !embedded
                && !literal,
            visual_capture: None,
            spelling: None,
            review_copy_only: false,
            visual_prompt: None,
            first_signal_ms: None,
            mic_fallback: false,
            channel_fallback: false,
            finish_requested: false,
            ipc_ended: false,
            delivering: false,
        });
        self.last_failure = None;
        self.shortcut_interrupted = false;
        self.sync_cancel_hotkey();
        self.close_permission_bar(cx);
        self.close_popup(cx);
        if !embedded && config.popup != DictationPopupMode::None && self.popup_supported() {
            self.open_popup_later(serial, cx);
        }
        // The start chime plays before the agent mutes system audio.
        let chime = if config.sound_enabled {
            self.play_cue(config.sound_name, Cue::Start)
        } else {
            None
        };
        let params = DictationStart {
            mode,
            verify_target: self
                .session
                .as_ref()
                .is_some_and(Session::can_verify_target),
            target_app: target_app.filter(|app| !app.trim().is_empty() && app.len() <= 512),
            emit_partials: !embedded && config.popup == DictationPopupMode::WithText,
            ai_rewrite: mode == DictationMode::Ai,
            // Taken from the session when the agent is asked, so a pick made
            // during the chime counts.
            translate_to: None,
        };
        cx.notify();
        match chime {
            None => self.open_link(serial, params, cx),
            Some((done, length)) => {
                cx.spawn(async move |this, cx| {
                    // A stalled device never holds the dictation back long.
                    let limit = cx.background_executor().timer(length + CUE_GRACE);
                    let _ = futures::future::select(done, limit).await;
                    let _ = this.update(cx, |this, cx| this.open_link(serial, params, cx));
                })
                .detach();
            }
        }
    }

    /// Opens the popup after the current update, so the popup can read the
    /// controller, and only if this dictation still wants it.
    fn open_popup_later(&self, serial: u64, cx: &mut Context<Self>) {
        let controller = cx.weak_entity();
        cx.defer(move |cx| {
            let Some(controller) = controller.upgrade() else {
                return;
            };
            if !controller.read(cx).wants_popup(serial) {
                return;
            }
            let Some(popup) = crate::views::dictation::popup::open(controller.clone(), cx) else {
                return;
            };
            controller.update(cx, |this, cx| {
                this.close_popup(cx);
                this.popup = Some(popup);
            });
        });
    }

    fn wants_popup(&self, serial: u64) -> bool {
        self.session
            .as_ref()
            .is_some_and(|s| s.serial == serial && s.is_active())
    }

    fn open_link(&mut self, serial: u64, mut params: DictationStart, cx: &mut Context<Self>) {
        let Some(session) = self
            .session
            .as_mut()
            .filter(|s| s.serial == serial && s.is_active())
        else {
            return;
        };
        params.translate_to.clone_from(&session.translate);
        if !session.translate_clear_on_start {
            session.translate_agreed.clone_from(&session.translate);
        }
        let LinkSession {
            mut events,
            commands,
        } = self
            .platform
            .link
            .start(params, matches!(session.origin, Origin::Temporary(_)));
        session.commands = Some(commands);
        let tx = self.input_tx.clone();
        cx.background_spawn(async move {
            while let Some(event) = events.next().await {
                let closed = matches!(event, LinkEvent::Closed(_));
                if tx
                    .unbounded_send(Input::Link(serial, event, Instant::now()))
                    .is_err()
                    || closed
                {
                    break;
                }
            }
        })
        .detach();
    }

    fn link_event(&mut self, serial: u64, event: LinkEvent, at: Instant, cx: &mut Context<Self>) {
        let Some(session) = self.session.as_mut().filter(|s| s.serial == serial) else {
            // A cancelled dictation the agent finished anyway is in Recent.
            if matches!(
                event,
                LinkEvent::Dictation(
                    DictationEvent::Completed { .. } | DictationEvent::Preempted { .. }
                )
            ) {
                self.refresh_recents(cx);
            }
            return;
        };
        if matches!(&event, LinkEvent::Dictation(event) if link::is_terminal(event)) {
            if session.ipc_ended {
                return;
            }
            session.ipc_ended = true;
            session.visual_capture = None;
        }
        match event {
            LinkEvent::Started(id) => {
                session.visual_capture = None;
                session.started = Some(id);
                let remember = session.translate_remember_on_start.take();
                if std::mem::take(&mut session.translate_clear_on_start) {
                    session.translate_pending += 1;
                    session.send(LinkCommand::Translate(None));
                }
                if session.finish_requested {
                    session.send(LinkCommand::Finish {
                        check_speech: false,
                    });
                }
                self.remember_translate(remember, cx);
                self.sync_cancel_hotkey();
            }
            LinkEvent::Dictation(DictationEvent::Level {
                dictation_id,
                level,
                input,
            }) => {
                if session.started.as_ref() != Some(&dictation_id)
                    || session.finish_requested
                    || session.ipc_ended
                    || !matches!(session.phase, Phase::Arming | Phase::Listening)
                {
                    return;
                }
                let step = quantize(level);
                if session.phase == Phase::Arming {
                    if let Some(input) = input {
                        let changed = session.mic_fallback != input.mic_fallback
                            || session.channel_fallback != input.channel_fallback;
                        session.mic_fallback = input.mic_fallback;
                        session.channel_fallback = input.channel_fallback;
                        let elapsed = at.checked_duration_since(session.triggered);
                        session.first_signal_ms =
                            input.first_signal_ms(elapsed.unwrap_or_default());
                        if session.first_signal_ms.is_none() {
                            if changed {
                                cx.notify();
                            }
                            return;
                        }
                        // The timing label saturates at zero. For visual
                        // context the signal must belong to this capture.
                        if session.visual_eligible
                            && let Some(age) = input.first_signal_age_ms
                            && elapsed.is_some_and(|time| Duration::from_millis(age) <= time)
                        {
                            session.visual_capture = Some(CaptureOwner::new(
                                broscribe_ipc::protocol::CaptureInterval::Dictation(dictation_id),
                                None,
                                cx,
                            ));
                        }
                    }
                    // Legacy agents have no signal evidence. Give them a
                    // neutral active label, never the invitation to speak.
                    session.phase = Phase::Listening;
                    session.level = step;
                    // A grant can arrive while the editor is frontmost.
                    // Sample once on the first signal, never on meter ticks.
                    if session.visual_capture.is_some() && self.preview.is_some() {
                        self.permissions.accessibility = self.sample_permissions().accessibility;
                    }
                    cx.notify();
                    return;
                }
                if step == session.level {
                    return;
                }
                session.level = step;
                cx.emit(LiveInput);
                return;
            }
            LinkEvent::Dictation(DictationEvent::Partial { dictation_id, text }) => {
                if session.phase != Phase::Listening
                    || session.started.as_ref() != Some(&dictation_id)
                {
                    return;
                }
                session.partial = text;
                cx.emit(LiveInput);
                return;
            }
            LinkEvent::Dictation(DictationEvent::CheckTarget {
                dictation_id,
                attempt,
            }) => {
                if session.started.as_ref() == Some(&dictation_id) && !session.ipc_ended {
                    let allowed = !self.shortcut_interrupted
                        && session.can_cancel()
                        && session.target.as_ref().is_some_and(|pinned| {
                            self.platform.output.verify_dictation_target(pinned)
                        });
                    // Process Escape and interruptions queued during the
                    // synchronous field check before releasing this decision.
                    let _ = self.input_tx.unbounded_send(Input::TargetDecision {
                        serial,
                        dictation_id,
                        attempt,
                        allowed,
                    });
                }
            }
            LinkEvent::Dictation(DictationEvent::Processing { .. }) => {
                if !session.is_active() {
                    return;
                }
                session.writing();
                self.sync_cancel_hotkey();
            }
            LinkEvent::Dictation(DictationEvent::Completed {
                dictation_id,
                entry,
                speech_detected,
            }) => {
                if matches!(session.origin, Origin::Temporary(_)) {
                    self.fail(Failure::Failed, cx);
                } else if speech_detected
                    && !self.shortcut_interrupted
                    && session.can_review_spelling(&dictation_id, &entry)
                    && let Some(review) = &mut session.spelling
                {
                    self.fresh = Some(entry.id.clone());
                    review.entry = Some(entry);
                    cx.notify();
                } else {
                    self.complete(serial, *entry, None, cx);
                }
                return;
            }
            LinkEvent::Dictation(DictationEvent::TemporaryResult {
                dictation_id,
                result,
                incomplete_reason,
                ..
            }) => {
                let Origin::Temporary(owner) = session.origin else {
                    self.fail(Failure::Failed, cx);
                    return;
                };
                if session.started.as_ref() != Some(&dictation_id) || !session.is_active() {
                    self.fail(Failure::Failed, cx);
                    return;
                }
                if let Some(practice) = self.practice {
                    if incomplete_reason.is_some() || result.text.trim().is_empty() {
                        self.fail(Failure::TemporaryIncomplete, cx);
                        return;
                    }
                    cx.emit(PracticeResult {
                        owner,
                        serial,
                        text: result.text,
                        model: result.asr_model,
                        language: result.source_language,
                        first_signal_ms: session.first_signal_ms,
                        final_wait_ms: practice
                            .stopped
                            .and_then(|stop| at.checked_duration_since(stop))
                            .map(|wait| wait.as_millis() as u64),
                        mic_fallback: session.mic_fallback,
                        channel_fallback: session.channel_fallback,
                    });
                    self.settle(Phase::Done(Done::Temporary), cx);
                    return;
                }
                let target_blocked = incomplete_reason.as_deref()
                    == Some(broscribe_core::dictation::DICTATION_TARGET_BLOCKED);
                let incomplete = incomplete_reason.is_some() && !target_blocked;
                cx.emit(TemporaryText {
                    owner,
                    id: dictation_id,
                    original: result
                        .original_text
                        .filter(|text| !text.trim().is_empty() && *text != result.text),
                    text: result.text,
                    incomplete,
                    target_blocked,
                });
                self.settle(
                    if incomplete {
                        Phase::Failed(Failure::TemporaryIncomplete)
                    } else {
                        Phase::Done(Done::Temporary)
                    },
                    cx,
                );
                return;
            }
            LinkEvent::Dictation(DictationEvent::Failed { code, .. }) => {
                let failure = match code.as_str() {
                    "dictation_no_input" | "dictation_zero_input" | "dictation_no_speech"
                        if self.shortcut_interrupted =>
                    {
                        Failure::ShortcutInterrupted
                    }
                    "dictation_no_input" => Failure::NoInput,
                    "dictation_zero_input" => Failure::NoSound,
                    "dictation_no_speech" => Failure::NoSpeech,
                    "dictation_microphone" => Failure::Microphone,
                    _ => Failure::Failed,
                };
                self.fail(failure, cx);
                return;
            }
            LinkEvent::Dictation(DictationEvent::Preempted { dictation_id, .. }) => {
                if matches!(session.origin, Origin::Temporary(_)) {
                    self.fail(Failure::MeetingStopped, cx);
                } else {
                    self.interrupted(serial, dictation_id, false, cx);
                }
                return;
            }
            LinkEvent::Dictation(DictationEvent::Cancelled { .. }) => {
                // Older agents use Cancelled for an empty transcript. A user
                // cancellation ends this session before its echo arrives.
                let failure = if self.shortcut_interrupted {
                    Failure::ShortcutInterrupted
                } else {
                    Failure::NoSpeech
                };
                self.fail(failure, cx);
                return;
            }
            LinkEvent::TranslateAccepted(target) => {
                session.translate_pending = session.translate_pending.saturating_sub(1);
                session.translate_agreed.clone_from(&target);
                if session.translate_pending == 0 {
                    session.translate.clone_from(&target);
                }
                self.remember_translate(target, cx);
            }
            LinkEvent::TranslateRejected(_) => {
                session.translate_pending = session.translate_pending.saturating_sub(1);
                if session.translate_pending == 0 {
                    session.translate.clone_from(&session.translate_agreed);
                }
            }
            LinkEvent::Closed(error) => {
                // After the agent's end (or while text is delivered) the
                // connection closing is the normal goodbye.
                if !session.is_active() || session.ipc_ended || session.delivering {
                    return;
                }
                let failure = match error.as_ref() {
                    Some(e)
                        if e.code == IpcError::UNSUPPORTED_VERSION
                            || e.is_missing_method("dictation.start_guarded") =>
                    {
                        Failure::UpdateAgent
                    }
                    Some(e)
                        if matches!(
                            e.code.as_str(),
                            crate::daemon::AGENT_UNREACHABLE | crate::daemon::AGENT_NOT_OPERATIONAL
                        ) =>
                    {
                        Failure::Agent
                    }
                    Some(e) if e.code == "dictation_microphone" => Failure::Microphone,
                    _ => Failure::Failed,
                };
                self.fail(failure, cx);
                return;
            }
        }
        cx.notify();
    }

    /// Release, or the second press: write what was said.
    pub fn finish(&mut self, cx: &mut Context<Self>) {
        let Some(session) = self.session.as_mut().filter(|s| s.can_cancel()) else {
            return;
        };
        if session.finish_requested {
            return;
        }
        session.finish_requested = true;
        if session.started.is_some() {
            let check_speech = !self.shortcut_interrupted && session.begin_spelling_review(cx);
            session.send(LinkCommand::Finish { check_speech });
        } else if session.embedded || session.commands.is_none() {
            // Nothing has started during the chime. In embedded views also withdraw a
            // pending start so the microphone cannot open after leaving the view.
            self.cancel(cx);
            return;
        }
        // Stop inviting speech as soon as the user releases the shortcut.
        session.writing();
        self.sync_cancel_hotkey();
        cx.notify();
    }

    /// Esc: closes the language list first, then cancels.
    pub fn escape(&mut self, cx: &mut Context<Self>) {
        if self.session.as_ref().is_some_and(|s| s.languages_open) {
            self.set_languages_open(false, cx);
        } else {
            self.cancel(cx);
        }
    }

    /// Dismiss a pending spelling choice or cancel the live capture.
    /// Once the text is being delivered there is nothing left to cancel.
    pub fn cancel(&mut self, cx: &mut Context<Self>) {
        let Some(session) = self.session.as_ref() else {
            return;
        };
        if session.delivering {
            return;
        }
        if session.awaiting_spelling() {
            self.settle(Phase::Done(Done::Saved), cx);
            return;
        }
        if self.practice.is_some() {
            // A stop already queued for this take must not start another one.
            self.practice_boundary = Some(Instant::now());
        }
        if session.is_active() {
            session.send(LinkCommand::Cancel);
        }
        self.end(cx);
    }

    /// Opens or closes the popup's language list.
    pub fn set_languages_open(&mut self, open: bool, cx: &mut Context<Self>) {
        let Some(session) = self.session.as_mut().filter(|s| s.can_cancel()) else {
            return;
        };
        let open = open && !session.literal && session.phase != Phase::Writing;
        if session.languages_open == open {
            return;
        }
        session.languages_open = open;
        if open {
            session.visual_eligible = false;
            session.visual_capture = None;
        } else {
            session.picker_has_focus = false;
        }
        self.sync_cancel_hotkey();
        cx.notify();
    }

    /// The popup says whether its language search got the keyboard. Only
    /// then is Esc the list's; otherwise the global Escape stays armed.
    pub fn set_picker_focus(&mut self, focused: bool) {
        let Some(session) = self.session.as_mut().filter(|s| s.can_cancel()) else {
            return;
        };
        let focused = focused && session.languages_open;
        if session.picker_has_focus != focused {
            session.picker_has_focus = focused;
            self.sync_cancel_hotkey();
        }
    }

    /// Picks a translation target for this dictation (`None`: don't
    /// translate). Before the agent is asked it goes with the start; after,
    /// the agent may refuse it, and the pick then rolls back.
    pub fn set_translate(&mut self, target: Option<String>, cx: &mut Context<Self>) {
        let configured_default = self.config(cx).translation_target().is_some();
        let Some(session) = self
            .session
            .as_mut()
            .filter(|s| !s.literal && s.can_cancel() && s.phase != Phase::Writing)
        else {
            return;
        };
        session.translate.clone_from(&target);
        let asked = session.commands.is_some();
        if asked {
            session.translate_clear_on_start = false;
            // The start request already carries its own pick. A later one
            // can still be refused after Started confirms the first.
            session.translate_pending += 1;
            session.send(LinkCommand::Translate(target));
        } else {
            session.translate_clear_on_start = target.is_none() && configured_default;
            session.translate_remember_on_start = target;
        }
        self.set_languages_open(false, cx);
        cx.notify();
    }

    /// Remembers a translation target as the latest one used.
    fn remember_translate(&mut self, target: Option<String>, cx: &mut Context<Self>) {
        let (Some(tag), Some(state)) = (target, self.state.upgrade()) else {
            return;
        };
        let previous = self.translate_save.take();
        self.translate_save = Some(cx.spawn(async move |_, cx| {
            if let Some(previous) = previous {
                previous.await;
            }
            let save = cx.update(|cx| {
                crate::views::settings::update_config(
                    &state,
                    move |config| config.dictation.record_recent_translate(&tag),
                    cx,
                )
            });
            let _ = save.await;
        }));
    }

    /// The delivery commit point: from here Esc is disarmed and the result
    /// settles exactly once.
    fn complete(
        &mut self,
        serial: u64,
        entry: DictationEntry,
        corrected_copy: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let config = self.config(cx).clone();
        let Some(session) = self
            .session
            .as_mut()
            .filter(|s| s.serial == serial && s.is_active())
        else {
            return;
        };
        self.fresh = Some(entry.id.clone());
        session.spelling = None;
        if self.shortcut_interrupted {
            self.interrupted(serial, entry.id, true, cx);
            return;
        }
        session.delivering = true;
        session.writing();
        let test = session.is_test();
        let literal = session.literal;
        let copying_correction = corrected_copy.is_some();
        let copy_only = session.review_copy_only || copying_correction;
        let target = session.target.take();
        self.sync_cancel_hotkey();
        if entry.rewrite_review.is_some() {
            self.fail(Failure::ReviewRewrite, cx);
            return;
        }
        if let DictationDeliveryRecord::SavedOnly {
            reason: Some(reason),
        } = &entry.outcome
            && !(test && reason == broscribe_core::dictation::DICTATION_TARGET_BLOCKED)
        {
            self.fail(Failure::KeptInRecent, cx);
            return;
        }
        if test {
            self.settle(Phase::Done(Done::Saved), cx);
            return;
        }
        // Paste and Return only into the app found in front at the start,
        // never into BroScribe itself or an app we could not identify.
        let external = target
            .as_ref()
            .is_some_and(|target| target.pid != std::process::id());
        let requested_paste = !copy_only && config.after_action == DictationAfterAction::Paste;
        let paste = requested_paste && external;
        let options = DeliveryOptions {
            paste,
            keep_clipboard: !copy_only && config.keep_clipboard,
            trailing_space: !copy_only && !literal && config.trailing_space,
            press_enter: paste && config.press_enter,
            expected_target: target,
        };
        let output = self.platform.output.clone();
        let text = corrected_copy.unwrap_or(entry.text);
        let store = self.store();
        #[cfg(test)]
        let hold = self.delivery_hold.take();
        let delivery = cx.background_spawn(async move {
            #[cfg(test)]
            if let Some(hold) = hold {
                let _ = hold.await;
            }
            let (phase, record) = match output.deliver(&text, &options) {
                Ok(DeliveryOutcome::Pasted) => {
                    (Phase::Done(Done::Pasted), DictationDeliveryRecord::Pasted)
                }
                Ok(DeliveryOutcome::Copied(reason)) => {
                    // The platform sees paste=false for three different intentions.
                    let code = match reason {
                        CopyReason::CopyOnlyMode | CopyReason::Unsupported if !requested_paste => {
                            "copy_only"
                        }
                        CopyReason::CopyOnlyMode if options.expected_target.is_none() => {
                            "target_unknown"
                        }
                        CopyReason::CopyOnlyMode => "internal_target",
                        CopyReason::TargetChanged => "target_changed",
                        CopyReason::PermissionMissing => "permission_missing",
                        CopyReason::ElevatedTarget => "elevated_target",
                        CopyReason::PasteUnavailable => "paste_unavailable",
                        CopyReason::Unsupported => "unsupported",
                    };
                    (
                        Phase::Done(Done::Copied(code)),
                        DictationDeliveryRecord::Copied {
                            reason: Some(code.into()),
                        },
                    )
                }
                Ok(DeliveryOutcome::SavedOnlySecureField) => (
                    Phase::Done(Done::Protected),
                    DictationDeliveryRecord::SavedOnly {
                        reason: Some("secure_field".into()),
                    },
                ),
                Err(error) => {
                    tracing::warn!(code = error.code(), "delivering dictation text");
                    (
                        Phase::Failed(Failure::Delivery),
                        DictationDeliveryRecord::SavedOnly {
                            reason: Some("delivery_failed".into()),
                        },
                    )
                }
            };
            // The corrected copy is not the text in Recent.
            if !copying_correction && let Err(error) = store.record_delivery(&entry.id, record) {
                tracing::warn!(code = error.code(), "recording dictation delivery");
            }
            phase
        });
        cx.spawn(async move |this, cx| {
            let phase = delivery.await;
            let _ = this.update(cx, |this, cx| {
                if this.session.as_ref().is_none_or(|s| s.serial != serial) {
                    return;
                }
                if let Phase::Failed(failure) = phase {
                    this.last_failure = Some(failure);
                } else if phase == Phase::Done(Done::Copied("permission_missing")) {
                    // A grant can change while the Dictation tab is in the background.
                    this.permissions = this.platform.monitor.permissions();
                }
                this.settle(phase, cx);
            });
        })
        .detach();
        cx.notify();
    }

    /// Only promise a result when the agent saved it and it is still there.
    /// Updating the reason never recreates an expired or removed entry.
    fn interrupted(
        &mut self,
        serial: u64,
        id: DictationId,
        shortcut: bool,
        cx: &mut Context<Self>,
    ) {
        if let Some(session) = self.session.as_mut() {
            session.delivering = true;
            session.writing();
        }
        self.sync_cancel_hotkey();
        let store = self.store();
        let saved = cx.background_spawn(async move {
            if shortcut
                && let Err(error) = store.record_delivery(
                    &id,
                    DictationDeliveryRecord::SavedOnly {
                        reason: Some("shortcut_interrupted".into()),
                    },
                )
            {
                tracing::warn!(code = error.code(), "recording interrupted dictation");
            }
            store.get(&id)
        });
        cx.spawn(async move |this, cx| {
            let saved = matches!(saved.await, Ok(Some(_)));
            let _ = this.update(cx, |this, cx| {
                if this.session.as_ref().is_some_and(|s| s.serial == serial) {
                    this.fail(
                        match (shortcut, saved) {
                            (true, true) => Failure::ShortcutSaved,
                            (true, false) => Failure::ShortcutInterrupted,
                            (false, true) => Failure::Meeting,
                            (false, false) => Failure::MeetingStopped,
                        },
                        cx,
                    );
                }
            });
        })
        .detach();
        cx.notify();
    }

    fn fail(&mut self, failure: Failure, cx: &mut Context<Self>) {
        if self.is_active() {
            self.last_failure = Some(failure);
            self.settle(Phase::Failed(failure), cx);
        }
    }

    /// Show the outcome and play the stop chime once. Only ordinary
    /// dictations can change Recent.
    fn settle(&mut self, phase: Phase, cx: &mut Context<Self>) {
        let Some(session) = self.session.as_mut().filter(|s| s.is_active()) else {
            return;
        };
        session.phase = phase;
        session.visual_capture = None;
        session.spelling = None;
        session.delivering = false;
        session.languages_open = false;
        session.picker_has_focus = false;
        session.level = 0;
        let temporary = matches!(session.origin, Origin::Temporary(_));
        if temporary {
            session.partial.clear();
        }
        let serial = session.serial;
        self.sync_cancel_hotkey();
        let config = self.config(cx);
        if config.sound_enabled {
            // The agent restored system audio before reporting the end.
            let _ = self.play_cue(config.sound_name, Cue::Stop);
        }
        if !temporary {
            self.refresh_recents(cx);
        }
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(RESULT_HOLD).await;
            let _ = this.update(cx, |this, cx| {
                if this
                    .session
                    .as_ref()
                    .is_some_and(|s| s.serial == serial && !s.is_active())
                {
                    this.end(cx);
                }
            });
        })
        .detach();
    }

    fn end(&mut self, cx: &mut Context<Self>) {
        // Dropping the session drops its command channel: a connection still
        // open cancels its capture.
        self.session = None;
        self.sync_cancel_hotkey();
        self.close_popup(cx);
        cx.notify();
    }

    /// Closes the popup after the current update: the popup's own click
    /// handlers may be what got us here, and its window is busy until then.
    fn close_popup(&mut self, cx: &mut Context<Self>) {
        if let Some(popup) = self.popup.take() {
            cx.defer(move |cx| popup.close(cx));
        }
    }

    /// Starts a chime; its completion signal and length, `None` without
    /// sound output.
    fn play_cue(
        &self,
        sound: broscribe_core::dictation_config::DictationSound,
        cue: Cue,
    ) -> Option<(broscribe_platform::CueDone, Duration)> {
        let samples = chime::samples(sound, cue);
        let length = chime::length(&samples);
        // No sound output: dictation goes on silently.
        self.platform
            .cues
            .play(samples, chime::SAMPLE_RATE)
            .ok()
            .map(|done| (done, length))
    }

    // ---------------------------------------------------------------------
    // Recent and the dictation worker
    // ---------------------------------------------------------------------

    fn store(&self) -> DictationStore {
        DictationStore::new(&self.data_dir)
    }

    /// Publish a confirmed edit before another refresh can supersede its
    /// readback. Never revive a removed row or overwrite a newer revision.
    pub(crate) fn retry_saved(
        &mut self,
        before: &DictationEntry,
        saved: DictationEntry,
        cx: &mut Context<Self>,
    ) {
        if let Some(row) = self.recents.iter_mut().flatten().find(|row| *row == before) {
            *row = saved;
            self.recents_revision += 1;
            cx.notify();
        }
    }

    /// Reads Recent from the profile's files (works without the agent).
    pub fn refresh_recents(&mut self, cx: &mut Context<Self>) {
        self.recents_generation += 1;
        let generation = self.recents_generation;
        let store = self.store();
        let read = cx.background_spawn(async move {
            store.list().map(|entries| {
                let candidates = store.replay_candidates(&entries);
                (entries, candidates)
            })
        });
        cx.spawn(async move |this, cx| {
            let result = read.await;
            let _ = this.update(cx, |this, cx| {
                if this.recents_generation != generation {
                    return;
                }
                match result {
                    Ok((mut entries, candidates)) => {
                        entries.truncate(RECENTS_CAP);
                        if this.recents() != Some(&entries) || this.replay_candidates != candidates
                        {
                            this.recents_revision += 1;
                        }
                        this.replay_candidates = candidates;
                        this.recents = Some(entries);
                        this.recents_failure = None;
                    }
                    Err(error) => {
                        tracing::warn!(code = error.code(), "reading dictation Recent");
                        this.replay_candidates.clear();
                        this.recents = None;
                        this.recents_failure = Some(match error {
                            broscribe_core::Error::Schema(_) => RecentsFailure::Damaged,
                            _ => RecentsFailure::Unavailable,
                        });
                    }
                }
                if let Some((playing_id, _)) = &this.playing {
                    let still_playable = this.recents.as_ref().is_some_and(|entries| {
                        entries
                            .iter()
                            .any(|entry| entry.id == *playing_id && entry.audio_file.is_some())
                    });
                    if !still_playable {
                        this.stop_recent(cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn remove_recent(&mut self, id: DictationId, cx: &mut Context<Self>) {
        if self.playing().is_some_and(|playing| *playing == id) {
            self.stop_recent(cx);
        }
        self.recent_issue = None;
        let store = self.store();
        if let Some(recents) = &mut self.recents {
            recents.retain(|entry| entry.id != id);
            self.recents_revision += 1;
            cx.notify();
        }
        let remove = cx.background_spawn(async move { store.remove(&id) });
        cx.spawn(async move |this, cx| {
            let result = remove.await;
            let _ = this.update(cx, |this, cx| {
                if let Err(error) = result {
                    tracing::warn!(code = error.code(), "removing a dictation");
                    this.recent_issue = Some(RecentIssue::Remove);
                }
                this.refresh_recents(cx);
            });
        })
        .detach();
    }

    /// Clears Recent and any kept audio. For a `damaged` history, `false` when
    /// it can be read after all: then nothing is cleared.
    pub fn clear_recents(
        &mut self,
        damaged: bool,
        cx: &mut Context<Self>,
    ) -> Task<broscribe_core::Result<bool>> {
        self.stop_recent(cx);
        let store = self.store();
        let clear = cx.background_spawn(async move {
            if damaged {
                store.clear_damaged()
            } else {
                store.clear().map(|_| true)
            }
        });
        cx.spawn(async move |this, cx| {
            let result = clear.await;
            let _ = this.update(cx, |this, cx| {
                this.fresh = None;
                this.refresh_recents(cx);
            });
            result
        })
    }

    /// Applies a tightened history or audio setting now instead of at the
    /// agent's next sweep, or with `orphans_only` deletes just the audio no
    /// dictation names; the number of files removed. It runs under the store
    /// lock with the list and policy saved by then and never touches a clip
    /// being recorded.
    pub fn clean_up_recents(
        &mut self,
        orphans_only: bool,
        cx: &mut Context<Self>,
    ) -> Task<broscribe_core::Result<usize>> {
        let store = self.store();
        let prune = cx.background_spawn(async move {
            if orphans_only {
                store.sweep_orphans()
            } else {
                store.prune_retained(chrono::Local::now().fixed_offset())
            }
        });
        cx.spawn(async move |this, cx| {
            let result = prune.await;
            if let Err(error) = &result {
                tracing::warn!(code = error.code(), "cleaning up dictation Recent");
            }
            let _ = this.update(cx, |this, cx| this.refresh_recents(cx));
            result
        })
    }

    /// Loads the speech model ahead of the first dictation.
    pub fn warm_up(&self, cx: &App) {
        let link = self.platform.link.clone();
        cx.background_spawn(async move {
            if let Err(error) = link.call(Call::DictationWarmup) {
                tracing::debug!(code = %error.code, "dictation warmup");
            }
        })
        .detach();
    }

    /// Frees the speech model now (after a running dictation finishes).
    pub fn unload(&self, cx: &App) -> Task<Result<serde_json::Value, IpcError>> {
        let link = self.platform.link.clone();
        cx.background_spawn(async move { link.call(Call::DictationUnload) })
    }

    /// Plays a recent dictation's kept audio through the app's player.
    pub fn play_recent(&mut self, entry: &DictationEntry, cx: &mut Context<Self>) {
        self.stop_recent(cx);
        self.recent_issue = None;
        let Some(state) = self.state.upgrade() else {
            return;
        };
        let path = match self.store().audio_path(entry) {
            Ok(Some(path)) => path,
            Ok(None) | Err(_) => {
                self.recent_issue = Some(RecentIssue::Play);
                cx.notify();
                return;
            }
        };
        let prepared = state.update(cx, |state, _| {
            let owner = state.claim_player();
            match state
                .player_owned(owner)
                .map(|player| player.prepare(&path))
            {
                Some(Ok(preparation)) => Some((owner, preparation)),
                _ => {
                    state.release_player(owner);
                    None
                }
            }
        });
        let Some((owner, preparation)) = prepared else {
            self.recent_issue = Some(RecentIssue::Play);
            cx.notify();
            return;
        };
        let id = entry.id.clone();
        self.playing = Some((id.clone(), owner));
        cx.notify();
        let run = cx.background_spawn(async move { preparation.run() });
        cx.spawn(async move |this, cx| {
            enum PlayStart {
                Started,
                Lost,
                Failed,
            }
            let prepared = run.await;
            let outcome =
                state.update(cx, |state, _| match (prepared, state.player_owned(owner)) {
                    (Ok(prepared), Some(player)) => match player
                        .set_rate_for_start(1.0)
                        .and_then(|()| player.play_prepared(prepared, 0.0, None))
                    {
                        Ok(()) => PlayStart::Started,
                        Err(error) => {
                            tracing::warn!(code = error.code(), "playing dictation audio");
                            PlayStart::Failed
                        }
                    },
                    // Stopped or replaced meanwhile: not a failure.
                    (_, None) => PlayStart::Lost,
                    (Err(error), Some(_)) => {
                        tracing::warn!(code = error.code(), "preparing dictation audio");
                        PlayStart::Failed
                    }
                });
            match outcome {
                PlayStart::Failed => {
                    let _ = this.update(cx, |this, cx| {
                        if this.playing.as_ref().is_some_and(|(_, o)| *o == owner) {
                            this.stop_recent(cx);
                            this.recent_issue = Some(RecentIssue::Play);
                            cx.notify();
                        }
                    });
                    return;
                }
                PlayStart::Lost => {
                    let _ = this.update(cx, |this, cx| {
                        if this.playing.as_ref().is_some_and(|(_, o)| *o == owner) {
                            this.playing = None;
                            cx.notify();
                        }
                    });
                    return;
                }
                PlayStart::Started => {}
            }
            // Poll only while this row still owns the player, settling Stop
            // back to Play on EOF, ownership loss, or late playback failure.
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(250))
                    .await;
                let keep_going = this.update(cx, |this, cx| {
                    if !this.playing.as_ref().is_some_and(|(_, o)| *o == owner) {
                        return false;
                    }
                    let polled = state.update(cx, |s, _| s.player_owned(owner).map(|p| p.poll()));
                    match polled {
                        Some(
                            broscribe_platform::PlayerState::Loading { .. }
                            | broscribe_platform::PlayerState::Playing { .. }
                            | broscribe_platform::PlayerState::Paused { .. },
                        ) => true,
                        Some(broscribe_platform::PlayerState::Failed { .. }) => {
                            this.stop_recent(cx);
                            this.recent_issue = Some(RecentIssue::Play);
                            cx.notify();
                            false
                        }
                        Some(
                            broscribe_platform::PlayerState::Finished { .. }
                            | broscribe_platform::PlayerState::Stopped,
                        ) => {
                            this.stop_recent(cx);
                            false
                        }
                        None => {
                            this.playing = None;
                            cx.notify();
                            false
                        }
                    }
                });
                if !matches!(keep_going, Ok(true)) {
                    break;
                }
            }
        })
        .detach();
    }

    /// Stops a recent dictation's audio, if one plays.
    pub fn stop_recent(&mut self, cx: &mut Context<Self>) {
        let Some((_, owner)) = self.playing.take() else {
            return;
        };
        if let Some(state) = self.state.upgrade() {
            state.update(cx, |state, _| state.release_player(owner));
        }
        cx.notify();
    }
}

/// Maps the agent's 0–1 level onto the popup's steps; quiet input is flat.
pub fn quantize(level: f32) -> u8 {
    if !level.is_finite() || level <= 0.02 {
        return 0;
    }
    (level.clamp(0.0, 1.0) * f32::from(LEVEL_STEPS)).ceil() as u8
}

#[cfg(test)]
mod tests;
