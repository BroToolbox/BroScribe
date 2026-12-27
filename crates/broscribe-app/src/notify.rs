//! Notifications are submitted from GPUI's loop; callbacks only enqueue messages.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use broscribe_core::config::NotificationsSettings;
use broscribe_ipc::{Call, Event, IpcError, NotificationRequest};
use broscribe_platform::Notifier;
use broscribe_platform::system::{
    Notification, NotificationAction, NotificationActionSpec, NotificationDelivery,
    NotificationPreview,
};
use futures::{StreamExt as _, channel::mpsc};
use gpui::{App, AppContext as _, Context, Entity, EventEmitter, Subscription, Task};

mod words;
pub(crate) use words::{localize_notice, prompt_subject, stop_reason_key};

use crate::daemon::{DaemonClient, DaemonEvent};
use crate::i18n::{self, Key, Locale, MenuKey};
use crate::state::AppState;
use crate::ui_state;
use crate::views::update::UpdateNotices;

// These are IPC action identifiers, never the displayed button labels.
pub(crate) const RECORD: &str = "record";
pub(crate) const IGNORE: &str = "ignore";
pub(crate) const OPEN: &str = "open";
const DISMISS: &str = "dismiss";
const BROWSER_CALL_PREFIX: &str = "browser-call-";
const CAPTION_TIP: &str = "caption-tip";
const MENU_REFUSAL_PREFIX: &str = "menu-command-unavailable-";
pub(crate) const GENERATION_PREFIX: &str = "generation-";
const REAUTH_PREFIX: &str = "integration-reauth-";
const MAIN_WINDOW_CLOSED: &str = "window-closed";
const PANEL_CLOSED_WHILE_RECORDING: &str = "still-recording";
const UPDATE_AVAILABLE_PREFIX: &str = "update-available-";

fn is_update_notice(id: &str) -> bool {
    let Some(suffix) = id.strip_prefix(UPDATE_AVAILABLE_PREFIX) else {
        return false;
    };
    let build = if let Some((scope, build)) = suffix.split_once('-') {
        if scope.len() != 64
            || !scope
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return false;
        }
        build
    } else {
        suffix
    };
    build
        .parse::<u64>()
        .is_ok_and(|number| number.to_string() == build)
}

pub(crate) const FINAL_PREFIX: &str = "final-";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FinalMeetingUnavailableReason {
    WrongLibrary,
    Missing,
}

impl FinalMeetingUnavailableReason {
    pub(crate) fn key(self) -> crate::i18n::Key {
        match self {
            Self::WrongLibrary => crate::i18n::Key::NoticeFinalMeetingWrongLibrary,
            Self::Missing => crate::i18n::Key::NoticeFinalMeetingMissing,
        }
    }
}

#[derive(Clone, Debug)]
pub enum NotificationEvent {
    FallbackChanged,
    OpenMainWindow,
    OpenMeeting(String),
    FinalMeetingUnavailable(FinalMeetingUnavailableReason),
    OpenPanel,
    OpenRecording(String),
    OpenLibrary,
    OpenIntegrations(String),
    OpenUpdates,
}

#[derive(Default)]
pub struct FallbackState {
    pub pending: BTreeMap<String, NotificationRequest>,
    pub fallbacks: BTreeMap<String, NotificationRequest>,
    dismissed: BTreeSet<String>,
    local: BTreeSet<String>,
    seen_untracked: BTreeSet<String>,
    prompt_order: Vec<String>,
    opened_prompt: Option<String>,
}
impl FallbackState {
    /// The daemon keeps only actionable notifications (asks, meeting opens,
    /// integration re-auth) in `DaemonState.pending_notifications`. Action-less
    /// notices with no meeting ("Recording stopped", errors) are never in a
    /// snapshot, so they behave like the app's own notices: only the user or
    /// an explicit `NotificationDismissed` removes them.
    pub fn daemon_tracked(request: &NotificationRequest) -> bool {
        !request.actions.is_empty()
            || request.meeting_id.is_some()
            || request.id.starts_with("failed-")
    }
    pub fn reconcile(&mut self, requests: &[NotificationRequest]) -> Vec<String> {
        let ids: BTreeSet<_> = requests.iter().map(|request| request.id.as_str()).collect();
        let stale: Vec<_> = self
            .pending
            .keys()
            .filter(|id| !ids.contains(id.as_str()) && !self.local.contains(id.as_str()))
            .cloned()
            .collect();
        for id in &stale {
            self.dismiss(id);
        }
        self.dismissed.retain(|id| ids.contains(id.as_str()));
        stale
    }
    /// Updates retained pending and fallback notices whose content changed
    /// in a daemon snapshot (for example, when meeting titles are hidden),
    /// without posting a duplicate notification.
    pub fn refresh(&mut self, requests: &[NotificationRequest]) -> bool {
        let mut updated = false;
        for request in requests {
            if let Some(existing) = self.pending.get_mut(&request.id)
                && existing != request
            {
                *existing = request.clone();
                updated = true;
            }
            if let Some(existing) = self.fallbacks.get_mut(&request.id)
                && existing != request
            {
                *existing = request.clone();
                updated = true;
            }
        }
        updated
    }
    pub fn dismiss_locally(&mut self, id: &str) -> bool {
        self.dismissed.insert(id.to_owned());
        self.dismiss(id)
    }
    /// Whether `request` waits for the user's answer about a meeting: the
    /// agent's "Meeting detected" ask, which offers the `record` action the
    /// agent handles for it together with `ignore`. The agent builds that
    /// ask in `ask_notification` (crates/broscribed/src/daemon.rs); keep its
    /// two button ids and these in step. Notices without buttons
    /// ("Recording stopped", the caption tip), notices whose only button
    /// opens something ("Final transcript ready", "Summary ready", "Sign-in
    /// required") and notices with any other button (a retry, a snooze) ask
    /// nothing about a meeting.
    pub fn is_meeting_prompt(request: &NotificationRequest) -> bool {
        request.is_recording_prompt()
    }
    pub fn accepts(request: &NotificationRequest, action: &str) -> bool {
        request.actions.iter().any(|button| button.id == action)
            || (action == OPEN
                && (request.meeting_id.is_some() || request.id.starts_with("failed-")))
    }
    pub fn delivered(
        &mut self,
        request: NotificationRequest,
        delivery: NotificationDelivery,
    ) -> bool {
        if self.dismissed.contains(&request.id) {
            return false;
        }
        let id = request.id.clone();
        if !Self::daemon_tracked(&request) {
            self.local.insert(id.clone());
        }
        if request.is_recording_prompt() && !self.pending.contains_key(&id) {
            self.prompt_order.push(id.clone());
        }
        self.pending.insert(id.clone(), request);
        match delivery {
            NotificationDelivery::Denied => self.denied(&id),
            NotificationDelivery::Delivered => self.fallbacks.remove(&id).is_some(),
            NotificationDelivery::Pending => false,
        }
    }
    pub fn denied(&mut self, id: &str) -> bool {
        // Update offers already have a dismissible banner in the main window.
        if id.starts_with(UPDATE_AVAILABLE_PREFIX) {
            return false;
        }
        if let Some(request) = self.pending.get(id).cloned()
            && self.fallbacks.get(id) != Some(&request)
        {
            if id.starts_with(BROWSER_CALL_PREFIX) {
                self.drop_browser_calls();
            }
            self.fallbacks.insert(id.to_owned(), request);
            true
        } else {
            false
        }
    }
    /// Drops the one card about a browser call, which the next one or a recording ends.
    fn drop_browser_calls(&mut self) -> bool {
        let mut cards = self.fallbacks.keys();
        let card = cards
            .find(|id| id.starts_with(BROWSER_CALL_PREFIX))
            .cloned();
        card.is_some_and(|id| self.dismiss(&id))
    }
    pub fn dismiss(&mut self, id: &str) -> bool {
        self.pending.remove(id);
        self.local.remove(id);
        self.prompt_order.retain(|waiting| waiting != id);
        let opened = self.opened_prompt.as_deref() == Some(id);
        if opened {
            self.opened_prompt = None;
        }
        self.fallbacks.remove(id).is_some() || opened
    }
}

enum UpdateDelivery {
    Saving {
        _task: Task<()>,
    },
    Claimed,
    Pending,
    Finished,
    RetryAfterCheck {
        checked_at: Option<chrono::DateTime<chrono::Utc>>,
    },
}

struct UpdateDeliveryClaim {
    id: String,
    scope: String,
    build: u64,
    delivery: UpdateDelivery,
}

struct DeliveredUpdate {
    scope: String,
    build: u64,
    previous: Option<u64>,
}

/// Only locally authored notices need extra state. The agent supplies
/// its display operands in the original request instead.
enum AppNotice {
    CaptionTip,
    Overlay,
    MenuRefusal { id: String, reason: Key },
    MainClosed(Key),
    ControlsClosed { mac: bool, reopen: Key },
    Generation(Box<crate::generation::GenerationNotice>),
    Update { id: String, version: String },
}

impl AppNotice {
    fn request_in(&self, locale: Locale) -> NotificationRequest {
        let t = |key| i18n::t_in(locale, key);
        let (id, title, body) = match self {
            Self::CaptionTip => (
                CAPTION_TIP,
                words::heading(locale, MenuKey::NotifyCaptionTitle).to_owned(),
                t(Key::NotifyCaptionBody).to_owned(),
            ),
            Self::Overlay => (
                crate::views::panel::OVERLAY_NOTICE_ID,
                words::heading(locale, MenuKey::NotifyOverlayTitle).to_owned(),
                t(Key::NotifyOverlayBody).to_owned(),
            ),
            Self::MenuRefusal { id, reason } => (
                id.as_str(),
                words::heading(locale, MenuKey::NotifyMenuRefusalTitle).to_owned(),
                t(*reason).to_owned(),
            ),
            Self::MainClosed(body) => (
                MAIN_WINDOW_CLOSED,
                t(Key::NotifyMainWindowClosedTitle).to_owned(),
                t(*body).to_owned(),
            ),
            Self::ControlsClosed { mac, reopen } => {
                let instruction = if *reopen == Key::NotifyRecordingControlsClosedReopenWindowMenu {
                    let item = i18n::t_menu_in(locale, MenuKey::MenuRecordingShowControls, true);
                    i18n::fmt_in(locale, *reopen, &[("item", item)])
                } else {
                    t(*reopen).to_owned()
                };
                (
                    PANEL_CLOSED_WHILE_RECORDING,
                    i18n::t_menu_in(locale, MenuKey::NotifyRecordingControlsClosedTitle, *mac)
                        .to_owned(),
                    i18n::fmt_in(
                        locale,
                        Key::NotifyRecordingControlsClosedBody,
                        &[("reopen", &instruction)],
                    ),
                )
            }
            Self::Generation(notice) => return notice.request_in(locale),
            Self::Update { id, version } => (
                id.as_str(),
                i18n::fmt_menu_in(
                    locale,
                    MenuKey::NotifyUpdateAvailableTitle,
                    broscribe_platform_native::NativePlatform::host_platform()
                        == broscribe_platform::HostPlatform::MacOs,
                    &[("version", version)],
                ),
                t(Key::NotifyUpdateAvailableBody).to_owned(),
            ),
        };
        NotificationRequest {
            id: id.to_owned(),
            title,
            body,
            actions: Vec::new(),
            meeting_id: None,
            notice: None,
        }
    }
}

struct Delivery {
    serial: u64,
    native_pending: bool,
    local: Option<AppNotice>,
    update: Option<DeliveredUpdate>,
}

pub struct NotificationHost {
    state: FallbackState,
    daemon: Entity<DaemonClient>,
    notifier: Box<dyn Notifier>,
    callbacks: mpsc::UnboundedSender<(Option<u64>, NotificationAction)>,
    update_claim: Option<UpdateDeliveryClaim>,
    delivery_serial: u64,
    deliveries: BTreeMap<String, Delivery>,
    app_state: Option<gpui::WeakEntity<AppState>>,
    data_dir: PathBuf,
    caption_session: Option<String>,
    _subscription: Subscription,
    _pump: Task<()>,
}
impl EventEmitter<NotificationEvent> for NotificationHost {}
impl NotificationHost {
    #[cfg(test)]
    pub fn fallbacks(&self) -> &BTreeMap<String, NotificationRequest> {
        &self.state.fallbacks
    }

    pub fn has_fallback_ask(&self) -> bool {
        self.state
            .fallbacks
            .values()
            .any(NotificationRequest::is_recording_prompt)
    }

    pub(crate) fn pending_asks(&self) -> impl Iterator<Item = &NotificationRequest> {
        self.state
            .prompt_order
            .iter()
            .filter_map(|id| self.state.pending.get(id))
    }

    pub(crate) fn meeting_prompts(&self) -> impl Iterator<Item = &NotificationRequest> {
        self.state
            .prompt_order
            .iter()
            .filter_map(|id| self.state.fallbacks.get(id))
    }

    pub(crate) fn panel_notices(&self) -> impl Iterator<Item = &NotificationRequest> {
        let opened = self
            .state
            .opened_prompt
            .as_deref()
            .filter(|id| !self.state.fallbacks.contains_key(*id))
            .and_then(|id| self.state.pending.get(id));
        self.state.fallbacks.values().chain(opened)
    }

    pub(crate) fn act_on_prompt(&mut self, id: &str, action: &str, cx: &mut Context<Self>) {
        if self
            .state
            .pending
            .get(id)
            .is_some_and(FallbackState::is_meeting_prompt)
        {
            self.act(id, action, cx);
        }
    }

    pub fn attach(
        daemon: Entity<DaemonClient>,
        notifier: Box<dyn Notifier>,
        data_dir: PathBuf,
        cx: &mut App,
    ) -> Entity<Self> {
        let (callbacks, mut rx) = mpsc::unbounded::<(Option<u64>, NotificationAction)>();
        let retained = callbacks.clone();
        notifier.set_unmatched_action_handler(Arc::new(move |action| {
            let _ = retained.unbounded_send((None, action));
        }));
        words::configure(&*notifier, i18n::locale(cx));
        cx.new(|cx: &mut Context<Self>| {
            cx.observe_global::<i18n::ActiveLocale>(|this, cx| {
                let locale = i18n::locale(cx);
                words::configure(&*this.notifier, locale);
                for (id, delivery) in &this.deliveries {
                    if delivery.native_pending
                        && let Some(request) = this.state.pending.get(id)
                    {
                        let shown = this.display_notice(request, locale);
                        this.notifier
                            .update_pending_text(id, shown.title, shown.body);
                    }
                }
                // Emitting FallbackChanged would reopen an existing prompt.
                cx.notify();
            })
            .detach();
            let subscription =
                cx.subscribe(&daemon, |this, _, event: &DaemonEvent, cx| match event {
                    DaemonEvent::Received(Event::Notification(request)) => {
                        this.post(this.agent_request(request, cx), cx)
                    }
                    DaemonEvent::Received(Event::NotificationDismissed { id }) => {
                        this.dismiss(id, cx);
                    }
                    DaemonEvent::Received(Event::StartReader {
                        session_id, app_id, ..
                    }) => {
                        if caption_capable(app_id) {
                            this.caption_session = Some(session_id.clone());
                        }
                    }
                    DaemonEvent::Received(Event::State(state)) => {
                        let stale = this.state.reconcile(&state.pending_notifications);
                        let mut changed = !stale.is_empty();
                        if state.recording.is_some() {
                            // Permission may still be pending. Withdraw each native post
                            // and retire its callback before it can create a fallback.
                            let calls: Vec<_> = this
                                .state
                                .pending
                                .keys()
                                .filter(|id| id.starts_with(BROWSER_CALL_PREFIX))
                                .cloned()
                                .collect();
                            for id in calls {
                                this.dismiss(&id, cx);
                            }
                        }
                        for id in stale {
                            this.deliveries.remove(&id);
                            if let Err(error) = this.notifier.withdraw(&id) {
                                tracing::warn!(%error, "withdrawing stale notification");
                            }
                        }
                        for request in &state.pending_notifications {
                            let request = this.agent_request(request, cx);
                            if this.state.pending.contains_key(&request.id) {
                                changed |= this.refresh_retained(&request);
                            } else {
                                this.post(request, cx);
                            }
                        }
                        if changed {
                            this.changed(cx);
                        }
                        let active = state
                            .recording
                            .as_ref()
                            .map(|recording| recording.session_id.as_str());
                        if this
                            .caption_session
                            .as_deref()
                            .is_some_and(|id| Some(id) != active)
                        {
                            this.caption_session = None;
                            this.caption_tip(cx);
                        }
                    }
                    _ => {}
                });
            let pump = cx.spawn(async move |this, cx| {
                while let Some((serial, action)) = rx.next().await {
                    if this
                        .update(cx, |this, cx| {
                            let Some(serial) = serial else {
                                if action.action == OPEN
                                    && (is_update_notice(&action.id)
                                        || action.id.starts_with(FINAL_PREFIX))
                                {
                                    this.act(&action.id, OPEN, cx);
                                }
                                return;
                            };
                            let Some(delivery) = this.deliveries.get_mut(&action.id) else {
                                if action.action == OPEN && action.id.starts_with(FINAL_PREFIX) {
                                    this.act(&action.id, OPEN, cx);
                                }
                                return;
                            };
                            if delivery.serial != serial {
                                return;
                            }
                            delivery.native_pending = false;
                            if let Some(claim) = &mut this.update_claim
                                && claim.id == action.id
                                && matches!(claim.delivery, UpdateDelivery::Pending)
                            {
                                let post_failed = action.action == "__post_failed";
                                claim.delivery = if post_failed {
                                    UpdateDelivery::RetryAfterCheck {
                                        checked_at: UpdateNotices::current(cx)
                                            .and_then(|notices| notices.verified_check_at(cx)),
                                    }
                                } else {
                                    UpdateDelivery::Finished
                                };
                                ui_state::finish_update_claim(
                                    cx,
                                    &claim.scope,
                                    claim.build,
                                    !post_failed && action.action != "__denied",
                                );
                            }
                            match action.action.as_str() {
                                "__denied" | "__post_failed" | "__delivered_without_open" => {
                                    if action.action == "__denied" {
                                        this.update_delivery_failed(&action.id, cx);
                                    }
                                    if this.state.denied(&action.id) {
                                        this.changed(cx);
                                    }
                                }
                                "__delivered" => {
                                    if this.state.fallbacks.remove(&action.id).is_some() {
                                        this.changed(cx);
                                    }
                                }
                                _ => this.act(&action.id, &action.action, cx),
                            }
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            });
            Self {
                state: FallbackState::default(),
                daemon,
                notifier,
                callbacks,
                update_claim: None,
                delivery_serial: 0,
                deliveries: BTreeMap::new(),
                app_state: None,
                data_dir,
                caption_session: None,
                _subscription: subscription,
                _pump: pump,
            }
        })
    }
    fn caption_tip(&mut self, cx: &mut Context<Self>) {
        let data_dir = self.data_dir.clone();
        let admission = self.daemon.read(cx).admission();
        let claim = cx.background_executor().spawn(async move {
            let _admission = admission;
            claim_caption_tip(&data_dir)
        });
        cx.spawn(async move |this, cx| match claim.await {
            Ok(true) => {
                this.update(cx, |this, cx| {
                    this.post_app(AppNotice::CaptionTip, cx);
                })
                .ok();
            }
            Ok(false) => {}
            Err(error) => tracing::warn!(%error, "saving caption tip progress"),
        })
        .detach();
    }
    pub fn follow_meeting_focus(&mut self, state: &Entity<AppState>) {
        self.app_state = Some(state.downgrade());
    }

    pub fn follow_update_offers(&mut self, state: &Entity<AppState>, cx: &mut Context<Self>) {
        self.follow_meeting_focus(state);
        let notices = UpdateNotices::global(cx);
        let main_window = crate::ui::main_window_presence(cx);
        cx.observe(&notices, |this, _, cx| this.post_update_if_ready(cx))
            .detach();
        cx.observe(&self.daemon, |this, _, cx| this.post_update_if_ready(cx))
            .detach();
        cx.observe(state, |this, _, cx| this.post_update_if_ready(cx))
            .detach();
        cx.observe(&main_window, |this, _, cx| this.post_update_if_ready(cx))
            .detach();
        self.post_update_if_ready(cx);
    }

    fn skipped_update_build(&self, scope: &str, cx: &App) -> Option<u64> {
        self.app_state
            .as_ref()
            .and_then(gpui::WeakEntity::upgrade)
            .and_then(|state| state.read(cx).config().update_skips.get(scope).copied())
    }

    fn defer_pending_update_claim(&mut self, cx: &mut Context<Self>) {
        // The claim remains retryable while delivery is deferred.
        if let Some(claim) = self.update_claim.as_mut()
            && matches!(claim.delivery, UpdateDelivery::Pending)
        {
            claim.delivery = UpdateDelivery::Claimed;
            let id = claim.id.clone();
            self.dismiss(&id, cx);
        }
    }

    /// Withdraws any pending or already-delivered OS update notifications so
    /// opening the main window doesn't leave stale OS banners beside the
    /// in-window offer.
    fn withdraw_update_notices(&mut self, cx: &mut Context<Self>) {
        self.defer_pending_update_claim(cx);
        let has_active = self.state.pending.keys().any(|id| is_update_notice(id))
            || self.deliveries.keys().any(|id| is_update_notice(id));
        if !has_active {
            return;
        }
        let ids: BTreeSet<String> = self
            .state
            .pending
            .keys()
            .chain(self.deliveries.keys())
            .filter(|id| is_update_notice(id))
            .cloned()
            .collect();
        for id in ids {
            self.dismiss(&id, cx);
        }
    }

    fn post_update_if_ready(&mut self, cx: &mut Context<Self>) {
        let Some(notices) = UpdateNotices::current(cx) else {
            return;
        };
        // Native OS update notifications fire only when the main window is
        // closed (in-window presentation handles offers while it is open).
        if crate::ui::main_window_is_open(cx) {
            self.withdraw_update_notices(cx);
            return;
        }
        let daemon = self.daemon.read(cx);
        if notices
            .notice_deferred(daemon.record_start_pending() || daemon.panel.recording.is_some())
        {
            self.defer_pending_update_claim(cx);
            return;
        }
        let Some((scope, release)) = notices.verified_notice(cx) else {
            self.defer_pending_update_claim(cx);
            return;
        };
        let scope = scope.to_owned();
        let release = release.clone();
        let seen = notices
            .saved_notice(cx)
            .and_then(|state| state.notified_build);
        let checked_at = notices.verified_check_at(cx);

        if self.update_claim.is_none() && seen.is_some_and(|build| build >= release.build) {
            return;
        }
        if self
            .skipped_update_build(&scope, cx)
            .is_some_and(|skipped| release.build <= skipped)
        {
            if let Some(claim) = self.update_claim.take() {
                self.dismiss(&claim.id, cx);
                ui_state::finish_update_claim(cx, &claim.scope, claim.build, false);
            }
            return;
        }

        let id = format!("{UPDATE_AVAILABLE_PREFIX}{scope}-{}", release.build);
        if self.update_claim.as_ref().is_some_and(|claim| {
            claim.id != id
                || match claim.delivery {
                    UpdateDelivery::Finished => false,
                    UpdateDelivery::RetryAfterCheck {
                        checked_at: failed_at,
                    } => checked_at.is_some() && checked_at != failed_at,
                    _ => !ui_state::update_claim_is_current(cx, &scope, release.build),
                }
        }) && let Some(claim) = self.update_claim.take()
        {
            if matches!(claim.delivery, UpdateDelivery::Pending) {
                self.dismiss(&claim.id, cx);
            }
            ui_state::finish_update_claim(cx, &claim.scope, claim.build, false);
        }

        if let Some(claim) = &self.update_claim {
            if !matches!(claim.delivery, UpdateDelivery::Claimed) {
                return;
            }
            let local = AppNotice::Update {
                id: id.clone(),
                version: release.version,
            };
            let settings = self.settings(cx);
            let delivery = self.submit(
                local.request_in(i18n::locale(cx)),
                Some(local),
                &settings,
                cx,
            );
            if delivery == NotificationDelivery::Delivered {
                if let Some(entry) = self.deliveries.get_mut(&id) {
                    entry.update = Some(DeliveredUpdate {
                        scope: scope.clone(),
                        build: release.build,
                        previous: seen,
                    });
                } else {
                    tracing::warn!("update notification delivered without tracked delivery entry");
                }
            }
            let next_delivery = match delivery {
                NotificationDelivery::Pending => UpdateDelivery::Pending,
                NotificationDelivery::Delivered | NotificationDelivery::Denied => {
                    ui_state::finish_update_claim(
                        cx,
                        &scope,
                        release.build,
                        delivery == NotificationDelivery::Delivered,
                    );
                    UpdateDelivery::Finished
                }
            };
            if let Some(claim) = self.update_claim.as_mut() {
                claim.delivery = next_delivery;
            } else {
                tracing::warn!("update claim cleared before delivery state updated");
            }
        } else if seen.is_none_or(|build| build < release.build) {
            let save = ui_state::claim_update_notice(cx, &scope, release.build);
            let data_dir = self.data_dir.clone();
            let app_state_attached = self.app_state.as_ref().and_then(gpui::WeakEntity::upgrade);
            let disk_config = if let Some(state) = app_state_attached {
                let task = state.update(cx, |state, cx| state.reload_config_checked(cx));
                cx.spawn(async move |_, _| task.await.ok())
            } else {
                let task = cx.background_executor().spawn(async move {
                    broscribe_core::config::Config::load_effective(&data_dir)
                        .ok()
                        .map(|(config, _)| config)
                });
                cx.spawn(async move |_, _| task.await)
            };
            let scope_for_task = scope.clone();
            let build = release.build;
            let task = cx.spawn(async move |this, cx| {
                let (saved, disk_config) = futures::future::join(save, disk_config).await;
                this.update(cx, |this, cx| {
                    let mut skipped_on_disk = false;
                    if let Some(cfg) = disk_config
                        && this
                            .app_state
                            .as_ref()
                            .and_then(gpui::WeakEntity::upgrade)
                            .is_none()
                    {
                        skipped_on_disk = cfg
                            .update_skips
                            .get(&scope_for_task)
                            .copied()
                            .is_some_and(|skipped| build <= skipped);
                    }
                    let skipped = skipped_on_disk
                        || this
                            .skipped_update_build(&scope_for_task, cx)
                            .is_some_and(|skipped| build <= skipped);
                    if skipped {
                        if let Some(claim) = this.update_claim.take() {
                            ui_state::finish_update_claim(cx, &claim.scope, claim.build, false);
                        }
                        return;
                    }
                    if let Some(claim) = &mut this.update_claim {
                        claim.delivery = if saved {
                            UpdateDelivery::Claimed
                        } else {
                            ui_state::finish_update_claim(cx, &claim.scope, claim.build, false);
                            UpdateDelivery::RetryAfterCheck { checked_at }
                        };
                    }
                    this.post_update_if_ready(cx);
                })
                .ok();
            });
            self.update_claim = Some(UpdateDeliveryClaim {
                id,
                scope,
                build: release.build,
                delivery: UpdateDelivery::Saving { _task: task },
            });
        }
    }

    fn delivery_serial(&self, id: &str) -> Option<u64> {
        self.deliveries.get(id).map(|delivery| delivery.serial)
    }

    fn update_delivery_failed(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(update) = self
            .deliveries
            .get_mut(id)
            .and_then(|delivery| delivery.update.take())
        else {
            return;
        };
        // A newer delivery may have been posted before this failure arrived.
        // If it also fails, it should restore the last surviving delivery.
        for delivery in self
            .deliveries
            .values_mut()
            .filter_map(|entry| entry.update.as_mut())
        {
            if delivery.scope == update.scope && delivery.previous == Some(update.build) {
                delivery.previous = update.previous;
            }
        }
        ui_state::undo_update_delivery(cx, &update.scope, update.build, update.previous);
        if let Some(claim) = &mut self.update_claim
            && claim.id == id
        {
            claim.delivery = UpdateDelivery::RetryAfterCheck {
                checked_at: UpdateNotices::current(cx)
                    .and_then(|notices| notices.verified_check_at(cx)),
            };
        }
    }

    fn post(&mut self, request: NotificationRequest, cx: &mut Context<Self>) {
        if self.state.pending.contains_key(&request.id)
            || self.state.dismissed.contains(&request.id)
        {
            return;
        }
        if !FallbackState::daemon_tracked(&request)
            && !self.state.seen_untracked.insert(request.id.clone())
        {
            return;
        }
        if request.id.starts_with(FINAL_PREFIX)
            && let Some(id) = request
                .meeting_id
                .as_deref()
                .and_then(|id| broscribe_core::MeetingId::parse(id).ok())
            && self
                .app_state
                .as_ref()
                .and_then(gpui::WeakEntity::upgrade)
                .is_some_and(|state| {
                    let state = state.read(cx);
                    state.meeting_in_view(&id, cx)
                        && request.id
                            == NotificationRequest::final_transcript_id(
                                &self.data_dir,
                                state.library().root(),
                                &id,
                            )
                })
        {
            // Final jobs replay pending notices in the stream and in snapshots.
            // Record suppression before telling the agent to clear its entry.
            self.state.dismiss_locally(&request.id);
            self.daemon
                .read(cx)
                .request_reporting(
                    Call::NotificationAction {
                        notification_id: request.id,
                        action: DISMISS.into(),
                    },
                    |error| !notification_not_found(error),
                    cx,
                )
                .detach();
            return;
        }
        let settings = self.settings(cx);
        self.submit(request, None, &settings, cx);
    }

    fn post_app(&mut self, local: AppNotice, cx: &mut Context<Self>) {
        let request = local.request_in(i18n::locale(cx));
        if self.state.pending.contains_key(&request.id)
            || self.state.dismissed.contains(&request.id)
            || (!matches!(local, AppNotice::MenuRefusal { .. })
                && !self.state.seen_untracked.insert(request.id.clone()))
        {
            return;
        }
        let settings = self.settings(cx);
        self.submit(request, Some(local), &settings, cx);
    }

    pub(crate) fn post_overlay(&mut self, cx: &mut Context<Self>) {
        self.post_app(AppNotice::Overlay, cx);
    }

    /// Test injection for synthetic local requests without a watcher.
    #[cfg(test)]
    pub(crate) fn post_local(&mut self, request: NotificationRequest, cx: &mut Context<Self>) {
        if request.id.starts_with(GENERATION_PREFIX) {
            let settings = self.settings(cx);
            self.post_generation(request, None, &settings, cx);
        } else {
            self.state.local.insert(request.id.clone());
            self.post(request, cx);
        }
    }

    /// Posts a finished generation with the `[notifications]` switches it
    /// was decided under; never reads `AppState`, which is mid-update when
    /// the generation watcher calls it.
    fn post_generation(
        &mut self,
        request: NotificationRequest,
        local: Option<AppNotice>,
        settings: &NotificationsSettings,
        cx: &mut Context<Self>,
    ) {
        self.state.local.insert(request.id.clone());
        self.state.dismissed.remove(&request.id);
        self.submit(request, local, settings, cx);
    }

    /// The generation watcher's sink: posts through this host.
    pub fn generation_sink(host: &Entity<Self>) -> crate::generation::NotificationSink {
        let host = host.clone();
        std::rc::Rc::new(move |notice, settings, cx| {
            let local = AppNotice::Generation(Box::new(notice));
            let request = local.request_in(i18n::locale(cx));
            host.update(cx, |host, cx| {
                host.post_generation(request, Some(local), settings, cx)
            });
        })
    }

    /// Reports a stale command when neither window can show the refusal.
    pub fn post_menu_refusal(&mut self, reason: crate::i18n::Key, cx: &mut Context<Self>) {
        // Each refusal is a new event. Distinct native IDs keep overlapping
        // asynchronous deliveries from replacing each other.
        let id = format!("{MENU_REFUSAL_PREFIX}{:032x}", rand::random::<u128>());
        self.post_app(AppNotice::MenuRefusal { id, reason }, cx);
    }

    /// The main window closed while the app and its background work stay up.
    pub fn main_window_closed(
        &mut self,
        host: broscribe_platform::HostPlatform,
        cx: &mut Context<Self>,
    ) {
        use broscribe_platform::HostPlatform;
        let body = match host {
            HostPlatform::Windows => Key::NotifyMainWindowClosedBodyWindows,
            HostPlatform::Linux => Key::NotifyMainWindowClosedBodyLinux,
            HostPlatform::MacOs => return,
        };
        let seen = crate::ui_state::current(cx)
            .is_some_and(|state| state.seen_notices.iter().any(|id| id == MAIN_WINDOW_CLOSED));
        if !seen && crate::ui::once::claim(&self.data_dir, MAIN_WINDOW_CLOSED) {
            self.post_app(AppNotice::MainClosed(body), cx);
        }
    }

    pub fn recording_controls_closed(
        &mut self,
        host: broscribe_platform::HostPlatform,
        cx: &mut Context<Self>,
    ) {
        use broscribe_platform::{HostPlatform, StatusIconPlace};
        if !crate::ui::once::claim(&self.data_dir, PANEL_CLOSED_WHILE_RECORDING) {
            return;
        }
        let mac = host == HostPlatform::MacOs;
        let reopen = match (host, crate::ui::status_icon_place(cx)) {
            (HostPlatform::MacOs, StatusIconPlace::MenuBar)
                if !crate::menu::status_item_hidden(cx) =>
            {
                Key::NotifyRecordingControlsClosedReopenMenuBar
            }
            (HostPlatform::MacOs, _) => Key::NotifyRecordingControlsClosedReopenWindowMenu,
            (HostPlatform::Windows, _) => Key::NotifyRecordingControlsClosedReopenNotificationArea,
            (HostPlatform::Linux, StatusIconPlace::SystemTray) => {
                Key::NotifyRecordingControlsClosedReopenSystemTray
            }
            (HostPlatform::Linux, _) => Key::NotifyRecordingControlsClosedReopenToolbar,
        };
        self.post_app(AppNotice::ControlsClosed { mac, reopen }, cx);
    }

    /// The saved `[notifications]` switches: the open app's copy, else the
    /// profile's file, else the defaults.
    fn settings(&self, cx: &App) -> NotificationsSettings {
        self.app_state
            .as_ref()
            .and_then(gpui::WeakEntity::upgrade)
            .map(|state| state.read(cx).config().notifications.clone())
            .unwrap_or_else(|| {
                broscribe_core::config::Config::load(&self.data_dir)
                    .map(|config| config.notifications)
                    .unwrap_or_default()
            })
    }

    fn submit(
        &mut self,
        request: NotificationRequest,
        local: Option<AppNotice>,
        settings: &NotificationsSettings,
        cx: &mut Context<Self>,
    ) -> NotificationDelivery {
        self.delivery_serial += 1;
        let serial = self.delivery_serial;
        let shown = localize_notice(&request, i18n::locale(cx));
        let notification = Notification {
            id: request.id.clone(),
            title: shown.title,
            body: shown.body,
            preview: notification_preview(&request),
            opens_on_click: request.meeting_id.is_some()
                || request.id == MAIN_WINDOW_CLOSED
                || request.id == PANEL_CLOSED_WHILE_RECORDING
                || request.id.starts_with(UPDATE_AVAILABLE_PREFIX)
                || request.id == crate::views::panel::OVERLAY_NOTICE_ID
                || request.id.starts_with("failed-")
                || request.is_recording_prompt(),
            actions: shown
                .actions
                .iter()
                // Older agents can still send a redundant Open meeting button.
                .filter(|button| button.id != OPEN || request.meeting_id.is_none())
                .map(|button| NotificationActionSpec {
                    id: button.id.clone(),
                    label: button.label.clone(),
                })
                .collect(),
            sound: settings.sound,
        };
        let ask = request.is_recording_prompt();
        // With "A meeting app started a call" off, the ask skips the system
        // notification and waits in the app and the menu bar as an
        // undelivered one does; nothing answers it for the user.
        let delivery = if ask && !settings.meeting_started_ask {
            NotificationDelivery::Denied
        } else {
            let callbacks = self.callbacks.clone();
            self.notifier
                .notify_actionable(
                    notification,
                    Arc::new(move |action| {
                        let _ = callbacks.unbounded_send((Some(serial), action));
                    }),
                )
                .unwrap_or_else(|error| {
                    tracing::warn!(%error, "notification unavailable");
                    NotificationDelivery::Denied
                })
        };
        self.deliveries.insert(
            request.id.clone(),
            Delivery {
                serial,
                native_pending: delivery == NotificationDelivery::Pending,
                local,
                update: None,
            },
        );
        if self.state.delivered(request, delivery) || ask {
            self.changed(cx);
        }
        delivery
    }

    /// The agent may still be sending snapshots made before the user hid titles.
    fn agent_request(&self, request: &NotificationRequest, cx: &App) -> NotificationRequest {
        let mut request = request.clone();
        if self
            .app_state
            .as_ref()
            .and_then(gpui::WeakEntity::upgrade)
            .is_some_and(|app| !app.read(cx).config().notifications.show_meeting_title)
        {
            words::hide_title(&mut request);
        }
        request
    }

    /// The platform can be waiting for permission with its own stale copy.
    /// Retire callbacks before withdrawal and keep the current in-app actions.
    fn refresh_retained(&mut self, request: &NotificationRequest) -> bool {
        if !self.state.refresh(std::slice::from_ref(request)) {
            return false;
        }
        if let Some(delivery) = self.deliveries.get_mut(&request.id)
            && delivery.native_pending
        {
            self.delivery_serial += 1;
            delivery.serial = self.delivery_serial;
            delivery.native_pending = false;
            if self.notifier.withdraw(&request.id).is_err() {
                tracing::warn!("could not withdraw an outdated pending notification");
            }
            self.state.denied(&request.id);
        }
        true
    }

    pub(crate) fn hide_meeting_titles(&mut self, cx: &mut Context<Self>) {
        let locale = i18n::locale(cx);
        let mut redacted = Vec::new();
        for (id, delivery) in &mut self.deliveries {
            match &mut delivery.local {
                Some(AppNotice::Generation(notice)) => {
                    if notice.title.take().is_some() {
                        redacted.push(notice.request_in(locale));
                    }
                }
                None => {
                    if let Some(mut request) = self.state.pending.get(id).cloned()
                        && words::hide_title(&mut request)
                    {
                        redacted.push(request);
                    }
                }
                _ => {}
            }
        }
        if !redacted.is_empty() {
            for request in &redacted {
                self.refresh_retained(request);
            }
            // A privacy change should not surface a waiting recording prompt.
            cx.notify();
        }
    }

    pub(crate) fn display_notice(
        &self,
        request: &NotificationRequest,
        locale: Locale,
    ) -> NotificationRequest {
        match self
            .deliveries
            .get(&request.id)
            .and_then(|delivery| delivery.local.as_ref())
        {
            Some(local) => local.request_in(locale),
            None => localize_notice(request, locale),
        }
    }

    fn changed(&mut self, cx: &mut Context<Self>) {
        cx.emit(NotificationEvent::FallbackChanged);
        cx.notify();
    }
    fn dismiss(&mut self, id: &str, cx: &mut Context<Self>) {
        self.deliveries.remove(id);
        let ask = self
            .state
            .pending
            .get(id)
            .is_some_and(NotificationRequest::is_recording_prompt);
        if let Err(error) = self.notifier.withdraw(id) {
            tracing::warn!(%error, "withdrawing notification");
        }
        if self.state.dismiss(id) || ask {
            self.changed(cx);
        }
    }
    pub fn dismiss_local(&mut self, id: &str, cx: &mut Context<Self>) {
        self.state.dismissed.insert(id.to_owned());
        self.dismiss(id, cx);
    }
    fn open_final_meeting(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(state) = self.app_state.as_ref().and_then(gpui::WeakEntity::upgrade) else {
            cx.emit(NotificationEvent::FinalMeetingUnavailable(
                FinalMeetingUnavailableReason::WrongLibrary,
            ));
            return;
        };
        let library = state.read(cx).library().clone();
        let data = self.data_dir.clone();
        let id = id.to_owned();
        let checking = cx.background_executor().spawn({
            let id = id.clone();
            async move {
                let meeting = id[FINAL_PREFIX.len()..]
                    .splitn(3, '-')
                    .nth(2)
                    .and_then(|meeting| broscribe_core::MeetingId::parse(meeting).ok())
                    .filter(|meeting| {
                        id == NotificationRequest::final_transcript_id(
                            &data,
                            library.root(),
                            meeting,
                        )
                    })
                    .ok_or(FinalMeetingUnavailableReason::WrongLibrary)?;
                if !matches!(library.meeting_exists(&meeting), Ok(true)) {
                    return Err(FinalMeetingUnavailableReason::Missing);
                }
                Ok(meeting.to_string())
            }
        });
        cx.spawn(async move |host, cx| {
            let result = checking.await;
            let _ = host.update(cx, |host, cx| match result {
                Ok(meeting) => {
                    host.dismiss_local(&id, cx);
                    cx.emit(NotificationEvent::OpenMeeting(meeting));
                    host.daemon
                        .read(cx)
                        .request_reporting(
                            Call::NotificationAction {
                                notification_id: id,
                                action: OPEN.into(),
                            },
                            |_| false,
                            cx,
                        )
                        .detach();
                }
                Err(reason) => cx.emit(NotificationEvent::FinalMeetingUnavailable(reason)),
            });
        })
        .detach();
    }

    pub fn act(&mut self, id: &str, action: &str, cx: &mut Context<Self>) {
        if action == OPEN && is_update_notice(id) {
            self.dismiss_local(id, cx);
            cx.emit(NotificationEvent::OpenUpdates);
            return;
        }
        if action == OPEN && id.starts_with(FINAL_PREFIX) {
            self.open_final_meeting(id, cx);
            return;
        }
        let Some(request) = self.state.pending.get(id) else {
            if action == OPEN && id.starts_with("failed-") {
                cx.emit(NotificationEvent::OpenLibrary);
            }
            return;
        };
        if action == OPEN && self.state.local.contains(id) {
            let meeting = request.meeting_id.clone();
            self.dismiss_local(id, cx);
            if let Some(meeting) = meeting {
                cx.emit(NotificationEvent::OpenMeeting(meeting));
            } else if id == MAIN_WINDOW_CLOSED {
                cx.emit(NotificationEvent::OpenMainWindow);
            } else if matches!(
                id,
                crate::views::panel::OVERLAY_NOTICE_ID | PANEL_CLOSED_WHILE_RECORDING
            ) {
                cx.emit(NotificationEvent::OpenPanel);
            }
            return;
        }
        if action == OPEN
            && request.meeting_id.is_none()
            && request.actions.is_empty()
            && !id.starts_with("failed-")
        {
            self.dismiss_local(id, cx);
            return;
        }
        if action == OPEN && request.is_recording_prompt() {
            self.state.opened_prompt = Some(id.to_owned());
            cx.notify();
            cx.emit(NotificationEvent::OpenPanel);
            return;
        }
        if !FallbackState::accepts(request, action) {
            return;
        }
        // The app's own notices are unknown to the agent.
        if self.state.local.contains(id) {
            return;
        }
        let meeting = request.meeting_id.clone();
        let id = id.to_owned();
        let serial = self.delivery_serial(&id);
        let action = action.to_owned();
        let task = self.daemon.read(cx).request_reporting(
            Call::NotificationAction {
                notification_id: id.clone(),
                action: action.clone(),
            },
            |error| !notification_not_found(error),
            cx,
        );
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                let current = this.delivery_serial(&id);
                if current.is_some() && current != serial {
                    return;
                }
                match result {
                    Ok(value) => {
                        this.dismiss(&id, cx);
                        if action == OPEN {
                            if let Some(integration) =
                                value.get("integration").and_then(serde_json::Value::as_str)
                            {
                                let (provider, account) = integration
                                    .split_once('/')
                                    .map_or((integration, None), |(p, a)| (p, Some(a)));
                                let valid = broscribe_integrations::IntegrationId::parse(provider)
                                    .is_ok()
                                    && account.is_none_or(|a| {
                                        broscribe_core::calendar::AccountId::parse(a).is_ok()
                                    });
                                if valid {
                                    cx.emit(NotificationEvent::OpenIntegrations(
                                        integration.to_owned(),
                                    ));
                                }
                            } else if let Some(session) = value
                                .get("recording_session")
                                .and_then(serde_json::Value::as_str)
                            {
                                cx.emit(NotificationEvent::OpenRecording(session.to_owned()));
                            } else if let Some(meeting) = value
                                .get("meeting_id")
                                .and_then(serde_json::Value::as_str)
                                .map(str::to_owned)
                                .or(meeting)
                            {
                                cx.emit(NotificationEvent::OpenMeeting(meeting));
                            }
                        }
                    }
                    Err(error) if notification_not_found(&error) => {
                        this.dismiss(&id, cx);
                        if action == OPEN {
                            if let Some(meeting) = meeting {
                                cx.emit(NotificationEvent::OpenMeeting(meeting));
                            } else if id.starts_with("failed-") {
                                cx.emit(NotificationEvent::OpenLibrary);
                            }
                        }
                    }
                    Err(_) => {
                        if this.state.denied(&id) {
                            this.changed(cx);
                        }
                    }
                }
            })
            .ok();
        })
        .detach();
    }
}

fn notification_preview(request: &NotificationRequest) -> NotificationPreview {
    if FallbackState::is_meeting_prompt(request) {
        NotificationPreview::Detection
    } else if request.meeting_id.is_some() {
        NotificationPreview::Meeting
    } else if [
        "stopped-",
        "auto-stopped-",
        "failed-",
        "disk-low-",
        "autorecord-",
        "recording-",
        "still-recording",
    ]
    .iter()
    .any(|prefix| request.id.starts_with(prefix))
    {
        NotificationPreview::Recording
    } else {
        NotificationPreview::App
    }
}

/// The agent no longer has the notification: its answer's code, never its
/// text (WRT-04).
fn notification_not_found(error: &IpcError) -> bool {
    error.code == "not_found"
}

fn caption_capable(app: &str) -> bool {
    broscribe_readers::builtin_rules_shared().is_ok_and(|rules| {
        rules
            .iter()
            .any(|rule| rule.id == app && rule.captions.is_some())
    })
}

fn claim_caption_tip(data_dir: &Path) -> std::io::Result<bool> {
    let state_dir = data_dir.join("state");
    std::fs::create_dir_all(&state_dir)?;
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(state_dir.join("caption-tip-shown"))
    {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn redacted_agent_snapshot_retires_the_pending_post_but_keeps_calendar_actions(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let notifier = broscribe_platform::fakes::FakeNotifier::default();
        *notifier.delivery.lock().unwrap() = Some(NotificationDelivery::Pending);
        let daemon = cx.update(|cx| {
            DaemonClient::detached(crate::test_support::FakeTransport::no_calls(), cx)
        });
        let host = cx.update(|cx| {
            NotificationHost::attach(
                daemon.clone(),
                Box::new(notifier.clone()),
                dir.path().into(),
                cx,
            )
        });
        let (app, _, _) = crate::views::person_picker::fixtures::state_with_cli(
            cx,
            dir.path(),
            dir.path().join("no-such-cli"),
        );
        host.update(cx, |host, _| host.follow_meeting_focus(&app));
        app.update(cx, |app, _| app.attach_notifications(&host));
        let id = "calendar-synthetic";
        let snapshot = |title: Option<&str>| {
            Event::State(Box::new(serde_json::from_value(serde_json::json!({
                "pid": 123, "version": "synthetic", "protocol": broscribe_ipc::PROTOCOL_VERSION,
                "library": "", "recording": null, "preview": {"state":"off"},
                "jobs": { "running": null, "waiting": 0, "deferred": 0 },
                "pending_notifications": [{
                    "id": id, "title": "Meeting starting",
                    "body": format!("{} starts in 5 min.", title.unwrap_or("A meeting")),
                    "notice": {"kind":"calendar_reminder", "title":title, "minutes":5},
                    "actions": [{"id":"record", "label":"Record"}, {"id":"dismiss", "label":"Dismiss"}]
                }]
            })).unwrap()))
        };
        daemon.update(cx, |agent, cx| agent.received(snapshot(Some("Atlas")), cx));
        assert!(notifier.actions.lock().unwrap()[0].body.contains("Atlas"));
        let original = host.read_with(cx, |host, _| host.state.pending[id].clone());
        for locale in [Locale::PtBr, Locale::FrFr] {
            cx.update(|cx| i18n::apply_locale(locale, cx));
            let shown = localize_notice(&original, locale);
            let posts = notifier.actions.lock().unwrap();
            assert_eq!(posts.len(), 1);
            assert_eq!(posts[0].title, shown.title);
            assert_eq!(posts[0].body, shown.body);
        }
        host.read_with(cx, |host, _| {
            assert_eq!(host.state.pending[id], original);
            assert!(host.fallbacks().is_empty());
        });
        daemon.update(cx, |agent, cx| {
            assert!(notifier.act(id, "__delivered"));
            agent.received(snapshot(None), cx);
        });
        cx.run_until_parked();
        assert!(
            !notifier.act(id, "__delivered"),
            "the titled reminder is still pending"
        );
        // Even a stale snapshot cannot restore a title hidden locally.
        app.update(cx, |app, cx| {
            let mut config = app.config().clone();
            config.notifications.show_meeting_title = false;
            app.set_config(config, cx);
        });
        daemon.update(cx, |agent, cx| agent.received(snapshot(Some("Atlas")), cx));
        assert_eq!(notifier.actions.lock().unwrap().len(), 1);
        host.read_with(cx, |host, _| {
            let alert = &host.fallbacks()[id];
            assert!(!alert.body.contains("Atlas"));
            assert!(FallbackState::accepts(alert, RECORD));
            assert!(FallbackState::accepts(alert, DISMISS));
            assert!(!alert.is_recording_prompt());
            for locale in Locale::ALL {
                let shown = host.display_notice(alert, locale);
                assert!(!shown.body.contains("Atlas"));
                assert_eq!(
                    shown.actions[1].label,
                    i18n::t_in(locale, Key::CommonDismiss)
                );
            }
        });
    }

    #[gpui::test]
    fn changing_language_relabels_pending_notices_without_posting_or_reopening_controls(
        cx: &mut gpui::TestAppContext,
    ) {
        use broscribe_ipc::NoticeKind;
        let dir = tempfile::tempdir().unwrap();
        let notifier = broscribe_platform::fakes::FakeNotifier::default();
        let (host, daemon) = cx.update(|cx| {
            i18n::apply_locale(Locale::PtBr, cx);
            let daemon = DaemonClient::detached(crate::test_support::FakeTransport::no_calls(), cx);
            let host = NotificationHost::attach(
                daemon.clone(),
                Box::new(notifier.clone()),
                dir.path().into(),
                cx,
            );
            (host, daemon)
        });
        let changes = std::rc::Rc::new(std::cell::Cell::new(0));
        let _events = cx.update(|cx| {
            let changes = changes.clone();
            cx.subscribe(&host, move |_, event: &NotificationEvent, _| {
                if matches!(event, NotificationEvent::FallbackChanged) {
                    changes.set(changes.get() + 1);
                }
            })
        });
        let mut ask = prompt();
        ask.notice = Some(NoticeKind::MeetingDetected {
            title: Some("Atlas {app}".into()),
            app: Some("Orbit".into()),
        });
        daemon.update(cx, |agent, cx| {
            agent.received(Event::Notification(ask.clone()), cx)
        });
        host.update(cx, |host, cx| host.post_overlay(cx));
        let posted = notifier.actions.lock().unwrap().clone();
        assert_eq!(posted.len(), 2);
        assert_eq!(
            posted[0].body,
            "“Atlas {app}” no app Orbit está usando o microfone."
        );
        assert_eq!(posted[0].actions[0].label, "Gravar");
        assert_eq!(
            posted[1].body,
            i18n::t_in(Locale::PtBr, Key::NotifyOverlayBody)
        );
        assert_eq!(changes.get(), 2);
        for locale in [Locale::PtBr, Locale::FrFr, Locale::EnUs] {
            cx.update(|cx| i18n::apply_locale(locale, cx));
            host.read_with(cx, |host, cx| {
                let current = i18n::locale(cx);
                let request = host.pending_asks().next().unwrap();
                assert_eq!(request, &ask);
                let shown = host.display_notice(request, current);
                assert!(shown.body.contains("Atlas {app}") && shown.body.contains("Orbit"));
                assert_eq!(shown.actions[0].id, "record");
                assert_eq!(shown.actions[1].id, "ignore");
                assert_eq!(
                    shown.actions[0].label,
                    i18n::t_in(locale, Key::TrayPromptRecord)
                );
                assert_eq!(
                    shown.actions[1].label,
                    i18n::t_in(locale, Key::TrayPromptIgnore)
                );
                let overlay = &host.fallbacks()[crate::views::panel::OVERLAY_NOTICE_ID];
                assert_eq!(
                    host.display_notice(overlay, current).body,
                    i18n::t_in(locale, Key::NotifyOverlayBody)
                );
                let labels = notifier.notification_labels.lock().unwrap();
                assert_eq!(labels.last().unwrap().record, shown.actions[0].label);
                for lang in Locale::ALL {
                    for key in [
                        Key::ActionsOpenMeeting,
                        Key::NotifySigninAction,
                        Key::LibraryRowOpen,
                    ] {
                        assert_eq!(
                            labels.last().unwrap().open_titles[i18n::t_in(lang, key)],
                            i18n::t_in(locale, key)
                        );
                    }
                }
            });
        }
        assert_eq!(notifier.actions.lock().unwrap().len(), 2);
        assert_eq!(changes.get(), 2);
    }

    #[gpui::test]
    fn r21_menu_refusals_each_reach_the_notifier(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let notifier = broscribe_platform::fakes::FakeNotifier::default();
        *notifier.delivery.lock().unwrap() = Some(NotificationDelivery::Delivered);
        let host = cx.update(|cx| {
            let daemon = DaemonClient::detached(crate::test_support::FakeTransport::no_calls(), cx);
            NotificationHost::attach(daemon, Box::new(notifier.clone()), dir.path().into(), cx)
        });
        let first = crate::i18n::Key::NoticeMenuRefusalRecordingChanged;
        let second = crate::i18n::Key::NoticeMenuRefusalViewChanged;
        host.update(cx, |host, cx| host.post_menu_refusal(first, cx));
        let first_id = notifier.actions.lock().unwrap()[0].id.clone();
        host.update(cx, |host, cx| {
            host.dismiss_local(&first_id, cx);
            assert!(!host.state.pending.contains_key(&first_id));
            host.post_menu_refusal(second, cx);
            host.post_menu_refusal(second, cx);
        });
        let first_text = crate::i18n::t_in(crate::i18n::Locale::EnUs, first);
        let second_text = crate::i18n::t_in(crate::i18n::Locale::EnUs, second);
        let notices = notifier.actions.lock().unwrap();
        let bodies: Vec<_> = notices.iter().map(|notice| notice.body.as_str()).collect();
        assert_eq!(bodies, [first_text, second_text, second_text]);
        let ids: BTreeSet<_> = notices.iter().map(|notice| &notice.id).collect();
        assert_eq!(ids.len(), notices.len());
    }

    #[gpui::test]
    fn only_ask_fallbacks_present_controls_and_terminal_notices_keep_their_destination(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let notifier = broscribe_platform::fakes::FakeNotifier::default();
        let (host, daemon) = cx.update(|cx| {
            let daemon = DaemonClient::detached(
                crate::test_support::FakeTransport::with_handler(|call| match call {
                    Call::NotificationAction {
                        notification_id,
                        action,
                    } if notification_id == "failed-synthetic" && action == "open" => {
                        Ok(serde_json::json!({"recording_session":"synthetic"}))
                    }
                    _ => panic!("unexpected request"),
                }),
                cx,
            );
            let host = NotificationHost::attach(
                daemon.clone(),
                Box::new(notifier.clone()),
                dir.path().into(),
                cx,
            );
            (host, daemon)
        });
        let routes = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let _sub = cx.update(|cx| {
            let routes = routes.clone();
            cx.subscribe(&host, move |_, event: &NotificationEvent, _| {
                routes.borrow_mut().push(event.clone())
            })
        });
        let notice = |id: &str, actions: &[&str]| NotificationRequest {
            notice: None,
            id: id.into(),
            title: "Synthetic notice".into(),
            body: "Synthetic body".into(),
            meeting_id: None,
            actions: actions
                .iter()
                .map(|id| broscribe_ipc::NotificationButton {
                    id: (*id).into(),
                    label: (*id).into(),
                })
                .collect(),
        };
        for (id, actions) in [
            ("failed-synthetic", &[][..]),
            ("info-synthetic", &["open"][..]),
            ("reminder-synthetic", &["snooze"][..]),
        ] {
            daemon.update(cx, |daemon, cx| {
                daemon.received(Event::Notification(notice(id, actions)), cx)
            });
            cx.run_until_parked();
            assert!(!host.read_with(cx, |host, _| host.has_fallback_ask()));
        }
        let failed = notifier
            .actions
            .lock()
            .unwrap()
            .iter()
            .find(|notice| notice.id == "failed-synthetic")
            .cloned()
            .unwrap();
        assert!(failed.opens_on_click && failed.actions.is_empty());
        host.update(cx, |host, cx| host.act("failed-synthetic", "open", cx));
        cx.run_until_parked();
        assert!(routes.borrow().iter().any(|event| matches!(event, NotificationEvent::OpenRecording(session) if session == "synthetic")));
        host.update(cx, |host, cx| host.act("failed-synthetic", "open", cx));
        assert!(
            routes
                .borrow()
                .iter()
                .any(|event| matches!(event, NotificationEvent::OpenLibrary))
        );
        daemon.update(cx, |daemon, cx| {
            daemon.received(
                Event::Notification(notice("ask-synthetic", &["record", "ignore"])),
                cx,
            )
        });
        cx.run_until_parked();
        assert!(host.read_with(cx, |host, _| host.has_fallback_ask()));
    }

    /// "A meeting app started a call" off keeps the ask reachable in the app
    /// and the menu bar without a system notification; sound off posts the
    /// others silently.
    #[gpui::test]
    fn quiet_asks_stay_in_the_app_and_sound_off_posts_silently(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        broscribe_core::config::Config::update(dir.path(), |config| {
            config.notifications.meeting_started_ask = false;
            config.notifications.sound = false;
            Ok(())
        })
        .unwrap();
        let notifier = broscribe_platform::fakes::FakeNotifier::default();
        *notifier.delivery.lock().unwrap() = Some(NotificationDelivery::Delivered);
        let (host, daemon) = cx.update(|cx| {
            let daemon = DaemonClient::detached(crate::test_support::FakeTransport::no_calls(), cx);
            let host = NotificationHost::attach(
                daemon.clone(),
                Box::new(notifier.clone()),
                dir.path().into(),
                cx,
            );
            (host, daemon)
        });
        let request = |id: &str, actions: &[&str]| NotificationRequest {
            notice: None,
            id: id.into(),
            title: "Synthetic notice".into(),
            body: "Synthetic body".into(),
            meeting_id: None,
            actions: actions
                .iter()
                .map(|id| broscribe_ipc::NotificationButton {
                    id: (*id).into(),
                    label: (*id).into(),
                })
                .collect(),
        };
        for notice in [
            request("ask-synthetic", &["record", "ignore"]),
            request("calendar-reminder-synthetic", &["record", "dismiss"]),
        ] {
            daemon.update(cx, |daemon, cx| {
                daemon.received(Event::Notification(notice), cx)
            });
        }
        cx.run_until_parked();
        let posted = notifier.actions.lock().unwrap().clone();
        assert_eq!(posted.len(), 1, "only the reminder reaches the system");
        assert_eq!(posted[0].id, "calendar-reminder-synthetic");
        assert!(!posted[0].sound);
        host.read_with(cx, |host, _| {
            assert!(host.has_fallback_ask());
            let asks: Vec<_> = host.pending_asks().map(|ask| ask.id.as_str()).collect();
            assert_eq!(
                asks,
                ["ask-synthetic"],
                "a reminder is never a detection ask"
            );
        });
    }

    #[gpui::test]
    fn clicking_delivered_informational_notices_dismisses_without_fallback(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let notifier = broscribe_platform::fakes::FakeNotifier::default();
        *notifier.delivery.lock().unwrap() = Some(NotificationDelivery::Delivered);
        let (host, daemon) = cx.update(|cx| {
            let daemon = DaemonClient::detached(crate::test_support::FakeTransport::no_calls(), cx);
            let host = NotificationHost::attach(
                daemon.clone(),
                Box::new(notifier.clone()),
                dir.path().into(),
                cx,
            );
            (host, daemon)
        });
        let events = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        cx.update(|cx| {
            let events = events.clone();
            cx.subscribe(&host, move |_, event: &NotificationEvent, _| {
                events.borrow_mut().push(event.clone())
            })
            .detach();
        });
        for (id, local) in [
            ("stopped-synthetic", false),
            ("caption-tip", true),
            (MAIN_WINDOW_CLOSED, true),
        ] {
            let notice = NotificationRequest {
                notice: None,
                id: id.into(),
                title: "Synthetic notice".into(),
                body: "A synthetic update.".into(),
                actions: Vec::new(),
                meeting_id: None,
            };
            if local {
                host.update(cx, |host, cx| host.post_local(notice, cx));
            } else {
                daemon.update(cx, |daemon, cx| {
                    daemon.received(Event::Notification(notice), cx)
                });
            }
            cx.run_until_parked();
            host.update(cx, |host, _| {
                assert!(host.state.pending.contains_key(id));
                notifier.act(id, "open");
                assert!(host.fallbacks().is_empty());
            });
            cx.run_until_parked();
            host.read_with(cx, |host, _| {
                assert!(host.state.dismissed.contains(id));
                assert!(!host.state.pending.contains_key(id));
                assert!(host.fallbacks().is_empty());
            });
        }
        assert!(matches!(
            events.borrow().as_slice(),
            [NotificationEvent::OpenMainWindow]
        ));
    }
    #[gpui::test]
    fn r67_final_notices_deduplicate_open_and_suppress_only_in_scope(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::state::Route;
        use crate::views::person_picker::fixtures;
        use broscribe_platform::fakes::FakeNotifier;
        use std::{cell::RefCell, rc::Rc, sync::Mutex};

        #[derive(Default)]
        struct Routing(Mutex<Vec<(String, String)>>);
        impl crate::daemon::Transport for Routing {
            fn subscribe(&self) -> Result<Box<dyn crate::daemon::EventStream>, IpcError> {
                unreachable!("detached")
            }
            fn call(&self, call: Call) -> Result<serde_json::Value, IpcError> {
                let Call::NotificationAction {
                    notification_id,
                    action,
                } = call
                else {
                    panic!("unexpected call {call:?}");
                };
                let result = match action.as_str() {
                    "dismiss" => serde_json::json!({"dismissed": true}),
                    "open" => {
                        serde_json::json!({"meeting_id": notification_id.trim_start_matches("final-")})
                    }
                    _ => panic!("unexpected action"),
                };
                self.0.lock().unwrap().push((notification_id, action));
                Ok(result)
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let (app, library, synthetic) = fixtures::state(cx, dir.path());
        let id = synthetic.meeting;
        let other = library.new_meeting_id().unwrap();
        library
            .write(|tx| {
                let mut meeting = tx.load_meeting(&id)?;
                meeting.id = other.clone();
                tx.create_meeting_dir(&meeting)?;
                tx.save_meeting(&meeting)
            })
            .unwrap();
        let open_id = other.as_str();
        let route = Route::meeting(id.clone());
        let window = cx.add_window(|_, _| gpui::Empty);
        app.update(cx, |app, cx| {
            app.navigate(route, cx);
            app.meeting_view_shown(id.clone(), window.into());
        });
        window
            .update(cx, |_, window, _| window.activate_window())
            .unwrap();
        let routing = Arc::new(Routing::default());
        let notifier = FakeNotifier::default();
        *notifier.delivery.lock().unwrap() = Some(NotificationDelivery::Delivered);
        let opened = Rc::new(RefCell::new(Vec::new()));
        let (host, daemon) = cx.update(|cx| {
            let daemon = DaemonClient::detached(routing.clone(), cx);
            let host = NotificationHost::attach(
                daemon.clone(),
                Box::new(notifier.clone()),
                dir.path().into(),
                cx,
            );
            host.update(cx, |host, _| host.follow_meeting_focus(&app));
            let opened = opened.clone();
            cx.subscribe(&host, move |_, event: &NotificationEvent, _| {
                if let NotificationEvent::OpenMeeting(id) = event {
                    opened.borrow_mut().push(id.clone());
                }
            })
            .detach();
            (host, daemon)
        });
        let request = |id: &str| NotificationRequest {
            notice: None,
            id: NotificationRequest::final_transcript_id(
                dir.path(),
                library.root(),
                &broscribe_core::MeetingId::parse(id).unwrap(),
            ),
            title: "Final transcript ready".into(),
            body: "A synthetic meeting is ready.".into(),
            actions: vec![broscribe_ipc::NotificationButton {
                id: "open".into(),
                label: "Open meeting".into(),
            }],
            meeting_id: Some(id.into()),
        };
        let focus = request(id.as_str());
        let hidden = request(open_id);
        daemon.update(cx, |daemon, cx| {
            for request in [focus.clone(), focus.clone(), hidden.clone(), hidden.clone()] {
                daemon.received(Event::Notification(request), cx);
            }
        });
        cx.run_until_parked();
        {
            let posts = notifier.actions.lock().unwrap();
            assert_eq!(posts.len(), 1);
            assert_eq!(posts[0].id, hidden.id);
            assert_eq!(posts[0].preview, NotificationPreview::Meeting);
            assert!(posts[0].opens_on_click && posts[0].actions.is_empty());
        }
        assert!(notifier.act(&hidden.id, "open"));
        cx.run_until_parked();
        assert_eq!(&*opened.borrow(), &[open_id]);
        assert_eq!(
            &*routing.0.lock().unwrap(),
            &[
                (focus.id.clone(), "dismiss".into()),
                (hidden.id, "open".into()),
            ]
        );

        let generation = NotificationRequest {
            notice: None,
            id: format!("generation-{open_id}-summary"),
            title: "Summary ready".into(),
            body: "A synthetic summary is ready.".into(),
            actions: Vec::new(),
            meeting_id: Some(open_id.into()),
        };
        host.update(cx, |host, cx| {
            host.post_local(generation.clone(), cx);
            host.post_local(
                NotificationRequest {
                    title: "Summary failed".into(),
                    ..generation.clone()
                },
                cx,
            );
        });
        {
            let posts = notifier.actions.lock().unwrap();
            assert_eq!(posts[1].id, posts[2].id);
            assert_eq!(posts[2].title, "Summary failed");
        }
        assert!(notifier.act(&generation.id, "open"));
        cx.run_until_parked();
        assert_eq!(&*opened.borrow(), &[open_id, open_id]);
        assert_eq!(routing.0.lock().unwrap().len(), 2, "generation is local");

        // A focused copy with the same meeting ID cannot acknowledge either origin.
        let other_scope = dir.path().join("other-scope");
        let ids = [
            (dir.path(), other_scope.as_path()),
            (&other_scope, library.root()),
        ]
        .map(|(data, root)| NotificationRequest::final_transcript_id(data, root, &id));
        daemon.update(cx, |daemon, cx| {
            for id in &ids {
                daemon.received(
                    Event::Notification(NotificationRequest {
                        id: id.clone(),
                        ..focus.clone()
                    }),
                    cx,
                );
            }
        });
        cx.run_until_parked();
        let posts = notifier.actions.lock().unwrap();
        assert_eq!(
            posts[3..].iter().map(|post| &post.id).collect::<Vec<_>>(),
            ids.iter().collect::<Vec<_>>()
        );
        assert_eq!(routing.0.lock().unwrap().len(), 2);
    }

    #[gpui::test]
    fn r66_final_notice_opens_offline_only_in_its_original_library(cx: &mut gpui::TestAppContext) {
        use crate::views::person_picker::fixtures;
        use broscribe_platform::fakes::FakeNotifier;
        use std::{cell::RefCell, rc::Rc};

        let dir = tempfile::tempdir().unwrap();
        let (app, library, synthetic) = fixtures::state(cx, dir.path());
        let id = synthetic.meeting.to_string();
        let notifier = FakeNotifier::default();
        *notifier.delivery.lock().unwrap() = Some(NotificationDelivery::Delivered);
        let opened = Rc::new(RefCell::new(Vec::new()));
        let (host, daemon) = cx.update(|cx| {
            let daemon = DaemonClient::detached(
                crate::test_support::FakeTransport::with_handler(|call| match call {
                    Call::NotificationAction {
                        notification_id, ..
                    } => Err(IpcError::new(
                        "offline",
                        format!("notification {notification_id}"),
                    )),
                    other => panic!("unexpected call {other:?}"),
                }),
                cx,
            );
            let host = NotificationHost::attach(
                daemon.clone(),
                Box::new(notifier.clone()),
                dir.path().into(),
                cx,
            );
            host.update(cx, |host, _| host.follow_meeting_focus(&app));
            let opened = opened.clone();
            cx.subscribe(&host, move |_, event: &NotificationEvent, _| match event {
                NotificationEvent::OpenMeeting(id) => opened.borrow_mut().push(Ok(id.clone())),
                NotificationEvent::FinalMeetingUnavailable(reason) => {
                    opened.borrow_mut().push(Err(*reason));
                }
                _ => {}
            })
            .detach();
            (host, daemon)
        });

        let request = |id: &str| NotificationRequest {
            notice: None,
            id: NotificationRequest::final_transcript_id(
                dir.path(),
                library.root(),
                &broscribe_core::MeetingId::parse(id).unwrap(),
            ),
            title: "Final transcript ready".into(),
            body: "A synthetic meeting is ready.".into(),
            actions: Vec::new(),
            meeting_id: Some(id.into()),
        };

        let first = request(&id);
        daemon.update(cx, |daemon, cx| {
            daemon.received(Event::Notification(first.clone()), cx);
        });
        cx.run_until_parked();
        assert!(notifier.act(&first.id, "open"));
        cx.run_until_parked();
        assert_eq!(&*opened.borrow(), &[Ok(id.clone())]);

        assert!(notifier.act_on_retained(&first.id, "open"));
        cx.run_until_parked();
        assert_eq!(opened.borrow().len(), 2);

        let other = NotificationRequest::final_transcript_id(
            dir.path(),
            &dir.path().join("another-library"),
            &synthetic.meeting,
        );
        assert!(notifier.act_on_retained(&other, "open"));
        assert!(notifier.act_on_retained(&format!("final-{id}"), "open"));
        cx.run_until_parked();
        assert!(opened.borrow()[2..].iter().all(Result::is_err));
        assert_eq!(opened.borrow().len(), 4);
        // Keep the host subscribed through retained callbacks.
        drop(host);
    }

    fn prompt() -> NotificationRequest {
        NotificationRequest {
            notice: None,
            id: "synthetic-ask".into(),
            title: "Record?".into(),
            body: "Synthetic meeting".into(),
            actions: vec![
                broscribe_ipc::NotificationButton {
                    id: "record".into(),
                    label: "Record".into(),
                },
                broscribe_ipc::NotificationButton {
                    id: "ignore".into(),
                    label: "Ignore".into(),
                },
            ],
            meeting_id: None,
        }
    }
    /// Without system notifications, the card about a browser call stays in
    /// the app only until the next one or a recording.
    #[gpui::test]
    fn a_browser_call_card_ends_with_the_next_one_or_a_recording(cx: &mut gpui::TestAppContext) {
        // The client reads the live text of a recording it sees start, and nothing else.
        let dir = tempfile::tempdir().unwrap();
        let notifier = broscribe_platform::fakes::FakeNotifier::default();
        *notifier.delivery.lock().unwrap() = Some(NotificationDelivery::Denied);
        let (host, daemon) = cx.update(|cx| {
            let daemon = DaemonClient::detached(
                crate::test_support::FakeTransport::with_handler(|call| match call {
                    Call::RecordLive { .. } => Err(IpcError::new("offline", "synthetic")),
                    other => panic!("unexpected call {other:?}"),
                }),
                cx,
            );
            let notifier = Box::new(notifier.clone());
            let host = NotificationHost::attach(daemon.clone(), notifier, dir.path().into(), cx);
            (host, daemon)
        });
        let mut receive = |event| {
            daemon.update(cx, |daemon, cx| daemon.received(event, cx));
            cx.run_until_parked();
            host.read_with(cx, |host, _| {
                host.fallbacks().keys().cloned().collect::<Vec<_>>()
            })
        };
        let notice = |id: &str| {
            Event::Notification(NotificationRequest {
                notice: None,
                id: id.into(),
                title: "Possible browser call".into(),
                body: "Synthetic body".into(),
                actions: Vec::new(),
                meeting_id: None,
            })
        };
        let state = |recording: serde_json::Value| {
            Event::State(Box::new(
                serde_json::from_value(serde_json::json!({
                    "pid": 123, "version": "synthetic", "protocol": broscribe_ipc::PROTOCOL_VERSION,
                    "library": "", "recording": recording, "preview": {"state":"off"},
                    "jobs": { "running": null, "waiting": 0, "deferred": 0 },
                    "pending_notifications": []
                }))
                .unwrap(),
            ))
        };
        receive(notice("other-synthetic"));
        assert_eq!(
            receive(notice("browser-call-1")),
            ["browser-call-1", "other-synthetic"]
        );
        assert_eq!(
            receive(notice("browser-call-2")),
            ["browser-call-2", "other-synthetic"]
        );
        let kept = receive(state(serde_json::Value::Null));
        assert_eq!(kept, ["browser-call-2", "other-synthetic"]);
        *notifier.delivery.lock().unwrap() = Some(NotificationDelivery::Pending);
        let pending = "browser-call-3";
        assert_eq!(receive(notice(pending)), kept);
        let recording = serde_json::json!({
            "session_id": "s-20260101-000000-aaaa", "status": "recording",
            "started_at": "2026-01-01T10:00:00+00:00", "elapsed_s": 1.0, "health": {"tracks": []}
        });
        // A permission callback already in the pump can arrive after withdrawal.
        let (callbacks, serial) = host.read_with(cx, |host, _| {
            (host.callbacks.clone(), host.deliveries[pending].serial)
        });
        daemon.update(cx, |daemon, cx| daemon.received(state(recording), cx));
        callbacks
            .unbounded_send((
                Some(serial),
                NotificationAction {
                    id: pending.into(),
                    action: "__denied".into(),
                },
            ))
            .unwrap();
        cx.run_until_parked();
        assert!(!notifier.act(pending, "__denied"));
        host.read_with(cx, |host, _| {
            assert!(!host.state.pending.contains_key(pending));
            assert!(!host.deliveries.contains_key(pending));
            assert_eq!(
                host.fallbacks()
                    .keys()
                    .map(String::as_str)
                    .collect::<Vec<_>>(),
                ["other-synthetic"]
            );
        });
    }

    #[test]
    fn no_remaining_reviews_does_not_imply_every_speaker_was_named() {
        let request = NotificationRequest {
            id: "final-synthetic".into(),
            notice: Some(broscribe_ipc::NoticeKind::FinalTranscript {
                title: Some("Atlas".into()),
                speakers: 0,
            }),
            title: String::new(),
            body: String::new(),
            actions: Vec::new(),
            meeting_id: Some("m-000123".into()),
        };
        for (locale, expected) in [
            (Locale::EnUs, "No speakers left to review in “Atlas”."),
            (
                Locale::FrFr,
                "Il ne reste aucun intervenant à vérifier dans « Atlas ».",
            ),
            (
                Locale::PtBr,
                "Não há mais falantes para revisar em “Atlas”.",
            ),
        ] {
            assert_eq!(localize_notice(&request, locale).body, expected);
        }
    }

    #[test]
    fn denied_update_notifications_leave_the_main_window_banner_as_the_only_fallback() {
        let mut state = FallbackState::default();
        let id = "update-available-11";
        let request = NotificationRequest {
            notice: None,
            id: id.into(),
            title: "A synthetic update".into(),
            body: String::new(),
            actions: Vec::new(),
            meeting_id: None,
        };
        assert!(!state.delivered(request, NotificationDelivery::Pending));
        assert!(state.pending.contains_key(id));
        assert!(!state.denied(id));
        assert!(state.fallbacks.is_empty());
    }

    #[test]
    fn denial_preserves_prompt_until_explicit_action_or_daemon_dismissal() {
        let mut state = FallbackState::default();
        assert!(!state.delivered(prompt(), NotificationDelivery::Pending));
        assert!(state.denied("synthetic-ask"));
        assert!(state.fallbacks.contains_key("synthetic-ask"));
        assert!(!state.denied("synthetic-ask"));
        assert!(state.dismiss("synthetic-ask"));
        assert!(state.fallbacks.is_empty());
        assert!(!state.denied("synthetic-ask"));
    }
    #[test]
    fn immediate_denial_badges_but_success_never_auto_records() {
        let mut state = FallbackState::default();
        assert!(state.delivered(prompt(), NotificationDelivery::Denied));
        assert_eq!(state.fallbacks.len(), 1);
        state.dismiss("synthetic-ask");
        assert!(!state.delivered(prompt(), NotificationDelivery::Delivered));
        assert!(state.fallbacks.is_empty());
        assert_eq!(state.pending.len(), 1);
    }
    #[test]
    fn snapshot_removes_stale_fallbacks_and_preserves_live_prompts() {
        let mut state = FallbackState::default();
        state.delivered(prompt(), NotificationDelivery::Denied);
        assert!(state.reconcile(&[prompt()]).is_empty());
        assert_eq!(state.fallbacks.len(), 1);
        assert_eq!(state.reconcile(&[]), vec!["synthetic-ask"]);
        assert!(state.pending.is_empty());
        assert!(state.fallbacks.is_empty());
    }
    #[test]
    fn banner_open_keeps_record_controls_and_meeting_open_is_accepted() {
        let mut state = FallbackState::default();
        state.delivered(prompt(), NotificationDelivery::Delivered);
        assert!(state.denied("synthetic-ask"));
        assert_eq!(state.fallbacks["synthetic-ask"].actions[0].id, "record");
        assert_eq!(state.fallbacks["synthetic-ask"].actions[1].id, "ignore");
        let mut ready = prompt();
        ready.actions.clear();
        ready.meeting_id = Some("m_synthetic".into());
        assert!(FallbackState::accepts(&ready, "open"));
        assert!(!FallbackState::accepts(&ready, "record"));
    }
    #[test]
    fn local_dismiss_does_not_resurrect_from_snapshot_or_redelivery() {
        let mut state = FallbackState::default();
        let mut notice = prompt();
        notice.actions.clear();
        state.delivered(notice.clone(), NotificationDelivery::Denied);
        assert!(state.dismiss_locally(&notice.id));
        state.reconcile(&[notice.clone()]);
        assert!(!state.delivered(notice, NotificationDelivery::Denied));
        assert!(state.fallbacks.is_empty());
        assert!(notification_not_found(&IpcError::new(
            "not_found",
            "notification expired"
        )));
        // The code decides, never words in the message.
        assert!(!notification_not_found(&IpcError::new(
            crate::daemon::AGENT_UNREACHABLE,
            "transport disconnected (not_found)"
        )));
    }
    #[test]
    fn daemon_notice_without_actions_survives_state_snapshots() {
        let mut state = FallbackState::default();
        let stopped = NotificationRequest {
            notice: None,
            id: "stopped-0000abcd".into(),
            title: "Recording stopped".into(),
            body: "Synthetic: disk below 500 MB".into(),
            actions: Vec::new(),
            meeting_id: None,
        };
        assert!(!FallbackState::daemon_tracked(&stopped));
        assert!(FallbackState::daemon_tracked(&prompt()));
        assert!(state.delivered(stopped.clone(), NotificationDelivery::Denied));
        state.delivered(prompt(), NotificationDelivery::Denied);
        // A snapshot without either withdraws only the daemon-tracked ask.
        assert_eq!(state.reconcile(&[]), vec!["synthetic-ask"]);
        assert!(state.reconcile(&[]).is_empty());
        assert!(state.fallbacks.contains_key(&stopped.id));
        assert!(state.pending.contains_key(&stopped.id));
        // The user still dismisses it explicitly.
        assert!(state.dismiss_locally(&stopped.id));
        assert!(state.fallbacks.is_empty());
    }
    #[test]
    fn only_the_record_and_ignore_ask_is_a_meeting_prompt() {
        let notice = |id: &str, title: &str, buttons: &[(&str, &str)], meeting: Option<&str>| {
            NotificationRequest {
                notice: None,
                id: id.into(),
                title: title.into(),
                body: "Synthetic".into(),
                actions: buttons
                    .iter()
                    .map(|&(id, label)| broscribe_ipc::NotificationButton {
                        id: id.into(),
                        label: label.into(),
                    })
                    .collect(),
                meeting_id: meeting.map(Into::into),
            }
        };
        assert!(FallbackState::is_meeting_prompt(&prompt()));
        for request in [
            notice("stopped-0000abcd", "Recording stopped", &[], None),
            notice("caption-tip", "Captions help with names", &[], None),
            notice(
                "ready-synthetic",
                "Final transcript ready",
                &[("open", "Open")],
                Some("m-0000a1"),
            ),
            notice(
                "generation-synthetic-1",
                "Summary ready — Synthetic sync",
                &[("open", "Open")],
                Some("m-0000a1"),
            ),
            notice(
                "integration-reauth-synthetic",
                "Sign-in required",
                &[("open", "Sign in")],
                None,
            ),
            // A button other than Open doesn't make a notice an ask.
            notice(
                "failed-synthetic",
                "Summary failed",
                &[("retry", "Retry"), ("open", "Open")],
                Some("m-0000a1"),
            ),
            notice(
                "reminder-synthetic",
                "Synthetic sync starts soon",
                &[("snooze", "Snooze")],
                None,
            ),
            // It takes both buttons: `record` or `ignore` alone isn't the ask.
            notice(
                "record-only-synthetic",
                "Meeting detected",
                &[("record", "Record")],
                None,
            ),
            notice(
                "ignore-only-synthetic",
                "Meeting detected",
                &[("ignore", "Ignore")],
                None,
            ),
        ] {
            assert!(
                !FallbackState::is_meeting_prompt(&request),
                "{}",
                request.title
            );
        }
    }
    #[test]
    fn caption_tip_is_relevant_and_claimed_only_once_across_restarts() {
        let notice = AppNotice::CaptionTip.request_in(Locale::EnUs);
        let title = if broscribe_platform_native::NativePlatform::host_platform()
            == broscribe_platform::HostPlatform::MacOs
        {
            "Captions Help with Names"
        } else {
            "Captions help with names"
        };
        assert_eq!(notice.title, title);
        assert_eq!(
            notice.body,
            "For your next meeting, turn on captions in the meeting app. BroScribe can use named captions to help identify speakers."
        );
        assert!(caption_capable("teams"));
        assert!(caption_capable("meet-chrome"));
        assert!(!caption_capable("synthetic-unsupported-app"));
        let dir = tempfile::tempdir().unwrap();
        assert!(claim_caption_tip(dir.path()).unwrap());
        assert!(!claim_caption_tip(dir.path()).unwrap());
    }
    #[test]
    fn local_tip_survives_daemon_snapshot_and_can_be_dismissed() {
        let mut state = FallbackState::default();
        let mut tip = prompt();
        tip.actions.clear();
        state.local.insert(tip.id.clone());
        state.delivered(tip.clone(), NotificationDelivery::Denied);
        assert!(state.reconcile(&[]).is_empty());
        assert!(state.fallbacks.contains_key(&tip.id));
        assert!(state.dismiss_locally(&tip.id));
        assert!(state.pending.is_empty());
        assert!(state.fallbacks.is_empty());
    }
    #[test]
    fn local_generation_notice_survives_snapshots_and_opens_its_meeting() {
        let mut state = FallbackState::default();
        let ready = NotificationRequest {
            notice: None,
            id: "generation-synthetic-1".into(),
            title: "Summary ready — Synthetic sync".into(),
            body: "Open the meeting to read it.".into(),
            actions: vec![broscribe_ipc::NotificationButton {
                id: "open".into(),
                label: "Open".into(),
            }],
            meeting_id: Some("m-0000a1".into()),
        };
        // What `post_local` does before submitting.
        state.local.insert(ready.id.clone());
        assert!(state.delivered(ready.clone(), NotificationDelivery::Denied));
        // Daemon-tracked by shape (meeting, actions), yet the agent never
        // lists it: a snapshot keeps it.
        assert!(FallbackState::daemon_tracked(&ready));
        assert!(state.reconcile(&[]).is_empty());
        assert!(state.fallbacks.contains_key(&ready.id));
        assert!(FallbackState::accepts(&ready, "open"));
        assert!(state.dismiss_locally(&ready.id));
        assert!(state.pending.is_empty());
    }
    #[test]
    fn refresh_updates_retained_pending_and_fallback_notices_without_reposting() {
        let mut state = FallbackState::default();
        let mut shown = prompt();
        shown.body = "Meeting app started “Synthetic sync”.".into();
        assert!(state.delivered(shown.clone(), NotificationDelivery::Denied));
        assert!(!state.refresh(std::slice::from_ref(&shown)));

        let mut hidden = shown;
        hidden.body = "A meeting app is using the microphone.".into();
        assert!(state.refresh(std::slice::from_ref(&hidden)));
        assert_eq!(state.pending[&hidden.id].body, hidden.body);
        assert_eq!(state.fallbacks[&hidden.id].body, hidden.body);
    }
}
