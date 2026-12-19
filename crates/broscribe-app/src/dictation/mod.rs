//! Desktop dictation (design §3.2): the global shortcuts, the private agent
//! connection that owns each capture, text delivery, chimes and the popup.
//!
//! One controller runs per app, in a normal launch and in an accessory
//! (menu-bar-only) launch alike, so the shortcuts work while BroScribe is in
//! the background. It registers only the enabled shortcuts and never sees
//! other keys: the platform monitor reports shortcut actions only.

pub mod chime;
pub mod link;
pub mod shortcuts;

use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use broscribe_core::dictation::{
    DictationDeliveryRecord, DictationEntry, DictationId, DictationStore,
};
use broscribe_core::dictation_config::{DictationAfterAction, DictationConfig, DictationPopupMode};
use broscribe_ipc::dictation::{DictationEvent, DictationMode, DictationStart, DictationState};
use broscribe_ipc::{Call, IpcError};
use broscribe_platform::overlay::{OverlayCapability, RecordingOverlay};
use broscribe_platform::{
    CuePlayer, DeliveryOptions, DeliveryOutcome, DictationOutput, GlobalHotkeyMonitor,
    HostPlatform, HotkeyAction, HotkeyBindings, HotkeyCallback, HotkeyCapabilities, HotkeyKind,
    HotkeyPermissions, HotkeyRegistrationIssue, HotkeySubscription, PermissionState, TargetApp,
};
use futures::StreamExt as _;
use futures::channel::mpsc;
use gpui::{App, AppContext as _, Context, Entity, Subscription, Task};

use self::chime::Cue;
use self::link::{DictationLink, LinkCommand, LinkEvent, LinkSession};
use crate::state::AppState;

/// What a dictation started from the app itself saves as its target, so
/// Recents can say where it came from. Nothing is pasted into BroScribe.
pub const TEST_TARGET: &str = "BroScribe";
/// Audio level steps the popup draws; levels between steps repaint nothing.
pub const LEVEL_STEPS: u8 = 6;
/// How long a finished dictation's result stays in the popup.
const RESULT_HOLD: Duration = Duration::from_millis(1600);
/// The longest recents list the app reads (`history_max` tops out at 100).
const RECENTS_CAP: usize = 100;

/// The platform services dictation uses, injected so tests use fakes.
pub struct DictationPlatform {
    pub monitor: Box<dyn GlobalHotkeyMonitor>,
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
    Shortcut(DictationMode),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Done {
    Pasted,
    Copied,
    /// Kept in Recent only: a test, or a password field.
    Saved,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    /// Nothing was heard.
    NoSound,
    Microphone,
    Agent,
    /// A meeting recording took the microphone.
    Meeting,
    /// Processing failed; the text heard so far is in Recent.
    KeptInRecent,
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

pub struct Session {
    serial: u64,
    pub origin: Origin,
    target: Option<TargetApp>,
    pub phase: Phase,
    /// The latest preview of what was said.
    pub partial: String,
    /// The audio level in `0..=LEVEL_STEPS`.
    pub level: u8,
    /// The translation target, `None` to keep the spoken language.
    pub translate: Option<String>,
    pub languages_open: bool,
    commands: Option<mpsc::UnboundedSender<LinkCommand>>,
    started: bool,
    finish_requested: bool,
    cancel_requested: bool,
}

impl Session {
    pub fn is_active(&self) -> bool {
        matches!(
            self.phase,
            Phase::Arming | Phase::Listening | Phase::Writing
        )
    }

    pub fn is_test(&self) -> bool {
        self.origin == Origin::Test
    }

    fn send(&self, command: LinkCommand) {
        if let Some(commands) = &self.commands {
            let _ = commands.unbounded_send(command);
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
    ShortcutTaken(shortcuts::Shortcut),
}

pub struct DictationController {
    state: Entity<AppState>,
    platform: DictationPlatform,
    hotkeys: Option<Box<dyn HotkeySubscription>>,
    registered: Option<HotkeyBindings>,
    hotkey_issues: Vec<HotkeyRegistrationIssue>,
    hotkeys_unavailable: bool,
    hotkey_tx: mpsc::UnboundedSender<HotkeyAction>,
    permissions: HotkeyPermissions,
    capabilities: HotkeyCapabilities,
    session: Option<Session>,
    serial: u64,
    last_failure: Option<Failure>,
    recents: Option<Vec<DictationEntry>>,
    recents_failed: bool,
    recents_generation: u64,
    fresh: Option<DictationId>,
    popup: Option<crate::views::dictation::popup::PopupWindow>,
    player_owner: Option<u64>,
    _watch: Subscription,
    _hotkey_loop: Task<()>,
}

impl DictationController {
    pub fn new(
        state: Entity<AppState>,
        platform: DictationPlatform,
        cx: &mut Context<Self>,
    ) -> Self {
        let (hotkey_tx, mut actions) = mpsc::unbounded::<HotkeyAction>();
        let hotkey_loop = cx.spawn(async move |this, cx| {
            while let Some(action) = actions.next().await {
                if this.update(cx, |this, cx| this.hotkey(action, cx)).is_err() {
                    break;
                }
            }
        });
        let watch = cx.observe(&state, |this, _, cx| this.sync_shortcuts(cx));
        let mut this = Self {
            permissions: platform.monitor.permissions(),
            capabilities: platform.monitor.capabilities(),
            state,
            platform,
            hotkeys: None,
            registered: None,
            hotkey_issues: Vec::new(),
            hotkeys_unavailable: false,
            hotkey_tx,
            session: None,
            serial: 0,
            last_failure: None,
            recents: None,
            recents_failed: false,
            recents_generation: 0,
            fresh: None,
            popup: None,
            player_owner: None,
            _watch: watch,
            _hotkey_loop: hotkey_loop,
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
        self.state.read(cx).config()
    }

    pub fn host(&self) -> HostPlatform {
        self.platform.host
    }

    pub fn session(&self) -> Option<&Session> {
        self.session.as_ref()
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

    pub fn recents_failed(&self) -> bool {
        self.recents_failed
    }

    /// The entry the last dictation saved, highlighted in Recent.
    pub fn fresh(&self) -> Option<&DictationId> {
        self.fresh.as_ref()
    }

    // ---------------------------------------------------------------------
    // Shortcuts
    // ---------------------------------------------------------------------

    /// Registers exactly the enabled shortcuts, and none when all are off.
    fn sync_shortcuts(&mut self, cx: &mut Context<Self>) {
        let wanted = shortcuts::bindings(self.config(cx), self.platform.host);
        if self.registered == Some(wanted) {
            return;
        }
        self.registered = Some(wanted);
        self.hotkey_issues.clear();
        if wanted == HotkeyBindings::default() {
            // Dropping the subscription releases every registration.
            self.hotkeys = None;
            self.hotkeys_unavailable = false;
            cx.notify();
            return;
        }
        let report = match &self.hotkeys {
            Some(hotkeys) => hotkeys.set_bindings(wanted),
            None => {
                let actions = self.hotkey_tx.clone();
                let callback: HotkeyCallback = Arc::new(move |action| {
                    let _ = actions.unbounded_send(action);
                });
                self.platform
                    .monitor
                    .start(wanted, callback)
                    .map(|(hotkeys, report)| {
                        self.hotkeys = Some(hotkeys);
                        report
                    })
            }
        };
        match report {
            Ok(report) => {
                self.hotkeys_unavailable = false;
                self.hotkey_issues = report.failed;
            }
            Err(error) => {
                tracing::warn!(code = error.code(), "dictation shortcuts unavailable");
                self.hotkeys_unavailable = true;
            }
        }
        // A new registration starts with Escape inactive.
        if self.is_active() {
            self.set_cancel_active(true);
        }
        self.permissions = self.platform.monitor.permissions();
        cx.notify();
    }

    fn set_cancel_active(&self, active: bool) {
        if let Some(hotkeys) = &self.hotkeys
            && let Err(error) = hotkeys.set_cancel_active(active)
        {
            tracing::warn!(code = error.code(), "dictation Escape shortcut");
        }
    }

    /// Re-reads permissions without prompting (when a dictation view opens).
    pub fn refresh_permissions(&mut self, cx: &mut Context<Self>) {
        let permissions = self.platform.monitor.permissions();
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
        if self
            .state
            .read(cx)
            .daemon()
            .is_some_and(|daemon| !daemon.read(cx).connected)
        {
            notices.push(Notice::Agent);
        }
        if config.hold_enabled
            && self.capabilities.requires_input_monitoring
            && missing(self.permissions.input_monitoring)
        {
            notices.push(Notice::InputMonitoring);
        }
        if config.after_action == DictationAfterAction::Paste
            && self.capabilities.requires_accessibility_for_paste
            && missing(self.permissions.accessibility)
        {
            notices.push(Notice::Accessibility);
        }
        if self.last_failure == Some(Failure::Microphone) {
            notices.push(Notice::Microphone);
        }
        if self.hotkeys_unavailable && shortcuts::any_enabled(config) {
            notices.push(Notice::ShortcutsUnavailable);
        }
        for issue in &self.hotkey_issues {
            notices.push(Notice::ShortcutTaken(match issue.kind {
                HotkeyKind::Hold => shortcuts::Shortcut::Hold,
                HotkeyKind::Toggle => shortcuts::Shortcut::Toggle,
                HotkeyKind::AiToggle => shortcuts::Shortcut::Ai,
            }));
        }
        notices
    }

    fn hotkey(&mut self, action: HotkeyAction, cx: &mut Context<Self>) {
        let active = self
            .session
            .as_ref()
            .filter(|s| s.is_active())
            .map(|s| s.origin);
        match (action, active) {
            (HotkeyAction::HoldDown, None) => {
                self.start(Origin::Shortcut(DictationMode::Hold), cx);
            }
            (HotkeyAction::HoldUp, Some(Origin::Shortcut(DictationMode::Hold))) => {
                self.finish(cx);
            }
            (HotkeyAction::Toggle, None) => {
                self.start(Origin::Shortcut(DictationMode::Toggle), cx);
            }
            (HotkeyAction::AiToggle, None) => {
                self.start(Origin::Shortcut(DictationMode::Ai), cx);
            }
            (HotkeyAction::Toggle | HotkeyAction::AiToggle, Some(origin))
                if origin != Origin::Shortcut(DictationMode::Hold) =>
            {
                self.finish(cx);
            }
            (HotkeyAction::Cancel, Some(_)) => self.escape(cx),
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
        if self.is_active() {
            return;
        }
        // The target is the app in front now, before anything of ours shows.
        let target = match origin {
            Origin::Test => None,
            Origin::Shortcut(_) => self.platform.output.capture_target().ok(),
        };
        let config = self.config(cx).clone();
        let mode = match origin {
            Origin::Test => DictationMode::Toggle,
            Origin::Shortcut(mode) => mode,
        };
        self.serial += 1;
        let serial = self.serial;
        let translate = config.translation_target().map(str::to_owned);
        let target_app = match origin {
            Origin::Test => Some(TEST_TARGET.to_owned()),
            Origin::Shortcut(_) => target.as_ref().map(|target| target.app_name.clone()),
        };
        self.session = Some(Session {
            serial,
            origin,
            target,
            phase: Phase::Arming,
            partial: String::new(),
            level: 0,
            translate: translate.clone(),
            languages_open: false,
            commands: None,
            started: false,
            finish_requested: false,
            cancel_requested: false,
        });
        self.last_failure = None;
        self.close_popup(cx);
        if config.popup != DictationPopupMode::None && self.popup_supported() {
            self.popup = crate::views::dictation::popup::open(cx.entity(), cx);
        }
        // The start chime plays before the agent mutes system audio.
        let wait = if config.sound_enabled {
            self.play_cue(config.sound_name, Cue::Start)
        } else {
            Duration::ZERO
        };
        let params = DictationStart {
            mode,
            target_app: target_app.filter(|app| !app.trim().is_empty() && app.len() <= 512),
            emit_partials: config.popup == DictationPopupMode::WithText,
            ai_rewrite: mode == DictationMode::Ai,
            translate_to: translate,
        };
        cx.notify();
        if wait.is_zero() {
            self.open_link(serial, params, cx);
        } else {
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(wait).await;
                let _ = this.update(cx, |this, cx| this.open_link(serial, params, cx));
            })
            .detach();
        }
    }

    fn open_link(&mut self, serial: u64, params: DictationStart, cx: &mut Context<Self>) {
        let Some(session) = self.session.as_mut().filter(|s| s.serial == serial) else {
            return;
        };
        if session.cancel_requested || session.finish_requested {
            // Let go before the microphone opened: nothing to write.
            self.end(cx);
            return;
        }
        let LinkSession {
            mut events,
            commands,
        } = self.platform.link.start(params);
        session.commands = Some(commands);
        cx.spawn(async move |this, cx| {
            while let Some(event) = events.next().await {
                let closed = matches!(event, LinkEvent::Closed(_));
                if this
                    .update(cx, |this, cx| this.link_event(serial, event, cx))
                    .is_err()
                    || closed
                {
                    break;
                }
            }
        })
        .detach();
    }

    fn link_event(&mut self, serial: u64, event: LinkEvent, cx: &mut Context<Self>) {
        let Some(session) = self.session.as_mut().filter(|s| s.serial == serial) else {
            return;
        };
        match event {
            LinkEvent::Started(_) => {
                session.started = true;
                if session.cancel_requested {
                    session.send(LinkCommand::Cancel);
                    return;
                }
                session.phase = Phase::Listening;
                if session.finish_requested {
                    session.send(LinkCommand::Finish);
                }
                self.set_cancel_active(true);
            }
            LinkEvent::Dictation(DictationEvent::Level { level, .. }) => {
                let step = quantize(level);
                if step == session.level || session.phase != Phase::Listening {
                    return;
                }
                session.level = step;
            }
            LinkEvent::Dictation(DictationEvent::Partial { text, .. }) => {
                if session.phase != Phase::Listening {
                    return;
                }
                session.partial = text;
            }
            LinkEvent::Dictation(DictationEvent::Processing { .. }) => {
                session.phase = Phase::Writing;
                session.level = 0;
                session.languages_open = false;
            }
            LinkEvent::Dictation(DictationEvent::Completed { entry, .. }) => {
                self.complete(serial, *entry, cx);
                return;
            }
            LinkEvent::Dictation(DictationEvent::Failed { code, .. }) => {
                let failure = match code.as_str() {
                    "dictation_microphone" => Failure::Microphone,
                    _ => Failure::Failed,
                };
                self.fail(failure, cx);
                return;
            }
            LinkEvent::Dictation(DictationEvent::Preempted { .. }) => {
                self.fail(Failure::Meeting, cx);
                return;
            }
            LinkEvent::Dictation(DictationEvent::Cancelled { .. }) => {
                if session.cancel_requested {
                    self.end(cx);
                } else {
                    // Finished with nothing recognised.
                    self.fail(Failure::NoSound, cx);
                }
                return;
            }
            LinkEvent::Closed(error) => {
                if !session.is_active() {
                    return;
                }
                if session.cancel_requested {
                    self.end(cx);
                    return;
                }
                let failure = match error.as_ref().map(|e| e.code.as_str()) {
                    Some(
                        crate::daemon::AGENT_UNREACHABLE | crate::daemon::AGENT_NOT_OPERATIONAL,
                    ) => Failure::Agent,
                    Some("dictation_microphone") => Failure::Microphone,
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
        let Some(session) = self.session.as_mut().filter(|s| s.is_active()) else {
            return;
        };
        if session.finish_requested {
            return;
        }
        session.finish_requested = true;
        if session.started {
            session.send(LinkCommand::Finish);
        } else if session.commands.is_none() {
            // Still in the start chime: nothing was captured.
            self.end(cx);
        }
    }

    /// Esc: closes the language list first, then cancels.
    pub fn escape(&mut self, cx: &mut Context<Self>) {
        if self.session.as_ref().is_some_and(|s| s.languages_open) {
            self.set_languages_open(false, cx);
        } else {
            self.cancel(cx);
        }
    }

    /// Drops what was said; nothing is written or pasted.
    pub fn cancel(&mut self, cx: &mut Context<Self>) {
        let Some(session) = self.session.as_mut() else {
            return;
        };
        if !session.is_active() {
            self.end(cx);
            return;
        }
        session.cancel_requested = true;
        if session.started {
            session.send(LinkCommand::Cancel);
            // Gone from view at once; the agent confirms in the background.
            self.set_cancel_active(false);
            self.close_popup(cx);
            cx.notify();
        } else if session.commands.is_none() {
            self.end(cx);
        }
    }

    /// Opens or closes the popup's language list. While it is open, Esc
    /// belongs to the list, so the global Escape shortcut is released.
    pub fn set_languages_open(&mut self, open: bool, cx: &mut Context<Self>) {
        let Some(session) = self.session.as_mut().filter(|s| s.is_active()) else {
            return;
        };
        let open = open && session.phase != Phase::Writing;
        if session.languages_open == open {
            return;
        }
        session.languages_open = open;
        self.set_cancel_active(!open);
        cx.notify();
    }

    /// Picks a translation target for this dictation (`None`: don't
    /// translate) and remembers it as the latest one used.
    pub fn set_translate(&mut self, target: Option<String>, cx: &mut Context<Self>) {
        let Some(session) = self.session.as_mut().filter(|s| s.is_active()) else {
            return;
        };
        session.translate.clone_from(&target);
        session.send(LinkCommand::Translate(target.clone()));
        self.set_languages_open(false, cx);
        if let Some(tag) = target {
            let save = crate::views::settings::update_config(
                &self.state,
                move |config| config.dictation.record_recent_translate(&tag),
                cx,
            );
            cx.background_spawn(async move {
                let _ = save.await;
            })
            .detach();
        }
        cx.notify();
    }

    fn complete(&mut self, serial: u64, entry: DictationEntry, cx: &mut Context<Self>) {
        let config = self.config(cx).clone();
        let Some(session) = self.session.as_mut().filter(|s| s.serial == serial) else {
            return;
        };
        self.fresh = Some(entry.id.clone());
        if matches!(
            entry.outcome,
            DictationDeliveryRecord::SavedOnly { reason: Some(_) }
        ) {
            self.fail(Failure::KeptInRecent, cx);
            return;
        }
        if session.is_test() {
            self.settle(Phase::Done(Done::Saved), cx);
            return;
        }
        let target = session.target.clone();
        // Never synthesize a paste or Return into BroScribe itself.
        let ours = target
            .as_ref()
            .is_some_and(|target| target.pid == std::process::id());
        let paste = config.after_action == DictationAfterAction::Paste && !ours;
        let options = DeliveryOptions {
            paste,
            keep_clipboard: config.keep_clipboard,
            trailing_space: config.trailing_space,
            press_enter: config.press_enter && paste,
            expected_target: target,
        };
        session.phase = Phase::Writing;
        let output = self.platform.output.clone();
        let text = entry.text;
        let delivery = cx.background_spawn(async move { output.deliver(&text, &options) });
        cx.spawn(async move |this, cx| {
            let outcome = delivery.await;
            let _ = this.update(cx, |this, cx| {
                if this.session.as_ref().is_none_or(|s| s.serial != serial) {
                    return;
                }
                let phase = match outcome {
                    Ok(DeliveryOutcome::Pasted) => Phase::Done(Done::Pasted),
                    Ok(DeliveryOutcome::Copied(_)) => Phase::Done(Done::Copied),
                    Ok(DeliveryOutcome::SavedOnlySecureField) => Phase::Done(Done::Saved),
                    Err(error) => {
                        tracing::warn!(code = error.code(), "delivering dictation text");
                        Phase::Failed(Failure::KeptInRecent)
                    }
                };
                this.settle(phase, cx);
            });
        })
        .detach();
        cx.notify();
    }

    fn fail(&mut self, failure: Failure, cx: &mut Context<Self>) {
        self.last_failure = Some(failure);
        self.settle(Phase::Failed(failure), cx);
    }

    /// A finished dictation: result in the popup, stop chime, fresh Recent.
    fn settle(&mut self, phase: Phase, cx: &mut Context<Self>) {
        let Some(session) = self.session.as_mut() else {
            return;
        };
        session.phase = phase;
        session.languages_open = false;
        session.level = 0;
        let serial = session.serial;
        self.set_cancel_active(false);
        let config = self.config(cx);
        if config.sound_enabled {
            // The agent restored system audio before reporting the end.
            self.play_cue(config.sound_name, Cue::Stop);
        }
        self.refresh_recents(cx);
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
        self.session = None;
        self.set_cancel_active(false);
        self.close_popup(cx);
        cx.notify();
    }

    fn close_popup(&mut self, cx: &mut Context<Self>) {
        if let Some(popup) = self.popup.take() {
            popup.close(cx);
        }
    }

    fn play_cue(
        &self,
        sound: broscribe_core::dictation_config::DictationSound,
        cue: Cue,
    ) -> Duration {
        let samples = chime::samples(sound, cue);
        let length = chime::length(&samples);
        match self.platform.cues.play(samples, chime::SAMPLE_RATE) {
            Ok(()) => length,
            // No sound output: dictation goes on silently.
            Err(_) => Duration::ZERO,
        }
    }

    // ---------------------------------------------------------------------
    // Recent and the dictation worker
    // ---------------------------------------------------------------------

    fn store(&self, cx: &App) -> DictationStore {
        DictationStore::new(&self.state.read(cx).paths().data_dir)
    }

    /// Reads Recent from the profile's files (works without the agent).
    pub fn refresh_recents(&mut self, cx: &mut Context<Self>) {
        self.recents_generation += 1;
        let generation = self.recents_generation;
        let store = self.store(cx);
        let read = cx.background_spawn(async move { store.list() });
        cx.spawn(async move |this, cx| {
            let result = read.await;
            let _ = this.update(cx, |this, cx| {
                if this.recents_generation != generation {
                    return;
                }
                match result {
                    Ok(mut entries) => {
                        entries.truncate(RECENTS_CAP);
                        this.recents = Some(entries);
                        this.recents_failed = false;
                    }
                    Err(error) => {
                        tracing::warn!(code = error.code(), "reading dictation Recent");
                        this.recents_failed = true;
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn remove_recent(&mut self, id: DictationId, cx: &mut Context<Self>) {
        let store = self.store(cx);
        if let Some(recents) = &mut self.recents {
            recents.retain(|entry| entry.id != id);
            cx.notify();
        }
        let remove = cx.background_spawn(async move { store.remove(&id) });
        cx.spawn(async move |this, cx| {
            if let Err(error) = remove.await {
                tracing::warn!(code = error.code(), "removing a dictation");
            }
            let _ = this.update(cx, |this, cx| this.refresh_recents(cx));
        })
        .detach();
    }

    /// Clears Recent and any kept audio; the number removed.
    pub fn clear_recents(&mut self, cx: &mut Context<Self>) -> Task<broscribe_core::Result<usize>> {
        let store = self.store(cx);
        let clear = cx.background_spawn(async move { store.clear() });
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
    /// agent's next sweep, when no dictation is in flight.
    pub fn apply_retention_now(&mut self, cx: &mut Context<Self>) {
        if self.is_active() {
            return;
        }
        let store = self.store(cx);
        let config = self.config(cx).clone();
        let link = self.platform.link.clone();
        let sweep = cx.background_spawn(async move {
            let idle = match link.call(Call::DictationStatus) {
                Ok(value) => {
                    serde_json::from_value::<broscribe_ipc::dictation::DictationStatus>(value)
                        .is_ok_and(|status| status.state == DictationState::Idle)
                }
                // No agent, so nothing is writing scratch audio.
                Err(error) => error.code == crate::daemon::AGENT_UNREACHABLE,
            };
            if idle {
                let now = chrono::Local::now().fixed_offset();
                store
                    .sweep(now, config.history_max, config.keep_audio)
                    .map(drop)
            } else {
                Ok(())
            }
        });
        cx.spawn(async move |this, cx| {
            if let Err(error) = sweep.await {
                tracing::warn!(code = error.code(), "applying dictation retention");
            }
            let _ = this.update(cx, |this, cx| this.refresh_recents(cx));
        })
        .detach();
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
        let store = self.store(cx);
        let Ok(Some(path)) = store.audio_path(entry) else {
            return;
        };
        let prepared = self.state.update(cx, |state, _| {
            let owner = state.claim_player();
            state
                .player_owned(owner)
                .map(|player| player.prepare(&path).map(|prep| (owner, prep)))
        });
        let Some(Ok((owner, preparation))) = prepared else {
            return;
        };
        self.player_owner = Some(owner);
        let run = cx.background_spawn(async move { preparation.run() });
        let state = self.state.clone();
        cx.spawn(async move |_, cx| {
            let Ok(prepared) = run.await else { return };
            state.update(cx, |state, _| {
                if let Some(player) = state.player_owned(owner)
                    && let Err(error) = player.play_prepared(prepared, 0.0, None)
                {
                    tracing::warn!(code = error.code(), "playing dictation audio");
                }
            });
        })
        .detach();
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
