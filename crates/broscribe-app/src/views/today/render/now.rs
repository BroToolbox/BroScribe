use crate::ui::kit::Button;
use broscribe_core::activity::{ActivityKind, ActivityState, ActivityVerb};
use broscribe_ipc::{CapturePermission, RecordingStatus};
use broscribe_platform::{HostPlatform, SettingsPane, SystemSettingsOpener};
use broscribe_platform_native::NativePlatform;
use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, Context, Div, InteractiveElement as _, IntoElement, ParentElement as _, Role,
    SharedString, StatefulInteractiveElement as _, Styled as _, Window, rems,
};

use super::column;
use crate::menu::{BeginRecording, ShowRecordingControls, update_waiting};
use crate::state::{AppEvent, SettingsPage};
use crate::ui::kit::{self, ActionStyle, ActionVariant, Face, StatusKind};
use crate::ui::{format, timer_line};
use crate::views::today::data::meeting_title;
use crate::views::today::{AgentStartStatus, RecordingCommand, SavingPhase, TodayView};

impl TodayView {
    pub(super) fn start_button(
        &self,
        id: &'static str,
        variant: ActionVariant,
        cx: &Context<Self>,
    ) -> Button {
        let disabled_reason = if self.capture.start_pending {
            Some("BroScribe is starting a recording.".into())
        } else if !self.capture.connected {
            Some("BroScribe Agent is unavailable.".into())
        } else if update_waiting(cx) {
            Some(crate::i18n::t(crate::i18n::Key::RecordUpdateHeld, cx).into())
        } else if self.capture.live.is_some() {
            Some("A recording is already open.".into())
        } else if [
            self.capture.access.microphone,
            self.capture.access.system_audio,
        ]
        .into_iter()
        .any(|permission| {
            matches!(
                permission,
                CapturePermission::Denied
                    | CapturePermission::Restricted
                    | CapturePermission::NotDetermined
            )
        }) {
            Some("Set up audio access to record.".into())
        } else {
            None
        };
        kit::design_button(
            id,
            if self.capture.start_pending {
                "Starting…"
            } else {
                "Start recording"
            },
            ActionStyle {
                variant,
                disabled_reason,
                ..ActionStyle::default()
            },
            cx,
            |_, window, cx| window.dispatch_action(Box::new(BeginRecording), cx),
        )
        .children((!self.capture.start_pending).then(|| kit::record_dot(false, false, cx)))
    }

    pub(super) fn now(&self, empty: bool, cx: &Context<Self>) -> impl IntoElement {
        let mut section = column(kit::SPACE_2)
            .id("today-now")
            .role(Role::Group)
            .aria_label("Now");
        if let Some(live) = self
            .capture
            .live
            .as_ref()
            .filter(|_| self.capture.connected)
        {
            let paused = live.status == RecordingStatus::Paused;
            let face = if paused {
                Face::Paused
            } else {
                Face::Recording
            };
            let mut actions = Vec::new();
            let pending_stop = live
                .auto_stop
                .as_ref()
                .filter(|stop| stop.pending.is_some());
            if let Some(stop) = pending_stop {
                let remaining = self.grace_remaining(cx).unwrap_or_default();
                actions.push(
                    timer_line(
                        "today-grace-countdown",
                        "Saving in",
                        crate::ui::spoken_seconds(remaining),
                        format!("Saving in {}", format::seconds(remaining)),
                    )
                    .into_any_element(),
                );
                actions.push(self.recording_button(
                    "today-keep-recording",
                    "Keep recording",
                    &live.id,
                    RecordingCommand::Keep(stop.generation),
                    cx,
                ));
            } else {
                actions.push(
                    visor_action(
                        "today-show-controls",
                        "Show controls",
                        false,
                        cx,
                        |_, window, cx| window.dispatch_action(Box::new(ShowRecordingControls), cx),
                    )
                    .into_any_element(),
                );
                actions.push(self.recording_button(
                    "today-stop",
                    "Stop and save",
                    &live.id,
                    RecordingCommand::Stop,
                    cx,
                ));
            }
            let mut detail = meeting_title(live.title.as_deref()).to_owned();
            if let Some(stop) = &live.auto_stop
                && let Some(pending) = &stop.pending
            {
                detail.push_str(" · ");
                detail.push_str(&crate::views::panel::auto_stop_reason_in(
                    crate::i18n::locale(cx),
                    pending.reason,
                    stop.app.as_ref(),
                ));
            }
            let grace_generation = pending_stop
                .map(|stop| stop.generation.to_string())
                .unwrap_or_default();
            section = section
                .child(
                    self.today_visor(kit::visor_status(
                        "today-capture-visor",
                        face,
                        None,
                        Some(detail.into()),
                        actions,
                        cx,
                    ))
                    .id(SharedString::from(format!(
                        "today-controls-{}-{paused}-{grace_generation}",
                        live.id
                    ))),
                )
                .children(self.capture_feedback(&live.id, cx));
        } else {
            section = section.child(self.idle_visor(empty, cx));
        }

        let activity = self.state.read(cx).activity().read(cx).items();
        let mut published_titles_by_session: std::collections::HashMap<&str, &str> =
            std::collections::HashMap::new();
        if self.capture.saved_session_actions {
            for item in activity {
                if item.kind != ActivityKind::Transcription || item.state != ActivityState::Failed {
                    continue;
                }
                let Some(meeting) = item.meeting.as_ref() else {
                    continue;
                };
                for action in &item.actions {
                    if action.verb == ActivityVerb::Retry
                        && let Some([record, retry, flag, session]) = action.command.as_deref()
                        && record == "record"
                        && retry == "retry"
                        && flag == "--session"
                    {
                        published_titles_by_session
                            .entry(session.as_str())
                            .or_insert(meeting.title.as_str());
                    }
                }
            }
        }
        for saving in &self.capture.saving {
            let id = saving.id.clone();
            let (face, action) = match saving.phase {
                SavingPhase::Queued => (Face::Waiting, None),
                SavingPhase::Transcribing => (Face::Working, None),
                SavingPhase::Retrying => (Face::Attention, None),
                SavingPhase::LibraryBlocked { .. } if self.capture.saved_session_actions => (
                    Face::Attention,
                    Some(
                        visor_action(
                            format!("today-controls-{id}"),
                            crate::i18n::t_in(
                                crate::i18n::locale(cx),
                                crate::i18n::Key::LibraryWaitingControls,
                            ),
                            false,
                            cx,
                            |_, window, cx| {
                                window.dispatch_action(Box::new(ShowRecordingControls), cx)
                            },
                        )
                        .into_any_element(),
                    ),
                ),
                SavingPhase::LibraryBlocked { .. } => (Face::Attention, None),
                SavingPhase::Failed { retry: true } if self.capture.saved_session_actions => (
                    Face::Failed,
                    Some(self.recording_button(
                        format!("today-retry-{id}"),
                        "Retry",
                        &id,
                        RecordingCommand::Retry,
                        cx,
                    )),
                ),
                SavingPhase::Failed { .. } => (Face::Failed, None),
                SavingPhase::Saved if self.capture.saved_session_actions => {
                    let session = id.clone();
                    let action = saving.meeting.clone().map(|meeting| {
                        visor_action(
                            format!("today-open-saved-{id}"),
                            "Open meeting",
                            false,
                            cx,
                            move |view, _, cx| view.open_saved_meeting(&session, &meeting, cx),
                        )
                        .accessibility_label(format!("Open meeting {}", saving.title))
                        .into_any_element()
                    });
                    (Face::Saved, action)
                }
                SavingPhase::Saved => (Face::Saved, None),
            };
            let published_title = (self.capture.saved_session_actions
                && matches!(saving.phase, SavingPhase::Failed { retry: true }))
            .then(|| published_titles_by_session.get(id.as_str()).copied())
            .flatten();
            let title = published_title.unwrap_or(&saving.title);
            let detail = saving
                .detail
                .as_ref()
                .map_or_else(|| title.to_owned(), |detail| format!("{title}. {detail}"));
            let copy_details = saving.conflict_paths.clone().map(|paths| {
                visor_action(
                    format!("today-copy-conflict-{id}"),
                    "Copy details",
                    false,
                    cx,
                    move |_, _, cx| {
                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(paths.clone()));
                    },
                )
                .into_any_element()
            });
            section = section
                .child(self.today_visor(kit::visor_status(
                    format!("today-saving-visor-{id}"),
                    face,
                    Some(saving.status.clone().into()),
                    Some(detail.into()),
                    action.into_iter().chain(copy_details),
                    cx,
                )))
                .children(self.capture_feedback(&id, cx));
        }
        section
    }

    fn idle_visor(&self, empty: bool, cx: &Context<Self>) -> Div {
        self.today_visor(self.idle_status(empty, cx))
    }

    fn today_visor(&self, visor: Div) -> Div {
        visor.when(!self.layout.compact(), |visor| {
            visor.min_h(rems(5.)).pl(kit::SPACE_6).py(kit::SPACE_3)
        })
    }

    fn idle_status(&self, empty: bool, cx: &Context<Self>) -> Div {
        let blocked =
            |title: Option<SharedString>, reason: String, recovery: Option<AnyElement>| {
                kit::visor_status(
                    "today-capture-visor",
                    Face::CantRecord,
                    title,
                    Some(reason.into()),
                    recovery,
                    cx,
                )
            };
        if update_waiting(cx) && self.capture.connected {
            return blocked(
                None,
                crate::i18n::t(crate::i18n::Key::RecordUpdateHeld, cx).into(),
                Some(
                    visor_action(
                        "today-recover-updates",
                        crate::i18n::t(crate::i18n::Key::RecordRecoveryUpdates, cx),
                        true,
                        cx,
                        |view, _, cx| {
                            view.emit(AppEvent::OpenSettings(Some(SettingsPage::Updates)), cx)
                        },
                    )
                    .into_any_element(),
                ),
            );
        }
        if !self.capture.connected {
            let status = self
                .capture
                .unavailable
                .as_ref()
                .unwrap_or(&AgentStartStatus::Idle);
            let recovery = status
                .recovery()
                .filter(|_| self.agent.is_some())
                .map(|action| {
                    visor_action(
                        "today-recover-agent",
                        action.label_in(crate::i18n::locale(cx), false),
                        true,
                        cx,
                        |view, _, cx| {
                            if let Some(agent) = &view.agent {
                                agent.update(cx, |agent, cx| agent.recover(cx));
                            }
                        },
                    )
                    .into_any_element()
                });
            let reason = status
                .message_in(crate::i18n::locale(cx))
                .unwrap_or_else(|| crate::i18n::t(crate::i18n::Key::AgentStatusIdle, cx).into());
            if status.is_pending() {
                return kit::visor_status(
                    "today-capture-visor",
                    Face::Waiting,
                    Some("Waiting for BroScribe Agent".into()),
                    Some(reason.into()),
                    recovery,
                    cx,
                );
            }
            return blocked(None, reason, recovery);
        }
        let access = self.capture.access;
        for (permission, track, pane, event) in [
            (
                access.microphone,
                "microphone",
                SettingsPane::Microphone,
                AppEvent::OpenMicrophonePrivacy,
            ),
            (
                access.system_audio,
                "system audio",
                SettingsPane::SystemAudio,
                AppEvent::OpenSystemAudioPrivacy,
            ),
        ] {
            match permission {
                CapturePermission::Denied | CapturePermission::Restricted => {
                    let both = access.denied(broscribe_ipc::Track::Mic)
                        && access.denied(broscribe_ipc::Track::System);
                    return blocked(
                        (!both).then(|| "Can’t record both tracks".into()),
                        format!("BroScribe Agent needs {track} access."),
                        permission_recovery_label(&NativePlatform::system_settings(), pane).map(
                            |label| {
                                visor_action(
                                    "today-recover-permission",
                                    label,
                                    true,
                                    cx,
                                    move |view, _, cx| view.emit(event.clone(), cx),
                                )
                                .into_any_element()
                            },
                        ),
                    );
                }
                CapturePermission::NotDetermined => {
                    return blocked(
                        None,
                        format!("Set up {track} access to record."),
                        Some(
                            visor_action(
                                "today-recover-setup",
                                "Continue setup",
                                true,
                                cx,
                                |view, _, cx| view.emit(AppEvent::ShowSetup, cx),
                            )
                            .into_any_element(),
                        ),
                    );
                }
                _ => {}
            }
        }
        let description = match (access.microphone, access.system_audio) {
            (CapturePermission::Granted, CapturePermission::Granted) => {
                Some("Microphone and system audio access are on".into())
            }
            (_, CapturePermission::Unsupported) => {
                Some("System audio capture is unavailable here".into())
            }
            _ => None,
        };
        kit::visor_status(
            "today-capture-visor",
            Face::Ready,
            None,
            description,
            (!empty).then(|| {
                self.start_button("today-start", ActionVariant::VisorPrimary, cx)
                    .into_any_element()
            }),
            cx,
        )
    }

    fn recording_button(
        &self,
        id: impl Into<gpui::ElementId>,
        label: &'static str,
        session: &str,
        command: RecordingCommand,
        cx: &Context<Self>,
    ) -> AnyElement {
        let session = session.to_owned();
        kit::design_button(
            id,
            label,
            ActionStyle {
                variant: ActionVariant::VisorPrimary,
                disabled_reason: (!self.capture.connected
                    || self.recording_pending.contains(&session))
                .then(|| "Recording controls are temporarily unavailable.".into()),
                ..ActionStyle::default()
            },
            cx,
            move |view, _, cx| view.recording_command(session.clone(), command, cx),
        )
        .into_any_element()
    }

    fn capture_feedback(&self, session: &str, cx: &App) -> Option<AnyElement> {
        let id = format!("today-recording-feedback-{session}");
        if self.recording_pending.contains(session) {
            Some(
                kit::status_line(id, StatusKind::Pending, "Sending recording command…", cx)
                    .into_any_element(),
            )
        } else {
            self.recording_feedback.get(session).map(|text| {
                kit::status_line(id, StatusKind::Failed, text.clone(), cx).into_any_element()
            })
        }
    }
}

fn permission_recovery_label(
    settings: &dyn SystemSettingsOpener,
    pane: SettingsPane,
) -> Option<&'static str> {
    if !settings.supports(pane) {
        return None;
    }
    match settings.host_platform() {
        HostPlatform::MacOs => Some("Open System Settings"),
        HostPlatform::Windows => Some("Open privacy settings"),
        HostPlatform::Linux => None,
    }
}

fn visor_action(
    id: impl Into<gpui::ElementId>,
    label: &'static str,
    primary: bool,
    cx: &Context<TodayView>,
    activate: impl Fn(&mut TodayView, &mut Window, &mut Context<TodayView>) + 'static,
) -> crate::ui::kit::Button {
    kit::design_button(
        id,
        label,
        ActionStyle {
            variant: if primary {
                ActionVariant::VisorPrimary
            } else {
                ActionVariant::Visor
            },
            ..ActionStyle::default()
        },
        cx,
        activate,
    )
}

#[cfg(test)]
mod tests {
    use broscribe_platform::fakes::FakeSystemSettings;

    use super::*;

    #[test]
    fn permission_recovery_uses_host_words_and_only_offers_supported_panes() {
        use HostPlatform::{Linux, MacOs, Windows};
        use SettingsPane::{Microphone, SystemAudio};

        for (host, supported, microphone, system_audio) in [
            (
                MacOs,
                vec![Microphone, SystemAudio],
                Some("Open System Settings"),
                Some("Open System Settings"),
            ),
            (
                Windows,
                vec![Microphone],
                Some("Open privacy settings"),
                None,
            ),
            (Linux, vec![], None, None),
        ] {
            let settings = FakeSystemSettings {
                host,
                supported,
                opened: Default::default(),
                notifications_permission: None,
            };
            assert_eq!(permission_recovery_label(&settings, Microphone), microphone);
            assert_eq!(
                permission_recovery_label(&settings, SystemAudio),
                system_audio
            );
        }
    }
}
