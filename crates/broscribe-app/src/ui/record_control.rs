//! The toolbar's recording requests and the small snapshot it paints.
use std::time::{Duration, Instant};

use crate::ui::kit::Button;
use broscribe_ipc::{Call, CaptureWarning, DiskLevel, RecordingStatus, StoppedRecordingState};
use gpui::component::button::{ButtonCustomVariant, ButtonVariants as _};
use gpui::component::{ActiveTheme as _, Disableable as _, Sizable as _};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, AppContext as _, Context, Div, Entity, FocusHandle, FontWeight, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, Role, SharedString, Styled as _, Subscription, Task,
    Window, div,
};

use crate::daemon::{DaemonClient, agent_error_text_in};
use crate::i18n::{self, Key, Locale};
use crate::jobs::failure_text;
use crate::launch::{AgentRecovery, AgentStartStatus, AgentStarter};
use crate::menu::{BeginRecording, PauseOrResumeRecording, ShowRecordingControls};
use crate::state::{AppEvent, AppState};

use super::type_scale::{TextRole, TextRoleExt as _, tabular};
use super::{Spoken as _, assets, brand, format, icons, kit, text_line};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SavingPhase {
    Automatic,
    Queued,
    Transcribing,
    Retrying,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SavingStatus {
    Queued,
    Transcribing(Option<u8>),
    Retrying,
    Failed,
}

impl SavingStatus {
    const fn phase_key(self) -> SavingPhase {
        match self {
            Self::Queued => SavingPhase::Queued,
            Self::Transcribing(_) => SavingPhase::Transcribing,
            Self::Retrying => SavingPhase::Retrying,
            Self::Failed => SavingPhase::Failed,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SavingDisplay {
    /// Stable phase name without fast-changing percentages or countdowns, safe
    /// for a live `Role::Status` region (design §4.2).
    phase: String,
    /// Full visible status text shown on the button (non-live `Role::Label`).
    visible: String,
}

impl SavingStatus {
    fn phase_text(self, locale: Locale) -> String {
        match self {
            Self::Queued => i18n::t_in(locale, Key::RecordSavingQueued).to_owned(),
            Self::Transcribing(_) => i18n::t_in(locale, Key::RecordSavingTranscribing).to_owned(),
            Self::Retrying => i18n::t_in(locale, Key::RecordSavingRetrying).to_owned(),
            Self::Failed => i18n::t_in(locale, Key::RecordSavingFailed).to_owned(),
        }
    }

    fn text(self, locale: Locale) -> String {
        match self {
            Self::Queued => i18n::t_in(locale, Key::RecordSavingQueued).to_owned(),
            Self::Transcribing(Some(percent)) => {
                let percent = format::percent_in(locale, percent);
                i18n::fmt_in(
                    locale,
                    Key::RecordSavingTranscribingPercent,
                    &[("percent", &percent)],
                )
            }
            Self::Transcribing(None) => {
                i18n::t_in(locale, Key::RecordSavingTranscribing).to_owned()
            }
            Self::Retrying => i18n::t_in(locale, Key::RecordSavingRetrying).to_owned(),
            Self::Failed => i18n::t_in(locale, Key::RecordSavingFailed).to_owned(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RecordCommandKind {
    Pause,
    Resume,
    Stop,
}

impl RecordCommandKind {
    const fn key(self) -> Key {
        match self {
            Self::Pause => Key::RecordErrorPause,
            Self::Resume => Key::RecordErrorResume,
            Self::Stop => Key::RecordErrorStop,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum RecordControlFailure {
    StartRefusal(crate::daemon::StartRefusal),
    Command {
        kind: RecordCommandKind,
        cause: String,
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CardPlacement {
    /// D1 Full sidebar: `SidebarRecordSlot` hosts Agent-down and Start/Command
    /// failure cards inline; `RecordBanners` omits both.
    SidebarInline,
    /// D1 Rail, Hidden, Identify, or narrow overlay: `RecordBanners` hosts both
    /// Agent-down and Start/Command failure cards; `SidebarRecordSlot` shows
    /// only the record trigger (or a compact toolbar trigger in Hidden mode).
    #[default]
    AppBanners,
}

/// Layout style for `SidebarRecordSlot` across the sidebar and Hidden-mode toolbar.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum SidebarSlotStyle {
    #[default]
    Full,
    Rail,
    CompactToolbar,
}

impl RecordControlFailure {
    fn text(&self, locale: Locale) -> String {
        match self {
            Self::StartRefusal(refusal) => refusal.words_in(locale),
            Self::Command { kind, cause } => {
                failure_text(i18n::t_in(locale, kind.key()), cause, "")
            }
        }
    }

    fn start_refusal(&self) -> Option<&crate::daemon::StartRefusal> {
        match self {
            Self::StartRefusal(refusal) => Some(refusal),
            Self::Command { .. } => None,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Snapshot {
    connected: bool,
    connecting: bool,
    start_pending: bool,
    incompatible_agent: Option<Option<u32>>,
    active: Option<(String, RecordingStatus)>,
    disk_alert: Option<DiskLevel>,
    saving: Option<(String, SavingStatus)>,
    automatic_save: Option<u64>,
    access: broscribe_ipc::CaptureAccess,
}

impl Snapshot {
    fn read(daemon: &DaemonClient) -> Self {
        let panel = &daemon.panel;
        let saving = panel
            .stopped
            .iter()
            .find(|recording| recording.state.is_pending_save())
            .map(|recording| {
                let status = match recording.state {
                    StoppedRecordingState::Queued { .. } => SavingStatus::Queued,
                    StoppedRecordingState::Running { fraction } => {
                        SavingStatus::Transcribing(fraction.and_then(format::progress_value))
                    }
                    StoppedRecordingState::Retrying { .. } => SavingStatus::Retrying,
                    StoppedRecordingState::Failed { .. } => SavingStatus::Failed,
                    StoppedRecordingState::Discarding { .. } => {
                        unreachable!("excluded by is_pending_save")
                    }
                };
                (recording.session_id.clone(), status)
            });
        let level = panel
            .recording
            .as_ref()
            .and_then(|r| r.health.disk)
            .map(|disk| disk.level);
        let disk_alert = if matches!(level, Some(DiskLevel::Low)) {
            Some(DiskLevel::Low)
        } else if matches!(level, Some(DiskLevel::Warning))
            || panel
                .capture_warnings()
                .any(|warning| matches!(warning, CaptureWarning::DiskLow { .. }))
        {
            Some(DiskLevel::Warning)
        } else {
            None
        };
        Self {
            connected: daemon.connected,
            connecting: daemon.connecting,
            start_pending: daemon.record_start_pending(),
            incompatible_agent: daemon.incompatible_agent,
            access: panel.access,
            disk_alert,
            active: panel
                .recording
                .as_ref()
                .map(|r| (r.session_id.clone(), r.status)),
            saving,
            automatic_save: panel
                .recording
                .as_ref()
                .and_then(|r| Some(r.auto_stop.as_ref()?.pending.as_ref()?.remaining_s)),
        }
    }

    fn session(&self) -> Option<&str> {
        self.active.as_ref().map(|(id, _)| id.as_str())
    }
}

#[derive(Default, PartialEq, Eq)]
struct CaptureTime {
    active: Option<(String, RecordingStatus)>,
    seconds: u64,
}

/// The elapsed display shares the panel's monotonic clock. Only the three
/// small recording views subscribe to it, and the timer stops on pause.
struct CaptureClock {
    time: CaptureTime,
    daemon: Option<Entity<DaemonClient>>,
    tick: Option<Task<()>>,
}

impl CaptureClock {
    fn sync(&mut self, snapshot: &Snapshot, cx: &mut Context<Self>) {
        let active = snapshot.active.as_ref().filter(|_| snapshot.connected);
        let phase = active.map(|(_, phase)| *phase);
        let time = CaptureTime {
            active: active.cloned(),
            seconds: self.seconds(cx),
        };
        if self.time != time {
            self.time = time;
            cx.notify();
        }
        if phase != Some(RecordingStatus::Recording) {
            self.tick = None;
        } else if self.tick.is_none() {
            self.tick = Some(cx.spawn(async move |clock, cx| {
                loop {
                    cx.background_executor().timer(Duration::from_secs(1)).await;
                    if clock
                        .update(cx, |clock, cx| {
                            let seconds = clock.seconds(cx);
                            if seconds != clock.time.seconds {
                                clock.time.seconds = seconds;
                                cx.notify();
                            }
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            }));
        }
    }

    fn seconds(&self, cx: &App) -> u64 {
        self.daemon.as_ref().map_or(0, |daemon| {
            daemon.read(cx).panel.elapsed_s(Instant::now()) as u64
        })
    }

    fn display(&self) -> String {
        format::format_clock(self.time.seconds as f64)
    }
}

pub struct RecordControl {
    state: Entity<AppState>,
    pub(super) focus: FocusHandle,
    recovery_focus: FocusHandle,
    copy_details_focus: FocusHandle,
    start_recovery_focus: FocusHandle,
    daemon: Option<Entity<DaemonClient>>,
    agent: Option<Entity<AgentStarter>>,
    agent_status: AgentStartStatus,
    snapshot: Snapshot,
    clock: Entity<CaptureClock>,
    pending: bool,
    failure: Option<RecordControlFailure>,
    card_placement: CardPlacement,
    slot_style: SidebarSlotStyle,
    _update_status: gpui::Subscription,
    _subscriptions: Vec<Subscription>,
}

impl RecordControl {
    pub(super) fn new(state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        let update_status = crate::views::update::UpdateNotices::observe_hold(cx);
        let daemon = state.read(cx).daemon().cloned();
        let agent = state.read(cx).agent_starter();
        let clock = cx.new(|_| CaptureClock {
            time: CaptureTime::default(),
            daemon: daemon.clone(),
            tick: None,
        });
        let mut subscriptions = Vec::new();
        let mut snapshot = Snapshot::default();
        if let Some(daemon) = &daemon {
            snapshot = Snapshot::read(daemon.read(cx));
            subscriptions.push(cx.observe(daemon, |this, daemon, cx| {
                let peer = daemon.read(cx);
                let snapshot = Snapshot::read(peer);
                if snapshot != this.snapshot {
                    if snapshot.session() != this.snapshot.session() {
                        this.failure = None;
                    }
                    this.snapshot = snapshot;
                    cx.notify();
                }
                this.clock
                    .update(cx, |clock, cx| clock.sync(&this.snapshot, cx));
            }));
        }
        let mut agent_status = AgentStartStatus::Idle;
        if let Some(agent) = &agent {
            agent_status = agent.read(cx).status().clone();
            subscriptions.push(cx.observe(agent, |this, agent, cx| {
                let status = agent.read(cx).status();
                if !this.snapshot.connected && this.agent_status != *status {
                    this.agent_status = status.clone();
                    cx.notify();
                }
            }));
        }
        clock.update(cx, |clock, cx| clock.sync(&snapshot, cx));
        Self {
            state,
            focus: cx.focus_handle(),
            recovery_focus: cx.focus_handle(),
            copy_details_focus: cx.focus_handle(),
            start_recovery_focus: cx.focus_handle(),
            daemon,
            agent,
            agent_status,
            snapshot,
            clock,
            pending: false,
            failure: None,
            card_placement: CardPlacement::AppBanners,
            slot_style: SidebarSlotStyle::Full,
            _update_status: update_status,
            _subscriptions: subscriptions,
        }
    }

    pub fn set_card_placement(&mut self, placement: CardPlacement, cx: &mut Context<Self>) {
        if self.card_placement != placement {
            self.card_placement = placement;
            cx.notify();
        }
    }

    pub(crate) fn set_slot_style(&mut self, style: SidebarSlotStyle, cx: &mut Context<Self>) {
        if self.slot_style != style {
            self.slot_style = style;
            cx.notify();
        }
    }

    fn effective_card_placement(&self) -> CardPlacement {
        if self.card_placement == CardPlacement::SidebarInline
            && self.slot_style == SidebarSlotStyle::Full
        {
            CardPlacement::SidebarInline
        } else {
            CardPlacement::AppBanners
        }
    }

    pub fn in_capture(&self) -> bool {
        self.snapshot.connected && self.snapshot.active.is_some()
    }

    pub(super) fn has_identify_controls(&self) -> bool {
        self.in_capture() || self.saving_phase_key().is_some()
    }

    fn unavailable_status(&self, cx: &App) -> AgentStartStatus {
        let status = self
            .agent
            .as_ref()
            .map_or(&self.agent_status, |agent| agent.read(cx).status());
        self.daemon
            .as_ref()
            .and_then(|daemon| AgentStartStatus::unavailable(daemon.read(cx), status))
            .unwrap_or_else(|| status.clone())
    }

    fn start_disabled_reason(&self, cx: &App) -> Option<String> {
        let locale = i18n::locale(cx);
        if !self.snapshot.connected {
            self.unavailable_status(cx).message_in(locale)
        } else if crate::menu::update_waiting(cx) {
            Some(i18n::t_in(locale, Key::RecordUpdateHeld).to_owned())
        } else {
            None
        }
    }

    fn active_status(&self) -> Option<RecordingStatus> {
        self.snapshot
            .connected
            .then(|| self.snapshot.active.as_ref().map(|(_, status)| *status))
            .flatten()
    }

    fn saving_phase_key(&self) -> Option<SavingPhase> {
        self.snapshot
            .connected
            .then(|| {
                self.snapshot
                    .automatic_save
                    .map(|_| SavingPhase::Automatic)
                    .or_else(|| {
                        self.snapshot
                            .saving
                            .as_ref()
                            .map(|(_, status)| status.phase_key())
                    })
            })
            .flatten()
    }

    fn sending_command(&self) -> bool {
        self.snapshot.connected
            && self.pending
            && self.snapshot.active.is_some()
            && self.failure.is_none()
    }

    fn saving_display(&self, locale: Locale) -> Option<SavingDisplay> {
        self.snapshot
            .connected
            .then(|| {
                self.snapshot
                    .automatic_save
                    .map(|seconds| {
                        let duration = format::seconds_in(locale, seconds);
                        SavingDisplay {
                            phase: i18n::t_in(locale, Key::RecordSavingAutomatic).to_owned(),
                            visible: i18n::fmt_in(
                                locale,
                                Key::RecordSavingInDuration,
                                &[("duration", &duration)],
                            ),
                        }
                    })
                    .or_else(|| {
                        self.snapshot
                            .saving
                            .as_ref()
                            .map(|(_, status)| SavingDisplay {
                                phase: status.phase_text(locale),
                                visible: status.text(locale),
                            })
                    })
            })
            .flatten()
    }

    fn agent_unavailable_parts(
        &self,
        locale: Locale,
        cx: &App,
    ) -> Option<(kit::StatusKind, String, Option<AgentRecovery>, bool)> {
        if self.snapshot.connected {
            return None;
        }
        let status = self.unavailable_status(cx);
        let text = status.message_in(locale)?;
        let kind = if status.is_failure() {
            kit::StatusKind::Failed
        } else if status.is_pending() {
            kit::StatusKind::Pending
        } else {
            kit::StatusKind::Attention
        };
        Some((
            kind,
            text,
            status.recovery(),
            status.copy_details().is_some(),
        ))
    }

    fn wire_agent_recovery_button(
        &self,
        button: Button,
        action: AgentRecovery,
        locale: Locale,
        vertical_card: bool,
    ) -> Button {
        let label = action.label_in(locale, false);
        let button = button
            .outline()
            .track_focus(&self.recovery_focus)
            .accessibility_label(label)
            .disabled(self.agent.is_none());
        let button = if vertical_card {
            button
                .small()
                .h_auto()
                .min_h(kit::CONTROL_SM)
                .max_w_full()
                .py(kit::SPACE_1)
                .child(div().min_w_0().whitespace_normal().text_left().child(label))
        } else {
            button.label(label)
        };
        let agent = self.agent.clone();
        button.on_click(move |_, _, cx| {
            if let Some(agent) = &agent {
                agent.update(cx, |agent, cx| {
                    agent.recover(cx);
                });
            }
        })
    }

    fn wire_agent_copy_details_button(
        &self,
        button: Button,
        locale: Locale,
        vertical_card: bool,
    ) -> Button {
        let label = i18n::t_in(locale, Key::CommonCopyDetails);
        let button = button
            .ghost()
            .track_focus(&self.copy_details_focus)
            .accessibility_label(label);
        let button = if vertical_card {
            button
                .small()
                .h_auto()
                .min_h(kit::CONTROL_SM)
                .max_w_full()
                .py(kit::SPACE_1)
                .child(div().min_w_0().whitespace_normal().text_left().child(label))
        } else {
            button.label(label)
        };
        let agent = self.agent.clone();
        button.on_click(move |_, _, cx| {
            if let Some(agent) = &agent {
                agent.update(cx, |agent, cx| {
                    agent.copy_recovery_details(cx);
                });
            }
        })
    }

    fn agent_unavailable_banner(&self, locale: Locale, cx: &App) -> Option<Div> {
        let (kind, text, recovery, copy_details) = self.agent_unavailable_parts(locale, cx)?;
        Some(
            kit::banner("toolbar-agent-status", kind, kind.role(), text, cx)
                .when_some(recovery, |banner, action| {
                    banner.child(
                        self.wire_agent_recovery_button(
                            Button::new("toolbar-start-recorder")
                                .debug_selector(|| "toolbar-start-recorder".into()),
                            action,
                            locale,
                            false,
                        ),
                    )
                })
                .when(copy_details, |banner| {
                    banner.child(self.wire_agent_copy_details_button(
                        Button::new("toolbar-agent-details"),
                        locale,
                        false,
                    ))
                }),
        )
    }

    fn agent_unavailable_sidebar_card(&self, locale: Locale, cx: &App) -> Option<Div> {
        let (kind, text, recovery, copy_details) = self.agent_unavailable_parts(locale, cx)?;
        let theme = cx.theme();
        let has_buttons = recovery.is_some() || copy_details;
        let card = div()
            .id("sidebar-agent-card")
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(kit::SPACE_2)
            .p(kit::SPACE_2)
            .border_1()
            .border_color(if kind == kit::StatusKind::Failed {
                theme.danger
            } else {
                theme.border
            })
            .rounded(kit::RADIUS_INSET)
            .bg(theme.background)
            .child(kit::status_without_wait_clock(
                "sidebar-agent-status",
                kind,
                text,
                cx,
            ))
            .when(has_buttons, |card| {
                card.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .items_start()
                        .gap(kit::SPACE_1)
                        .when_some(recovery, |buttons, action| {
                            buttons.child(
                                self.wire_agent_recovery_button(
                                    Button::new("sidebar-start-recorder")
                                        .debug_selector(|| "sidebar-start-recorder".into()),
                                    action,
                                    locale,
                                    true,
                                ),
                            )
                        })
                        .when(copy_details, |buttons| {
                            buttons.child(self.wire_agent_copy_details_button(
                                Button::new("sidebar-agent-details"),
                                locale,
                                true,
                            ))
                        }),
                )
            });
        Some(div().w_full().min_w_0().child(card))
    }

    fn failure_parts(
        &self,
        locale: Locale,
    ) -> Option<(
        String,
        Option<String>,
        Option<&crate::daemon::StartRefusal>,
        String,
    )> {
        let failure = self.failure.as_ref()?;
        let full = failure.text(locale);
        match failure {
            RecordControlFailure::StartRefusal(refusal) => Some((
                i18n::t_in(locale, Key::RecordErrorStartHeading).to_owned(),
                Some(refusal.cause_in(locale)),
                Some(refusal),
                full,
            )),
            RecordControlFailure::Command { kind, cause } => Some((
                i18n::t_in(locale, kind.key()).to_owned(),
                (!cause.is_empty()).then(|| cause.clone()),
                None,
                full,
            )),
        }
    }

    fn failure_banner(&self, locale: Locale, cx: &App) -> Option<Div> {
        let (_, _, refusal, full) = self.failure_parts(locale)?;
        Some(
            kit::banner(
                "banners-record-failure",
                kit::StatusKind::Failed,
                Role::Alert,
                full,
                cx,
            )
            .children(
                refusal
                    .and_then(|refusal| {
                        kit::start_recovery_button(
                            "banners-start-recovery",
                            refusal,
                            &self.state,
                            cx,
                        )
                    })
                    .map(|button| {
                        button
                            .debug_selector(|| "banners-start-recovery".into())
                            .track_focus(&self.start_recovery_focus)
                    }),
            ),
        )
    }

    fn failure_sidebar_card(&self, locale: Locale, cx: &App) -> Option<Div> {
        let (heading, cause, refusal, full) = self.failure_parts(locale)?;
        let theme = cx.theme();
        let card = div()
            .id("sidebar-start-failure")
            .spoken(Role::Alert, full)
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(kit::SPACE_1)
            .p(kit::SPACE_2)
            .border_1()
            .border_color(theme.danger)
            .rounded(kit::RADIUS_INSET)
            .bg(theme.background)
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .whitespace_normal()
                    .text_role(TextRole::Label)
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.danger)
                    .child(heading),
            )
            .when_some(cause, |card, cause| {
                card.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .whitespace_normal()
                        .text_role(TextRole::Caption)
                        .text_color(theme.muted_foreground)
                        .child(cause),
                )
            })
            .when_some(
                refusal
                    .and_then(|refusal| {
                        kit::start_recovery_button(
                            "sidebar-start-recovery",
                            refusal,
                            &self.state,
                            cx,
                        )
                    })
                    .map(|button| {
                        button
                            .debug_selector(|| "sidebar-start-recovery".into())
                            .track_focus(&self.start_recovery_focus)
                    }),
                |card, button| card.child(div().pt(kit::SPACE_1).max_w_full().child(button)),
            );
        Some(div().w_full().min_w_0().child(card))
    }

    fn banners(&self, cx: &App) -> Div {
        let locale = i18n::locale(cx);
        let mut banners = div().flex().flex_col();
        let placement = self.effective_card_placement();
        if !self.snapshot.connected {
            if placement != CardPlacement::SidebarInline {
                banners = banners.children(self.agent_unavailable_banner(locale, cx));
            }
        } else {
            if self.snapshot.active.is_none() {
                banners = banners.children(kit::capture_access_warnings(
                    self.snapshot.access,
                    None,
                    &self.state,
                    cx,
                ));
            }
            if let Some(text) = self
                .snapshot
                .disk_alert
                .and_then(|level| crate::views::panel::disk_alert_text_in(locale, level))
            {
                banners = banners.child(
                    kit::banner(
                        "main-disk-warning",
                        kit::StatusKind::Attention,
                        Role::Alert,
                        text,
                        cx,
                    )
                    .debug_selector(|| "main-disk-warning".into()),
                );
            }
            if placement == CardPlacement::AppBanners {
                banners = banners.children(self.failure_banner(locale, cx));
                if self.sending_command() {
                    banners = banners.child(kit::banner(
                        "banners-record-sending",
                        kit::StatusKind::Pending,
                        Role::Status,
                        i18n::t_in(locale, Key::RecordPendingSending),
                        cx,
                    ));
                }
            }
        }
        banners
    }

    #[cfg(test)]
    pub(super) fn mark_connected(&mut self, cx: &mut Context<Self>) {
        self.snapshot.connected = true;
        cx.notify();
    }

    #[cfg(test)]
    pub(super) fn set_capture_for_test(&mut self, active: bool, cx: &mut Context<Self>) {
        self.snapshot.connected = true;
        self.snapshot.active = active.then(|| ("synthetic".to_owned(), RecordingStatus::Recording));
        self.clock
            .update(cx, |clock, cx| clock.sync(&self.snapshot, cx));
        cx.notify();
    }

    fn request(&mut self, call: Call, session: Option<&str>, cx: &mut Context<Self>) {
        if matches!(call, Call::RecordStart(_)) && crate::menu::update_waiting(cx) {
            return;
        }
        let Some(daemon) = &self.daemon else { return };
        let current = Snapshot::read(daemon.read(cx));
        if self.pending || !current.connected || current.session() != session {
            return;
        }
        let start = session.is_none();
        if start && daemon.read(cx).record_start_pending() {
            return;
        }
        let command_kind = match &call {
            Call::RecordPause { .. } => RecordCommandKind::Pause,
            Call::RecordResume { .. } => RecordCommandKind::Resume,
            _ => RecordCommandKind::Stop,
        };
        let task = daemon.read(cx).request(call, cx);
        let session = session.map(str::to_owned);
        self.pending = true;
        self.failure = None;
        cx.notify();
        if start {
            self.state
                .update(cx, |_, cx| cx.emit(AppEvent::OpenRecordingControls));
        }
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.pending = false;
                if this.snapshot.session() == session.as_deref()
                    && let Err(error) = result
                {
                    if start {
                        let refusal = crate::daemon::start_refusal(
                            &error,
                            crate::ui::setup_window::capture_active(cx),
                        );
                        this.failure = Some(RecordControlFailure::StartRefusal(refusal));
                    } else {
                        this.failure = Some(RecordControlFailure::Command {
                            kind: command_kind,
                            cause: agent_error_text_in(crate::i18n::locale(cx), &error),
                        });
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }
}

fn open_controls(button: Button) -> Button {
    button.on_click(|_, window, cx| {
        window.dispatch_action(Box::new(ShowRecordingControls), cx);
    })
}

fn wire_capture_pause_resume_button(
    control: &Entity<RecordControl>,
    button: Button,
    session: String,
    paused: bool,
    pending: bool,
    compact: bool,
    locale: Locale,
) -> Button {
    let (toggle, toggle_tooltip) = if paused {
        (
            i18n::t_in(locale, Key::RecordActionResume),
            i18n::t_in(locale, Key::RecordTooltipResume),
        )
    } else {
        (
            i18n::t_in(locale, Key::RecordActionPause),
            i18n::t_in(locale, Key::RecordTooltipPause),
        )
    };
    let control = control.clone();
    let button = button
        .icon(if paused { icons::PLAY } else { icons::PAUSE })
        .label(toggle)
        .tooltip_with_action(toggle_tooltip, &PauseOrResumeRecording, None)
        .disabled(pending)
        .on_click(move |_, _, cx| {
            let expected = session.clone();
            let call = if paused {
                Call::RecordResume {
                    session_id: expected.clone(),
                }
            } else {
                Call::RecordPause {
                    session_id: expected.clone(),
                }
            };
            control.update(cx, |control, cx| {
                control.request(call, Some(&expected), cx);
            });
        });
    if compact { button.small() } else { button }
}

fn wire_capture_stop_button(
    control: &Entity<RecordControl>,
    button: Button,
    session: String,
    pending: bool,
    compact: bool,
    locale: Locale,
) -> Button {
    let stop_tooltip = i18n::t_in(locale, Key::RecordTooltipStopAndSave);
    let control = control.clone();
    // Never bind a global shortcut to Stop and save (K19).
    let button = button
        .icon(icons::STOP)
        .label(i18n::t_in(locale, Key::RecordActionStopAndSave))
        .accessibility_label(stop_tooltip)
        .tooltip(stop_tooltip)
        .disabled(pending)
        .on_click(move |_, _, cx| {
            let expected = session.clone();
            let call = Call::RecordStop {
                session_id: expected.clone(),
            };
            control.update(cx, |control, cx| {
                control.request(call, Some(&expected), cx);
            });
        });
    if compact { button.small() } else { button }
}

fn active_mark(paused: bool, cx: &App) -> gpui::AnyElement {
    if paused {
        kit::glyph(assets::STATUS_PAUSED, cx.theme().muted_foreground).into_any_element()
    } else {
        kit::record_dot(false, false, cx).into_any_element()
    }
}

/// D1 sidebar Record slot (wide & rail), observing `RecordControl` and
/// `CaptureClock` so 1 Hz elapsed ticks repaint only this leaf.
pub struct SidebarRecordSlot {
    control: Entity<RecordControl>,
    clock: Entity<CaptureClock>,
    _control: Subscription,
    _clock: Subscription,
}

impl SidebarRecordSlot {
    pub fn new(control: &Entity<RecordControl>, cx: &mut Context<Self>) -> Self {
        let clock = control.read(cx).clock.clone();
        let control_watch = cx.observe(control, |_, _, cx| cx.notify());
        let clock_watch = cx.observe(&clock, |_, _, cx| cx.notify());
        Self {
            control: control.clone(),
            clock,
            _control: control_watch,
            _clock: clock_watch,
        }
    }
}

impl Render for SidebarRecordSlot {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let locale = i18n::locale(cx);
        let clock = self.clock.read(cx);
        let control = self.control.read(cx);
        let style = control.slot_style;
        let elapsed = clock.display();
        let active = clock.time.active.as_ref().cloned();
        let trigger = if let Some((session, status)) = active {
            let paused = status == RecordingStatus::Paused;
            let status_label = i18n::t_in(
                locale,
                if paused {
                    Key::RecordStatusPaused
                } else {
                    Key::RecordStatusRecording
                },
            );
            let a11y_label = i18n::fmt_in(
                locale,
                Key::RecordToolbarActiveA11y,
                &[("status", status_label), ("elapsed", &elapsed)],
            );
            let (active_fill, active_border) = {
                let colours = brand::brand(cx);
                if paused {
                    (colours.warning_soft, colours.warning_border)
                } else {
                    (colours.danger_soft, colours.danger_border)
                }
            };
            let button = open_controls(
                Button::new("sidebar-record-active")
                    .track_focus(&control.focus)
                    .custom(
                        ButtonCustomVariant::new(cx)
                            .color(active_fill)
                            .foreground(cx.theme().foreground)
                            .hover(active_fill.opacity(0.85))
                            .active(active_fill.opacity(0.72)),
                    )
                    .bg(active_fill)
                    .border_1()
                    .border_color(active_border)
                    .when(style == SidebarSlotStyle::Full, |button| {
                        button
                            .w_full()
                            .h_auto()
                            .min_h(kit::CONTROL_MD)
                            .py(kit::SPACE_1)
                    })
                    .when(style == SidebarSlotStyle::Rail, |button| button.w_full())
                    .accessibility_label(a11y_label)
                    .child(active_mark(paused, cx)),
            );
            let elapsed_text = format!("· {elapsed}");
            let button = match style {
                SidebarSlotStyle::Rail => button.justify_center().tooltip(i18n::fmt_in(
                    locale,
                    Key::RecordSidebarElapsed,
                    &[("status", status_label), ("elapsed", &elapsed)],
                )),
                SidebarSlotStyle::Full => button.justify_start().child(
                    div()
                        .min_w_0()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(kit::SPACE_1)
                        .child(status_label)
                        .child(div().flex_none().whitespace_nowrap().child(elapsed_text)),
                ),
                SidebarSlotStyle::CompactToolbar => button
                    .justify_start()
                    .child(status_label)
                    .child(div().flex_none().whitespace_nowrap().child(elapsed_text)),
            };
            div()
                .id(SharedString::from(format!(
                    "sidebar-record-slot-{session}-{paused}"
                )))
                .when(style != SidebarSlotStyle::CompactToolbar, |d| {
                    d.w_full().min_w_0()
                })
                .when(style == SidebarSlotStyle::CompactToolbar, |d| d.flex_none())
                .child(button)
                .into_any_element()
        } else {
            let reason = control.start_disabled_reason(cx);
            let starting = control.pending || control.snapshot.start_pending;
            let held = reason.is_some() || starting;
            let visible_words = i18n::t_in(
                locale,
                if starting {
                    Key::RecordButtonStarting
                } else {
                    Key::RecordSidebarStart
                },
            );
            let a11y_base = i18n::t_in(
                locale,
                if starting {
                    Key::RecordButtonStarting
                } else {
                    Key::RecordButtonStart
                },
            );
            let a11y_label = if let Some(reason) = &reason {
                i18n::fmt_in(
                    locale,
                    Key::RecordButtonUnavailableA11y,
                    &[("label", a11y_base), ("reason", reason)],
                )
            } else if starting {
                i18n::t_in(locale, Key::RecordPendingStarting).to_owned()
            } else {
                a11y_base.to_owned()
            };
            let leading = if starting {
                kit::glyph(assets::STATUS_PENDING, cx.theme().muted_foreground).into_any_element()
            } else {
                kit::record_dot(false, held, cx).into_any_element()
            };
            let entity = self.control.clone();
            let mut button = kit::disable_action(
                Button::new("sidebar-record-start")
                    .track_focus(&control.focus)
                    .outline()
                    .when(style != SidebarSlotStyle::CompactToolbar, |button| {
                        button.w_full()
                    })
                    .accessibility_label(a11y_label)
                    .child(leading),
                held,
                cx,
            )
            .on_click(move |_, _, cx| {
                entity.update(cx, |control, cx| {
                    control.request(Call::RecordStart(Default::default()), None, cx);
                });
            });
            button = if let Some(reason) = reason {
                button.tooltip(reason)
            } else if starting {
                button.tooltip(i18n::t_in(locale, Key::RecordPendingStarting))
            } else {
                button.tooltip_with_action(
                    i18n::t_in(locale, Key::RecordButtonStart),
                    &BeginRecording,
                    None,
                )
            };
            let button = match style {
                SidebarSlotStyle::Rail => button.justify_center(),
                SidebarSlotStyle::Full => button
                    .justify_start()
                    .child(div().min_w_0().whitespace_normal().child(visible_words)),
                SidebarSlotStyle::CompactToolbar => button
                    .justify_start()
                    .child(div().flex_none().whitespace_nowrap().child(visible_words)),
            };
            div()
                .when(style != SidebarSlotStyle::CompactToolbar, |d| {
                    d.w_full().min_w_0()
                })
                .when(style == SidebarSlotStyle::CompactToolbar, |d| d.flex_none())
                .child(button)
                .into_any_element()
        };

        let mut slot = if style == SidebarSlotStyle::CompactToolbar {
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(kit::SPACE_1)
                .max_w_full()
        } else {
            div().w_full().min_w_0().flex().flex_col().gap(kit::SPACE_2)
        }
        .child(trigger);

        if style != SidebarSlotStyle::Rail
            && let Some(saving) = control.saving_display(locale)
        {
            let saving_button = Button::new("sidebar-record-saving")
                .ghost()
                .small()
                .when(style == SidebarSlotStyle::Full, |button| {
                    button
                        .w_full()
                        .h_auto()
                        .min_h(kit::CONTROL_SM)
                        .py(kit::SPACE_1)
                        .justify_start()
                })
                .accessibility_label(i18n::fmt_in(
                    locale,
                    Key::RecordShowControlsSuffix,
                    &[("status", &saving.visible)],
                ))
                .child(tabular(
                    text_line("sidebar-record-saving-status", Role::Label, saving.visible)
                        .min_w_0()
                        .whitespace_normal()
                        .text_left(),
                ));
            slot = slot.child(open_controls(saving_button));
        } else if style == SidebarSlotStyle::Rail
            && let Some(seconds) = control
                .snapshot
                .connected
                .then_some(control.snapshot.automatic_save)
                .flatten()
            && let Some(saving) = control.saving_display(locale)
        {
            let short = format::seconds_in(locale, seconds);
            let saving_button = Button::new("sidebar-record-saving")
                .ghost()
                .small()
                .w_full()
                .justify_center()
                .px(kit::SPACE_1)
                .tooltip(saving.visible.clone())
                .accessibility_label(i18n::fmt_in(
                    locale,
                    Key::RecordShowControlsSuffix,
                    &[("status", &saving.visible)],
                ))
                .child(tabular(
                    div()
                        .id("sidebar-record-saving-status")
                        .spoken(Role::Label, saving.visible)
                        .text_role(TextRole::Caption)
                        .whitespace_nowrap()
                        .child(short),
                ));
            slot = slot.child(open_controls(saving_button));
        }
        if style != SidebarSlotStyle::Rail
            && control.effective_card_placement() == CardPlacement::SidebarInline
        {
            if !control.snapshot.connected {
                slot = slot.children(control.agent_unavailable_sidebar_card(locale, cx));
            } else if control.failure.is_some() {
                slot = slot.children(control.failure_sidebar_card(locale, cx));
            } else if control.sending_command() {
                slot = slot.child(kit::status_without_wait_clock(
                    "sidebar-record-sending",
                    kit::StatusKind::Pending,
                    i18n::t_in(locale, Key::RecordPendingSending),
                    cx,
                ));
            }
        }
        slot
    }
}

/// Session-bound capture controls for the interim (and P8) `Route::Live` page.
pub struct LiveRecordControls {
    control: Entity<RecordControl>,
    clock: Entity<CaptureClock>,
    _control: Subscription,
    _clock: Subscription,
}

impl LiveRecordControls {
    pub fn new(control: &Entity<RecordControl>, cx: &mut Context<Self>) -> Self {
        let clock = control.read(cx).clock.clone();
        let control_watch = cx.observe(control, |_, _, cx| cx.notify());
        let clock_watch = cx.observe(&clock, |_, _, cx| cx.notify());
        Self {
            control: control.clone(),
            clock,
            _control: control_watch,
            _clock: clock_watch,
        }
    }
}

impl Render for LiveRecordControls {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let locale = i18n::locale(cx);
        let elapsed = self.clock.read(cx).display();
        let control = self.control.read(cx);
        // Measure wrapped rows at the page width so the next action clears them.
        let mut layout = div()
            .w_full()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(kit::SPACE_2);
        if control.snapshot.connected
            && let Some((session, status)) = &control.snapshot.active
        {
            let paused = *status == RecordingStatus::Paused;
            let status_label = i18n::t_in(
                locale,
                if paused {
                    Key::RecordStatusPaused
                } else {
                    Key::RecordStatusRecording
                },
            );
            let a11y_label = i18n::fmt_in(
                locale,
                Key::RecordToolbarActiveA11y,
                &[("status", status_label), ("elapsed", &elapsed)],
            );
            layout = layout.child(
                div()
                    .id(SharedString::from(format!(
                        "live-controls-{session}-{paused}"
                    )))
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(kit::SPACE_2)
                    .max_w_full()
                    .child(open_controls(
                        Button::new("live-record-active")
                            .ghost()
                            .accessibility_label(a11y_label)
                            .child(active_mark(paused, cx))
                            .child(text_line("live-record-state", Role::Label, status_label))
                            .child(format!("· {elapsed}")),
                    ))
                    .child(wire_capture_pause_resume_button(
                        &self.control,
                        if paused {
                            Button::new("live-record-resume")
                                .debug_selector(|| "live-record-resume".into())
                        } else {
                            Button::new("live-record-pause")
                                .debug_selector(|| "live-record-pause".into())
                        },
                        session.clone(),
                        paused,
                        control.pending,
                        false,
                        locale,
                    ))
                    .child(wire_capture_stop_button(
                        &self.control,
                        Button::new("live-record-stop")
                            .debug_selector(|| "live-record-stop".into()),
                        session.clone(),
                        control.pending,
                        false,
                        locale,
                    )),
            );
        } else {
            let reason = control.start_disabled_reason(cx);
            let starting = control.pending || control.snapshot.start_pending;
            let held = reason.is_some() || starting;
            let words = i18n::t_in(
                locale,
                if starting {
                    Key::RecordButtonStarting
                } else {
                    Key::RecordButtonStart
                },
            );
            let leading = if starting {
                kit::glyph(assets::STATUS_PENDING, cx.theme().muted_foreground).into_any_element()
            } else {
                kit::record_dot(false, held, cx).into_any_element()
            };
            let entity = self.control.clone();
            let start = kit::disable_action(
                Button::new("live-record-start")
                    .outline()
                    .accessibility_label(words)
                    .child(leading)
                    .child(words)
                    .tooltip_with_action(
                        i18n::t_in(locale, Key::RecordButtonStart),
                        &BeginRecording,
                        None,
                    )
                    .when_some(reason, |button, reason| {
                        button
                            .accessibility_label(i18n::fmt_in(
                                locale,
                                Key::RecordButtonUnavailableA11y,
                                &[("label", words), ("reason", &reason)],
                            ))
                            .tooltip(reason)
                    })
                    .on_click(move |_, _, cx| {
                        entity.update(cx, |control, cx| {
                            control.request(Call::RecordStart(Default::default()), None, cx);
                        });
                    }),
                held,
                cx,
            );
            layout = layout.child(start);
        }
        if let Some(saving) = control.saving_display(locale) {
            layout = layout.child(open_controls(
                Button::new("live-record-saving")
                    .ghost()
                    .accessibility_label(i18n::fmt_in(
                        locale,
                        Key::RecordShowControlsSuffix,
                        &[("status", &saving.visible)],
                    ))
                    .child(tabular(text_line(
                        "live-record-saving-status",
                        Role::Label,
                        saving.visible,
                    ))),
            ));
        }
        layout
    }
}

/// Compact session-bound capture controls shown inside `identify_toolbar`
/// whenever capture is active or a recording is saving.
pub struct IdentifyRecordControls {
    control: Entity<RecordControl>,
    clock: Entity<CaptureClock>,
    _control: Subscription,
    _clock: Subscription,
}

impl IdentifyRecordControls {
    pub fn new(control: &Entity<RecordControl>, cx: &mut Context<Self>) -> Self {
        let clock = control.read(cx).clock.clone();
        let control_watch = cx.observe(control, |_, _, cx| cx.notify());
        let clock_watch = cx.observe(&clock, |_, _, cx| cx.notify());
        Self {
            control: control.clone(),
            clock,
            _control: control_watch,
            _clock: clock_watch,
        }
    }
}

impl Render for IdentifyRecordControls {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let locale = i18n::locale(cx);
        let elapsed = self.clock.read(cx).display();
        let control = self.control.read(cx);
        let mut layout = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(kit::SPACE_1)
            .min_w_0()
            .max_w_full();
        if control.snapshot.connected
            && let Some((session, status)) = &control.snapshot.active
        {
            let paused = *status == RecordingStatus::Paused;
            let status_label = i18n::t_in(
                locale,
                if paused {
                    Key::RecordStatusPaused
                } else {
                    Key::RecordStatusRecording
                },
            );
            let a11y_label = i18n::fmt_in(
                locale,
                Key::RecordToolbarActiveA11y,
                &[("status", status_label), ("elapsed", &elapsed)],
            );
            layout = layout.child(
                div()
                    .id(SharedString::from(format!(
                        "identify-controls-{session}-{paused}"
                    )))
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(kit::SPACE_1)
                    .min_w_0()
                    .max_w_full()
                    .child(open_controls(
                        Button::new("identify-record-active")
                            .ghost()
                            .small()
                            .accessibility_label(a11y_label)
                            .child(active_mark(paused, cx))
                            .child(text_line(
                                "identify-record-state",
                                Role::Label,
                                status_label,
                            ))
                            .child(format!("· {elapsed}")),
                    ))
                    .child(wire_capture_pause_resume_button(
                        &self.control,
                        if paused {
                            Button::new("identify-record-resume")
                                .debug_selector(|| "identify-record-resume".into())
                        } else {
                            Button::new("identify-record-pause")
                                .debug_selector(|| "identify-record-pause".into())
                        },
                        session.clone(),
                        paused,
                        control.pending,
                        true,
                        locale,
                    ))
                    .child(wire_capture_stop_button(
                        &self.control,
                        Button::new("identify-record-stop")
                            .debug_selector(|| "identify-record-stop".into()),
                        session.clone(),
                        control.pending,
                        true,
                        locale,
                    )),
            );
        }
        if let Some(saving) = control.saving_display(locale) {
            layout = layout.child(open_controls(
                Button::new("identify-record-saving")
                    .ghost()
                    .small()
                    .accessibility_label(i18n::fmt_in(
                        locale,
                        Key::RecordShowControlsSuffix,
                        &[("status", &saving.visible)],
                    ))
                    .child(tabular(text_line(
                        "identify-record-saving-status",
                        Role::Label,
                        saving.visible,
                    ))),
            ));
        }
        layout
    }
}

/// Persistent shell-level owner for recording and saving live `Role::Status`
/// announcements. Mounted once in `MainWindow` outside sidebar, overlay, and
/// toolbar containers so shell mode transitions keep a stable `GlobalElementId`
/// path and never re-announce unchanged phases.
pub(super) struct RecordAnnouncements {
    control: Entity<RecordControl>,
    _watch: Subscription,
}

impl RecordAnnouncements {
    pub(super) fn new(control: Entity<RecordControl>, cx: &mut Context<Self>) -> Self {
        let read_state = |control: &Entity<RecordControl>, cx: &App| {
            let guard = control.read(cx);
            (guard.active_status(), guard.saving_phase_key())
        };
        let mut last = read_state(&control, cx);
        let watch = cx.observe(&control, move |_, control, cx| {
            let next = read_state(&control, cx);
            if last != next {
                last = next;
                cx.notify();
            }
        });
        Self {
            control,
            _watch: watch,
        }
    }
}

impl Render for RecordAnnouncements {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let locale = i18n::locale(cx);
        let control = self.control.read(cx);
        let active_label = control.active_status().map(|status| {
            i18n::t_in(
                locale,
                if status == RecordingStatus::Paused {
                    Key::RecordStatusPaused
                } else {
                    Key::RecordStatusRecording
                },
            )
        });
        let saving_phase = control.saving_display(locale).map(|saving| saving.phase);
        div()
            .id("record-announcements")
            .absolute()
            .size_0()
            .overflow_hidden()
            .when_some(active_label, |root, label| {
                root.child(
                    div()
                        .id("sidebar-record-state")
                        .absolute()
                        .size_0()
                        .overflow_hidden()
                        .spoken(Role::Status, label),
                )
            })
            .when_some(saving_phase, |root, phase| {
                root.child(
                    div()
                        .id("sidebar-record-saving-phase")
                        .absolute()
                        .size_0()
                        .overflow_hidden()
                        .spoken(Role::Status, phase),
                )
            })
    }
}

pub(super) struct RecordBanners {
    control: Entity<RecordControl>,
    _status: Subscription,
}

impl RecordBanners {
    pub(super) fn new(control: Entity<RecordControl>, cx: &mut Context<Self>) -> Self {
        let mut last = Self::current(&control, cx);
        let status = cx.observe(&control, move |_, control, cx| {
            let next = Self::current(&control, cx);
            if last != next {
                last = next;
                cx.notify();
            }
        });
        Self {
            control,
            _status: status,
        }
    }

    /// `(any_banner, has_focusable_control)` for the banners `RecordBanners` renders.
    pub(super) fn banner_presence(&self, cx: &App) -> (bool, bool) {
        let control = self.control.read(cx);
        let placement = control.effective_card_placement();
        if !control.snapshot.connected {
            if placement == CardPlacement::SidebarInline {
                return (false, false);
            }
            let status = control.unavailable_status(cx);
            let any = status.message().is_some();
            let controls = any
                && ((status.recovery().is_some() && control.agent.is_some())
                    || status.copy_details().is_some());
            return (any, controls);
        }
        let access = control.snapshot.active.is_none()
            && [broscribe_ipc::Track::Mic, broscribe_ipc::Track::System]
                .into_iter()
                .any(|track| control.snapshot.access.denied(track));
        let disk = control.snapshot.disk_alert.is_some();
        let failure = (placement == CardPlacement::AppBanners)
            .then_some(control.failure.as_ref())
            .flatten();
        let sending = placement == CardPlacement::AppBanners && control.sending_command();
        let failure_controls = failure.is_some_and(|failure| {
            failure
                .start_refusal()
                .and_then(|refusal| refusal.recovery)
                .is_some()
        });
        (
            access || disk || failure.is_some() || sending,
            access || failure_controls,
        )
    }

    fn current(
        control: &Entity<RecordControl>,
        cx: &App,
    ) -> (
        CardPlacement,
        Option<AgentStartStatus>,
        broscribe_ipc::CaptureAccess,
        Option<DiskLevel>,
        Option<RecordControlFailure>,
        bool,
    ) {
        let control = control.read(cx);
        let placement = control.effective_card_placement();
        let agent = (placement != CardPlacement::SidebarInline && !control.snapshot.connected)
            .then(|| control.unavailable_status(cx));
        let failure = (placement == CardPlacement::AppBanners)
            .then(|| control.failure.clone())
            .flatten();
        let sending = placement == CardPlacement::AppBanners && control.sending_command();
        let (access, disk_alert) = if control.snapshot.connected {
            (
                if control.snapshot.active.is_none() {
                    control.snapshot.access
                } else {
                    Default::default()
                },
                control.snapshot.disk_alert,
            )
        } else {
            (Default::default(), None)
        };
        (placement, agent, access, disk_alert, failure, sending)
    }
}

impl Render for RecordBanners {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.control.read(cx).banners(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    use broscribe_core::{Library, config::Config};
    use broscribe_ipc::{IpcError, RecordingState, StoppedRecording};
    use broscribe_platform::fakes::FakePaths;
    use gpui::{TestAppContext, VisualTestContext, px};
    use serde_json::{Value, json};

    use crate::daemon::{EventStream, Transport};

    #[derive(Default)]
    struct Recorder(Mutex<Vec<Call>>);

    impl Transport for Recorder {
        fn subscribe(&self) -> Result<Box<dyn EventStream>, IpcError> {
            unreachable!("detached fake")
        }

        fn call(&self, call: Call) -> Result<Value, IpcError> {
            let is_start = matches!(call, Call::RecordStart(_));
            self.0.lock().unwrap().push(call);
            if is_start {
                Err(IpcError::new("busy", "Synthetic recording is busy."))
            } else {
                Ok(json!({}))
            }
        }
    }

    fn recording(id: &str, status: &str) -> RecordingState {
        serde_json::from_value(json!({
            "session_id": id, "status": status, "elapsed_s": 0,
            "started_at": "2026-11-23T00:00:00Z", "health": broscribe_ipc::CaptureHealth::starting(),
        }))
        .unwrap()
    }

    #[gpui::test]
    fn toolbar_recording_is_single_flight_session_bound_and_event_driven(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = cx.new(|cx| {
            AppState::new(
                crate::test_support::app_init_fake(
                    broscribe_platform::resolve_paths(&FakePaths::new(dir.path())).unwrap(),
                    Config::default(),
                    Library::open(dir.path().join("library")).unwrap(),
                    |_, _| Ok(json!({"installed": false})),
                ),
                cx,
            )
        });
        let transport = Arc::new(Recorder::default());
        let daemon = cx.update(|cx| DaemonClient::detached(transport.clone(), cx));
        let agent = cx.new(|cx| AgentStarter::new(state.clone(), daemon.clone(), cx));
        state.update(cx, |state, cx| {
            state.attach_daemon(daemon.clone(), cx);
            state.attach_agent_starter(&agent);
        });
        cx.update(gpui::init);
        struct TestSurface {
            control: Entity<RecordControl>,
            announcements: Entity<RecordAnnouncements>,
            banners: Entity<RecordBanners>,
            sidebar: Entity<SidebarRecordSlot>,
            identify: Entity<IdentifyRecordControls>,
        }
        impl Render for TestSurface {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .flex()
                    .flex_col()
                    .child(self.announcements.clone())
                    .child(self.banners.clone())
                    .child(self.sidebar.clone())
                    .child(self.identify.clone())
            }
        }
        let window = cx.add_window(|_, cx| {
            let control = cx.new(|cx| RecordControl::new(state.clone(), cx));
            TestSurface {
                announcements: cx.new(|cx| RecordAnnouncements::new(control.clone(), cx)),
                banners: cx.new(|cx| RecordBanners::new(control.clone(), cx)),
                sidebar: cx.new(|cx| SidebarRecordSlot::new(&control, cx)),
                identify: cx.new(|cx| IdentifyRecordControls::new(&control, cx)),
                control,
            }
        });
        let control = window
            .root(cx)
            .unwrap()
            .read_with(cx, |surface, _| surface.control.clone());
        let inspect = |cx: &mut TestAppContext, id: &str, expected: &str| {
            VisualTestContext::from_window(window.into(), cx).update(|window, cx| {
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                assert_eq!(tree.nodes[tree.find(id)].name, expected, "{id}");
            });
        };
        let inspect_read = |cx: &mut TestAppContext, id: &str, expected: (&str, &str)| {
            VisualTestContext::from_window(window.into(), cx).update(|window, cx| {
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                assert_eq!(tree.read(tree.find(id)), expected, "{id}");
            });
        };
        inspect(cx, "toolbar-agent-status", "Connecting to BroScribe Agent…");
        inspect(
            cx,
            "sidebar-record-start",
            "Start recording, unavailable. Connecting to BroScribe Agent…",
        );
        daemon.update(cx, |daemon, cx| daemon.lost(None, cx));
        inspect(cx, "toolbar-start-recorder", "Start BroScribe Agent");
        agent.update(cx, |agent, cx| assert!(agent.start(cx)));
        cx.run_until_parked();
        assert_eq!(
            agent.read_with(cx, |agent, _| agent.status().clone()),
            AgentStartStatus::NotInstalled
        );
        inspect(
            cx,
            "toolbar-agent-status",
            &AgentStartStatus::NotInstalled.message().unwrap(),
        );
        inspect(cx, "toolbar-start-recorder", "Set up BroScribe Agent");

        daemon.update(cx, |daemon, cx| {
            daemon.connected = true;
            cx.notify();
        });
        inspect(cx, "sidebar-record-start", "Start recording");
        // A held update suppresses the capture request before it reaches the daemon.
        use crate::views::update::{UpdateNotices, parse_status};
        let set_update = |cx: &mut TestAppContext, held: bool| {
            cx.update(|cx| {
                let install = if held {
                    json!({"fence": 4, "durable": true})
                } else {
                    serde_json::Value::Null
                };
                let snapshot = parse_status(
                    &json!({"update": {"state": "idle"}, "agent": {"running": true, "install": install}}),
                );
                UpdateNotices::global(cx)
                    .update(cx, |notices, cx| notices.set_update_state(&snapshot, cx));
            })
        };
        set_update(cx, true);
        control.update(cx, |control, cx| {
            control.request(Call::RecordStart(Default::default()), None, cx);
            assert!(!control.pending);
        });
        assert!(transport.0.lock().unwrap().is_empty());
        set_update(cx, false);
        control.update(cx, |control, cx| {
            control.request(Call::RecordStart(Default::default()), None, cx);
            control.request(Call::RecordStart(Default::default()), None, cx);
            assert!(control.pending);
        });
        inspect(cx, "sidebar-record-start", "Starting recording…");
        cx.run_until_parked();
        assert_eq!(transport.0.lock().unwrap().len(), 1);
        assert!(control.read_with(cx, |control, _| {
            control
                .failure
                .as_ref()
                .unwrap()
                .text(Locale::EnUs)
                .starts_with("Couldn't start recording.")
        }));

        let observed = std::rc::Rc::new(std::cell::Cell::new(0));
        let _watch = cx.update(|cx| {
            cx.observe(&control, {
                let observed = observed.clone();
                move |_, _| observed.set(observed.get() + 1)
            })
        });
        daemon.update(cx, |daemon, cx| {
            daemon.panel.recording = Some(recording("synthetic-a", "recording"));
            cx.notify();
        });
        inspect_read(cx, "identify-record-state", ("Label", "Recording"));
        inspect_read(cx, "sidebar-record-state", ("Status", "Recording"));
        inspect(cx, "identify-record-pause", "Pause");
        inspect(
            cx,
            "sidebar-record-active",
            "Recording · 0:00 · show recording controls",
        );
        inspect(cx, "identify-record-stop", "Stop and save recording");
        daemon.update(cx, |daemon, cx| {
            daemon.panel.recording.as_mut().unwrap().health.disk =
                Some(broscribe_ipc::DiskHealth {
                    free_bytes: 1000,
                    headroom_s: 5.,
                    level: DiskLevel::Warning,
                });
            cx.notify();
        });
        inspect(
            cx,
            "main-disk-warning",
            crate::views::panel::disk_alert_text(DiskLevel::Warning).unwrap(),
        );
        let after_capture = observed.get();

        daemon.update(cx, |daemon, cx| {
            let state = daemon.panel.recording.as_mut().unwrap();
            state.title = Some("Synthetic meeting".into());
            daemon.panel.meters = [-30, -50];
            cx.notify();
        });
        assert_eq!(observed.get(), after_capture);
        // No daemon event is needed for the visible elapsed time to advance,
        // and 1 Hz ticks notify only the small views, not `RecordControl`.
        daemon.update(cx, |daemon, _| {
            daemon.panel.recording.as_mut().unwrap().elapsed_s = 1.;
        });
        let visual = VisualTestContext::from_window(window.into(), cx);
        visual.executor().advance_clock(Duration::from_secs(1));
        visual.run_until_parked();
        assert_eq!(observed.get(), after_capture);
        inspect(
            cx,
            "sidebar-record-active",
            "Recording · 0:01 · show recording controls",
        );
        inspect(cx, "sidebar-record-state", "Recording");

        control.update(cx, |control, cx| {
            control.request(
                Call::RecordPause {
                    session_id: "synthetic-a".into(),
                },
                Some("synthetic-a"),
                cx,
            );
        });
        cx.run_until_parked();
        daemon.update(cx, |daemon, cx| {
            let mut paused = recording("synthetic-b", "paused");
            paused.elapsed_s = 763.;
            daemon.panel.recording = Some(paused);
            cx.notify();
        });
        inspect_read(cx, "identify-record-state", ("Label", "Paused"));
        inspect_read(cx, "sidebar-record-state", ("Status", "Paused"));
        inspect(cx, "identify-record-resume", "Resume");
        inspect(
            cx,
            "identify-record-active",
            "Paused · 12:43 · show recording controls",
        );
        inspect(
            cx,
            "sidebar-record-active",
            "Paused · 12:43 · show recording controls",
        );
        // Pending recording command feedback follows CardPlacement between AppBanners and SidebarInline.
        control.update(cx, |control, cx| {
            control.pending = true;
            cx.notify();
        });
        inspect_read(
            cx,
            "banners-record-sending",
            ("Status", "Sending recording command…"),
        );
        VisualTestContext::from_window(window.into(), cx).update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(tree.all("sidebar-record-sending").is_empty());
        });
        control.update(cx, |control, cx| {
            control.set_card_placement(CardPlacement::SidebarInline, cx);
        });
        inspect_read(
            cx,
            "sidebar-record-sending",
            ("Status", "Sending recording command…"),
        );
        VisualTestContext::from_window(window.into(), cx).update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(tree.all("banners-record-sending").is_empty());
        });
        control.update(cx, |control, cx| {
            control.set_card_placement(CardPlacement::AppBanners, cx);
            control.pending = false;
            cx.notify();
        });
        control.update(cx, |control, cx| {
            control.request(
                Call::RecordStop {
                    session_id: "synthetic-a".into(),
                },
                Some("synthetic-a"),
                cx,
            );
            control.request(
                Call::RecordResume {
                    session_id: "synthetic-b".into(),
                },
                Some("synthetic-b"),
                cx,
            );
        });
        cx.run_until_parked();
        control.update(cx, |control, cx| {
            control.request(
                Call::RecordStop {
                    session_id: "synthetic-b".into(),
                },
                Some("synthetic-b"),
                cx,
            );
        });
        cx.run_until_parked();
        assert!(matches!(&transport.0.lock().unwrap()[..], [
            Call::RecordStart(_),
            Call::RecordPause { session_id: a },
            Call::RecordResume { session_id: b },
            Call::RecordStop { session_id: c },
        ] if a == "synthetic-a" && b == "synthetic-b" && c == "synthetic-b"));

        daemon.update(cx, |daemon, cx| {
            daemon.panel.recording = None;
            daemon.panel.stopped.push(StoppedRecording {
                session_id: "synthetic-b".into(),
                title: None,
                tags: vec![],
                stopped_at: chrono::Utc::now(),
                stop_reason: None,
                frozen_journal_folder: None,
                state: StoppedRecordingState::Running {
                    fraction: Some(0.42),
                },
            });
            cx.notify();
        });
        let assert_saving = |cx: &mut TestAppContext, visible: &str, phase: &str| {
            VisualTestContext::from_window(window.into(), cx).update(|window, cx| {
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                assert_eq!(
                    tree.read(tree.find("sidebar-record-saving-status")),
                    ("Label", visible)
                );
                assert_eq!(
                    tree.read(tree.find("identify-record-saving-status")),
                    ("Label", visible)
                );
                assert_eq!(
                    tree.read(tree.find("sidebar-record-saving-phase")),
                    ("Status", phase)
                );
            });
        };
        assert_saving(cx, "Transcribing · 42%", "Transcribing");
        daemon.update(cx, |daemon, cx| {
            daemon.panel.stopped[0].state = StoppedRecordingState::Running {
                fraction: Some(0.84),
            };
            cx.notify();
        });
        assert_saving(cx, "Transcribing · 84%", "Transcribing");
        daemon.update(cx, |daemon, cx| {
            let mut active = recording("synthetic-c", "recording");
            active.auto_stop = Some(broscribe_ipc::AutoStopStatus {
                enabled: true,
                app: None,
                generation: 1,
                reader_available: false,
                pending: Some(broscribe_ipc::AutoStopPending {
                    reason: broscribe_ipc::AutoStopReason::MicReleasedTimeout,
                    remaining_s: 5,
                }),
                candidates: vec![],
            });
            daemon.panel.recording = Some(active);
            cx.notify();
        });
        assert_saving(cx, "Saving in 5 s", "Saving automatically");
        daemon.update(cx, |daemon, cx| {
            daemon
                .panel
                .recording
                .as_mut()
                .unwrap()
                .auto_stop
                .as_mut()
                .unwrap()
                .pending
                .as_mut()
                .unwrap()
                .remaining_s = 4;
            cx.notify();
        });
        assert_saving(cx, "Saving in 4 s", "Saving automatically");
        control.update(cx, |control, cx| {
            control.set_slot_style(SidebarSlotStyle::Rail, cx);
        });
        assert_saving(cx, "Saving in 4 s", "Saving automatically");
    }

    #[gpui::test]
    fn record_control_and_banners_relabel_live_on_locale_change(cx: &mut TestAppContext) {
        struct FailingPause;

        impl Transport for FailingPause {
            fn subscribe(&self) -> Result<Box<dyn EventStream>, IpcError> {
                unreachable!("detached fake")
            }

            fn call(&self, call: Call) -> Result<Value, IpcError> {
                if matches!(call, Call::RecordPause { .. }) {
                    Err(IpcError::new("failed", ""))
                } else {
                    Ok(json!({}))
                }
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let state = cx.new(|cx| {
            AppState::new(
                crate::test_support::app_init_fake(
                    broscribe_platform::resolve_paths(&FakePaths::new(dir.path())).unwrap(),
                    Config::default(),
                    Library::open(dir.path().join("library")).unwrap(),
                    |_, _| Ok(json!({"installed": false})),
                ),
                cx,
            )
        });
        let daemon = cx.update(|cx| DaemonClient::detached(Arc::new(FailingPause), cx));
        let agent = cx.new(|cx| AgentStarter::new(state.clone(), daemon.clone(), cx));
        state.update(cx, |state, cx| {
            state.attach_daemon(daemon.clone(), cx);
            state.attach_agent_starter(&agent);
        });
        cx.update(gpui::init);
        struct TestSurface {
            control: Entity<RecordControl>,
            announcements: Entity<RecordAnnouncements>,
            banners: Entity<RecordBanners>,
            sidebar: Entity<SidebarRecordSlot>,
        }
        impl Render for TestSurface {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .flex()
                    .flex_col()
                    .child(self.announcements.clone())
                    .child(self.banners.clone())
                    .child(self.sidebar.clone())
            }
        }
        let window = cx.add_window(|_, cx| {
            let control = cx.new(|cx| RecordControl::new(state.clone(), cx));
            TestSurface {
                announcements: cx.new(|cx| RecordAnnouncements::new(control.clone(), cx)),
                banners: cx.new(|cx| RecordBanners::new(control.clone(), cx)),
                sidebar: cx.new(|cx| SidebarRecordSlot::new(&control, cx)),
                control,
            }
        });
        let control = window
            .root(cx)
            .unwrap()
            .read_with(cx, |surface, _| surface.control.clone());
        let inspect = |cx: &mut TestAppContext, id: &str, expected: &str| {
            VisualTestContext::from_window(window.into(), cx).update(|window, cx| {
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                assert_eq!(tree.nodes[tree.find(id)].name, expected, "{id}");
            });
        };

        cx.update(|cx| i18n::apply_locale(Locale::FrFr, cx));
        inspect(cx, "toolbar-agent-status", "Connexion à BroScribe Agent…");
        inspect(
            cx,
            "sidebar-record-start",
            "Démarrer l’enregistrement, indisponible. Connexion à BroScribe Agent…",
        );

        daemon.update(cx, |daemon, cx| daemon.lost(None, cx));
        inspect(cx, "toolbar-start-recorder", "Démarrer BroScribe Agent");

        daemon.update(cx, |daemon, cx| {
            daemon.connected = true;
            daemon.panel.recording = Some(recording("synthetic-a", "recording"));
            cx.notify();
        });
        control.update(cx, |control, cx| {
            control.request(
                Call::RecordPause {
                    session_id: "synthetic-a".into(),
                },
                Some("synthetic-a"),
                cx,
            );
        });
        cx.run_until_parked();
        inspect(
            cx,
            "banners-record-failure",
            "Impossible de mettre l’enregistrement en pause.",
        );
        cx.update(|cx| i18n::apply_locale(Locale::EnUs, cx));
        inspect(cx, "banners-record-failure", "Couldn't pause recording.");
        cx.update(|cx| i18n::apply_locale(Locale::FrFr, cx));
        inspect(
            cx,
            "banners-record-failure",
            "Impossible de mettre l’enregistrement en pause.",
        );

        daemon.update(cx, |daemon, cx| {
            daemon.panel.recording = None;
            daemon.panel.stopped.push(StoppedRecording {
                session_id: "synthetic-b".into(),
                title: None,
                tags: vec![],
                stopped_at: chrono::Utc::now(),
                stop_reason: None,
                frozen_journal_folder: None,
                state: StoppedRecordingState::Running {
                    fraction: Some(0.42),
                },
            });
            cx.notify();
        });
        VisualTestContext::from_window(window.into(), cx).update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("sidebar-record-saving-status")),
                ("Label", "Transcription · 42\u{00a0}%")
            );
            assert_eq!(
                tree.read(tree.find("sidebar-record-saving-phase")),
                ("Status", "Transcription")
            );
        });
    }

    #[gpui::test]
    fn record_control_start_refusal_localizes_and_relabels_live(cx: &mut TestAppContext) {
        struct FailingStart;

        impl Transport for FailingStart {
            fn subscribe(&self) -> Result<Box<dyn EventStream>, IpcError> {
                unreachable!("detached fake")
            }

            fn call(&self, call: Call) -> Result<Value, IpcError> {
                if matches!(call, Call::RecordStart(_)) {
                    Err(IpcError::new(IpcError::MICROPHONE_PRIVACY, ""))
                } else {
                    Ok(json!({}))
                }
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let state = cx.new(|cx| {
            AppState::new(
                crate::test_support::app_init_fake(
                    broscribe_platform::resolve_paths(&FakePaths::new(dir.path())).unwrap(),
                    Config::default(),
                    Library::open(dir.path().join("library")).unwrap(),
                    |_, _| Ok(json!({"installed": false})),
                ),
                cx,
            )
        });
        let daemon = cx.update(|cx| {
            let daemon = DaemonClient::detached(Arc::new(FailingStart), cx);
            daemon.update(cx, |daemon, cx| {
                daemon.connected = true;
                cx.notify();
            });
            daemon
        });
        let agent = cx.new(|cx| AgentStarter::new(state.clone(), daemon.clone(), cx));
        state.update(cx, |state, cx| {
            state.attach_daemon(daemon.clone(), cx);
            state.attach_agent_starter(&agent);
        });
        cx.update(gpui::init);
        struct BannerHost {
            control: Entity<RecordControl>,
            banners: Entity<RecordBanners>,
        }
        impl Render for BannerHost {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                self.banners.clone()
            }
        }
        let window = cx.add_window(|_, cx| {
            let control = cx.new(|cx| RecordControl::new(state.clone(), cx));
            BannerHost {
                banners: cx.new(|cx| RecordBanners::new(control.clone(), cx)),
                control,
            }
        });
        let control = window
            .root(cx)
            .unwrap()
            .read_with(cx, |host, _| host.control.clone());
        let inspect = |cx: &mut TestAppContext, expected_contains: &str| {
            VisualTestContext::from_window(window.into(), cx).update(|window, cx| {
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                let text = &tree.nodes[tree.find("banners-record-failure")].name;
                assert!(text.contains(expected_contains), "{text:?}");
            });
        };

        cx.update(|cx| i18n::apply_locale(Locale::FrFr, cx));
        control.update(cx, |control, cx| {
            control.request(Call::RecordStart(Default::default()), None, cx);
        });
        cx.run_until_parked();
        inspect(
            cx,
            "Impossible de démarrer l’enregistrement. Autorisez l’accès au microphone",
        );

        cx.update(|cx| i18n::apply_locale(Locale::EnUs, cx));
        inspect(
            cx,
            "Couldn't start recording. Allow microphone access in Settings › Privacy & security › Microphone",
        );

        cx.update(|cx| i18n::apply_locale(Locale::PtBr, cx));
        inspect(
            cx,
            "Não foi possível iniciar a gravação. Permita o acesso ao microfone",
        );
    }

    #[gpui::test]
    fn sidebar_and_banners_place_agent_and_start_failure_exclusively_with_shared_focus(
        cx: &mut TestAppContext,
    ) {
        struct RefusalTransport;
        impl Transport for RefusalTransport {
            fn subscribe(&self) -> Result<Box<dyn EventStream>, IpcError> {
                unreachable!("detached fake")
            }

            fn call(&self, call: Call) -> Result<Value, IpcError> {
                if matches!(call, Call::RecordStart(_)) {
                    Err(IpcError::new(IpcError::MICROPHONE_PRIVACY, ""))
                } else {
                    Ok(json!({}))
                }
            }
        }

        struct Host {
            control: Entity<RecordControl>,
            slot: Entity<SidebarRecordSlot>,
            banners: Entity<RecordBanners>,
        }
        impl Render for Host {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .w(px(640.))
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(div().w(px(220.)).child(self.slot.clone()))
                    .child(self.banners.clone())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let state = cx.new(|cx| {
            AppState::new(
                crate::test_support::app_init_fake(
                    broscribe_platform::resolve_paths(&FakePaths::new(dir.path())).unwrap(),
                    Config::default(),
                    Library::open(dir.path().join("library")).unwrap(),
                    |_, _| Ok(json!({"installed": false})),
                ),
                cx,
            )
        });
        let daemon = cx.update(|cx| DaemonClient::detached(Arc::new(RefusalTransport), cx));
        let agent = cx.new(|cx| AgentStarter::new(state.clone(), daemon.clone(), cx));
        state.update(cx, |state, cx| {
            state.attach_daemon(daemon.clone(), cx);
            state.attach_agent_starter(&agent);
        });
        cx.update(gpui::init);
        let window = cx.add_window(|_, cx| {
            let control = cx.new(|cx| RecordControl::new(state.clone(), cx));
            control.update(cx, |control, cx| {
                control.set_card_placement(CardPlacement::SidebarInline, cx);
            });
            Host {
                slot: cx.new(|cx| SidebarRecordSlot::new(&control, cx)),
                banners: cx.new(|cx| RecordBanners::new(control.clone(), cx)),
                control,
            }
        });
        let (control, _slot, banners) = window.root(cx).unwrap().read_with(cx, |host, _| {
            (
                host.control.clone(),
                host.slot.clone(),
                host.banners.clone(),
            )
        });

        // Disconnected (agent-down): SidebarInline shows sidebar card only;
        // RecordBanners reports (false, false) and renders nothing.
        daemon.update(cx, |daemon, cx| daemon.lost(None, cx));
        VisualTestContext::from_window(window.into(), cx).update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(tree.all("sidebar-agent-status").len(), 1);
            assert!(tree.all("toolbar-agent-status").is_empty());
            assert_eq!(banners.read(cx).banner_presence(cx), (false, false));

            let recovery_focus = control.read(cx).recovery_focus.clone();
            recovery_focus.focus(window, cx);
            crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(recovery_focus.is_focused(window));
        });

        // Flip to AppBanners (e.g. Rail/Hidden): card moves to RecordBanners,
        // disappears from sidebar, banner_presence becomes (true, true), and
        // focus stays on the shared recovery button.
        control.update(cx, |control, cx| {
            control.set_card_placement(CardPlacement::AppBanners, cx);
        });
        VisualTestContext::from_window(window.into(), cx).update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(tree.all("sidebar-agent-status").is_empty());
            assert_eq!(tree.all("toolbar-agent-status").len(), 1);
            assert_eq!(banners.read(cx).banner_presence(cx), (true, true));
            assert!(control.read(cx).recovery_focus.is_focused(window));
        });

        // Flip back to SidebarInline and verify focus stays preserved.
        control.update(cx, |control, cx| {
            control.set_card_placement(CardPlacement::SidebarInline, cx);
        });
        VisualTestContext::from_window(window.into(), cx).update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(tree.all("sidebar-agent-status").len(), 1);
            assert!(tree.all("toolbar-agent-status").is_empty());
            assert_eq!(banners.read(cx).banner_presence(cx), (false, false));
            assert!(control.read(cx).recovery_focus.is_focused(window));
        });

        // Connected + StartRefusal: exclusive placement + shared start_recovery_focus.
        daemon.update(cx, |daemon, cx| {
            daemon.connected = true;
            cx.notify();
        });
        control.update(cx, |control, cx| {
            control.request(Call::RecordStart(Default::default()), None, cx);
        });
        cx.run_until_parked();
        VisualTestContext::from_window(window.into(), cx).update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(tree.all("sidebar-start-failure").len(), 1);
            assert!(tree.all("banners-record-failure").is_empty());
            assert_eq!(tree.all("sidebar-start-recovery").len(), 1);
            assert!(tree.all("banners-start-recovery").is_empty());
            assert_eq!(banners.read(cx).banner_presence(cx), (false, false));

            let start_recovery_focus = control.read(cx).start_recovery_focus.clone();
            start_recovery_focus.focus(window, cx);
            crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(start_recovery_focus.is_focused(window));
        });

        // Even if CardPlacement remains SidebarInline, Rail and CompactToolbar
        // fall back to AppBanners so cards are never hidden everywhere, preserving focus.
        control.update(cx, |control, cx| {
            control.set_card_placement(CardPlacement::SidebarInline, cx);
            control.set_slot_style(SidebarSlotStyle::Rail, cx);
        });
        VisualTestContext::from_window(window.into(), cx).update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(tree.all("sidebar-start-failure").is_empty());
            assert_eq!(tree.all("banners-record-failure").len(), 1);
            assert!(tree.all("sidebar-start-recovery").is_empty());
            assert_eq!(tree.all("banners-start-recovery").len(), 1);
            assert_eq!(banners.read(cx).banner_presence(cx), (true, true));
            assert!(control.read(cx).start_recovery_focus.is_focused(window));
        });

        control.update(cx, |control, cx| {
            control.set_slot_style(SidebarSlotStyle::CompactToolbar, cx);
        });
        VisualTestContext::from_window(window.into(), cx).update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(tree.all("sidebar-start-failure").is_empty());
            assert_eq!(tree.all("banners-record-failure").len(), 1);
            assert_eq!(banners.read(cx).banner_presence(cx), (true, true));
            assert!(control.read(cx).start_recovery_focus.is_focused(window));
        });

        // Returning to Full style brings the failure card back to SidebarInline.
        control.update(cx, |control, cx| {
            control.set_slot_style(SidebarSlotStyle::Full, cx);
        });
        VisualTestContext::from_window(window.into(), cx).update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(tree.all("sidebar-start-failure").len(), 1);
            assert!(tree.all("banners-record-failure").is_empty());
            assert_eq!(banners.read(cx).banner_presence(cx), (false, false));
            assert!(control.read(cx).start_recovery_focus.is_focused(window));
        });
    }

    #[gpui::test]
    fn live_and_identify_record_controls_enforce_session_fencing_and_rail_mode(
        cx: &mut TestAppContext,
    ) {
        struct Surfaces {
            control: Entity<RecordControl>,
            announcements: Entity<RecordAnnouncements>,
            slot: Entity<SidebarRecordSlot>,
            live: Entity<LiveRecordControls>,
            identify: Entity<IdentifyRecordControls>,
        }
        impl Render for Surfaces {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .w(px(720.))
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(self.announcements.clone())
                    .child(div().w(px(220.)).child(self.slot.clone()))
                    .child(self.live.clone())
                    .child(self.identify.clone())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let state = cx.new(|cx| {
            AppState::new(
                crate::test_support::app_init_fake(
                    broscribe_platform::resolve_paths(&FakePaths::new(dir.path())).unwrap(),
                    Config::default(),
                    Library::open(dir.path().join("library")).unwrap(),
                    |_, _| Ok(json!({"installed": false})),
                ),
                cx,
            )
        });
        let transport = Arc::new(Recorder::default());
        let daemon = cx.update(|cx| DaemonClient::detached(transport.clone(), cx));
        let agent = cx.new(|cx| AgentStarter::new(state.clone(), daemon.clone(), cx));
        state.update(cx, |state, cx| {
            state.attach_daemon(daemon.clone(), cx);
            state.attach_agent_starter(&agent);
        });
        cx.update(gpui::init);
        let window = cx.add_window(|_, cx| {
            let control = cx.new(|cx| RecordControl::new(state.clone(), cx));
            Surfaces {
                announcements: cx.new(|cx| RecordAnnouncements::new(control.clone(), cx)),
                slot: cx.new(|cx| SidebarRecordSlot::new(&control, cx)),
                live: cx.new(|cx| LiveRecordControls::new(&control, cx)),
                identify: cx.new(|cx| IdentifyRecordControls::new(&control, cx)),
                control,
            }
        });
        let (control, _slot) = window.root(cx).unwrap().read_with(cx, |surfaces, _| {
            (surfaces.control.clone(), surfaces.slot.clone())
        });

        daemon.update(cx, |daemon, cx| {
            daemon.connected = true;
            cx.notify();
        });
        // Idle state: IdentifyRecordControls is empty; Live & Sidebar show Start/Record.
        VisualTestContext::from_window(window.into(), cx).update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(tree.all("identify-record-active").is_empty());
            assert!(tree.all("identify-record-pause").is_empty());
            assert!(tree.all("identify-record-stop").is_empty());
            assert_eq!(
                tree.nodes[tree.find("live-record-start")].name,
                "Start recording"
            );
            assert_eq!(
                tree.nodes[tree.find("sidebar-record-start")].name,
                "Start recording"
            );
        });

        // Start session A, draw so buttons bind session A, then change daemon
        // to session B WITHOUT notifying/redrawing before clicking stale frame A.
        daemon.update(cx, |daemon, cx| {
            daemon.panel.recording = Some(recording("synthetic-a", "recording"));
            cx.notify();
        });
        let mut visual = VisualTestContext::from_window(window.into(), cx);
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(tree.nodes[tree.find("live-record-pause")].name, "Pause");
            // Live and Identify controls mirror state as non-live Labels so
            // RecordAnnouncements stays the sole live Status owner across routes.
            assert_eq!(
                tree.read(tree.find("live-record-state")),
                ("Label", "Recording")
            );
            assert_eq!(
                tree.read(tree.find("sidebar-record-state")),
                ("Status", "Recording")
            );
            assert_eq!(
                tree.read(tree.find("identify-record-state")),
                ("Label", "Recording")
            );
            assert_eq!(
                tree.nodes[tree.find("identify-record-stop")].name,
                "Stop and save recording"
            );
        });
        assert!(control.read_with(&visual, |c, _| c.in_capture()));
        let live_pause = visual.debug_bounds("live-record-pause").unwrap().center();

        daemon.update(cx, |daemon, _| {
            daemon.panel.recording = Some(recording("synthetic-b", "recording"));
        });
        // Click stale session-a Pause before window redraw: must no-op (K29/K30).
        visual.simulate_mouse_down(live_pause, gpui::MouseButton::Left, gpui::Modifiers::none());
        visual.simulate_mouse_up(live_pause, gpui::MouseButton::Left, gpui::Modifiers::none());
        visual.run_until_parked();
        assert!(transport.0.lock().unwrap().is_empty());

        // Held mouse-down on live-record-stop and identify-record-stop across
        // a notified session replacement and pause transition must not fire on mouse-up.
        daemon.update(cx, |_, cx| cx.notify());
        visual.update(|window, cx| {
            crate::ui::a11y_tree::draw_and_read(window, cx);
        });
        for stop_id in ["live-record-stop", "identify-record-stop"] {
            let center = visual.debug_bounds(stop_id).unwrap().center();
            visual.simulate_mouse_down(center, gpui::MouseButton::Left, gpui::Modifiers::none());
            daemon.update(&mut visual, |daemon, cx| {
                let current = daemon.panel.recording.as_mut().unwrap();
                current.session_id = if current.session_id == "synthetic-b" {
                    "synthetic-c".into()
                } else {
                    "synthetic-d".into()
                };
                cx.notify();
            });
            visual.update(|window, cx| {
                crate::ui::a11y_tree::draw_and_read(window, cx);
            });
            let after = visual.debug_bounds(stop_id).unwrap().center();
            visual.simulate_mouse_up(after, gpui::MouseButton::Left, gpui::Modifiers::none());
            visual.run_until_parked();
            assert!(
                transport.0.lock().unwrap().is_empty(),
                "held {stop_id} fired across session replacement"
            );

            visual.simulate_mouse_down(after, gpui::MouseButton::Left, gpui::Modifiers::none());
            daemon.update(&mut visual, |daemon, cx| {
                let rec = daemon.panel.recording.as_mut().unwrap();
                rec.status = if rec.status == RecordingStatus::Paused {
                    RecordingStatus::Recording
                } else {
                    RecordingStatus::Paused
                };
                cx.notify();
            });
            visual.update(|window, cx| {
                crate::ui::a11y_tree::draw_and_read(window, cx);
            });
            let after_pause = visual.debug_bounds(stop_id).unwrap().center();
            visual.simulate_mouse_up(
                after_pause,
                gpui::MouseButton::Left,
                gpui::Modifiers::none(),
            );
            visual.run_until_parked();
            assert!(
                transport.0.lock().unwrap().is_empty(),
                "held {stop_id} fired across pause transition"
            );
        }

        // Fresh click on Identify Stop sends for the current session ("synthetic-d").
        let identify_stop = visual
            .debug_bounds("identify-record-stop")
            .unwrap()
            .center();
        visual.simulate_mouse_down(
            identify_stop,
            gpui::MouseButton::Left,
            gpui::Modifiers::none(),
        );
        visual.simulate_mouse_up(
            identify_stop,
            gpui::MouseButton::Left,
            gpui::Modifiers::none(),
        );
        visual.run_until_parked();
        assert!(matches!(
            &transport.0.lock().unwrap()[..],
            [Call::RecordStop { session_id }] if session_id == "synthetic-d"
        ));

        // Verify SidebarRecordSlot renders live state across Full, Rail and CompactToolbar modes.
        control.update(cx, |control, cx| {
            control.set_slot_style(SidebarSlotStyle::Rail, cx);
        });
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(tree.all("sidebar-record-active").len(), 1);
            assert_eq!(
                tree.read(tree.find("sidebar-record-state")),
                ("Status", "Recording")
            );
        });
        daemon.update(&mut visual, |daemon, cx| {
            daemon.panel.recording.as_mut().unwrap().status = RecordingStatus::Paused;
            cx.notify();
        });
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("sidebar-record-state")),
                ("Status", "Paused")
            );
        });
        control.update(cx, |control, cx| {
            control.set_slot_style(SidebarSlotStyle::CompactToolbar, cx);
        });
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(tree.all("sidebar-record-active").len(), 1);
            assert_eq!(
                tree.read(tree.find("sidebar-record-state")),
                ("Status", "Paused")
            );
        });

        // Disconnecting while `panel.recording` stays cached flips `in_capture()` to false.
        daemon.update(cx, |daemon, cx| {
            daemon.lost(None, cx);
        });
        assert!(!control.read_with(&visual, |c, _| c.in_capture()));
    }
}
