//! The native banner and the in-app prompt share copy. IDs and actions
//! always come from the original request, including requests from older agents.
use broscribe_ipc::{NoticeKind, NotificationRequest};
use broscribe_platform::{Notifier, system::NotificationLabels};

use crate::i18n::{self, Key, Locale, MenuKey, PluralKey};
use crate::views::panel;

pub(super) fn configure(notifier: &dyn Notifier, locale: Locale) {
    let t = |key| i18n::t_in(locale, key);
    // Notification Center can keep buttons from an earlier process and
    // language. Open categories have stable IDs derived from those labels.
    let open_titles = Locale::ALL
        .into_iter()
        .flat_map(|lang| {
            [
                Key::LibraryRowOpen,
                Key::ActionsOpenMeeting,
                Key::NotifySigninAction,
            ]
            .map(|key| (i18n::t_in(lang, key), t(key)))
        })
        .collect();
    let labels = NotificationLabels {
        open_titles,
        record: t(Key::TrayPromptRecord),
        ignore: t(Key::TrayPromptIgnore),
        dismiss: t(Key::CommonDismiss),
        open: t(Key::LibraryRowOpen),
        detection: i18n::t_menu_in(locale, MenuKey::NotifyDetectedTitle, false),
        calendar: i18n::t_menu_in(locale, MenuKey::NotifyCalendarTitle, false),
        recording: t(Key::NotifyPreviewRecording),
        meeting: t(Key::NotifyPreviewMeeting),
        app: t(Key::NotifyPreviewApp),
    };
    notifier.set_notification_labels(labels);
}

pub(super) fn heading(locale: Locale, key: MenuKey) -> &'static str {
    let mac = broscribe_platform_native::NativePlatform::host_platform()
        == broscribe_platform::HostPlatform::MacOs;
    i18n::t_menu_in(locale, key, mac)
}

/// The menu only needs the subject, without the sentence about microphone use.
pub(crate) fn prompt_subject(request: &NotificationRequest, locale: Locale) -> String {
    let Some(NoticeKind::MeetingDetected { title, app }) = &request.notice else {
        // Keep the compact menu subject when connected to a legacy agent.
        if request.body == i18n::t_in(Locale::EnUs, Key::NotifyDetectedAnonymous) {
            return i18n::t_in(locale, Key::NotifyDetectedMeeting).to_owned();
        }
        return request
            .body
            .strip_suffix(broscribe_ipc::recording_words::DETECTION_SUFFIX)
            .unwrap_or(&request.body)
            .to_owned();
    };
    let Some(title) = title else {
        return app
            .as_deref()
            .unwrap_or_else(|| i18n::t_in(locale, Key::NotifyDetectedMeeting))
            .to_owned();
    };
    let meeting = quoted(locale, title);
    match app {
        Some(app) => i18n::fmt_in(
            locale,
            Key::NotifyDetectedInApp,
            &[("meeting", &meeting), ("app", app)],
        ),
        None => meeting,
    }
}

fn quoted(locale: Locale, title: &str) -> String {
    i18n::fmt_in(locale, Key::NotifyDetectedNamed, &[("title", title)])
}

pub(crate) fn stop_reason_key(code: &str) -> Key {
    match code {
        "disk_low" => Key::LibraryWaitingDiskLow,
        "disk_check_failed" => Key::LibraryWaitingDiskCheck,
        "capture_device_unavailable" => Key::LibraryWaitingDevice,
        "capture_incomplete" => Key::LibraryWaitingIncomplete,
        "journal_error" => Key::LibraryWaitingWrite,
        "start_failed" => Key::NotifyStopStartFailed,
        _ => Key::LibraryWaitingUnexpected,
    }
}

fn agent_words(request: &NotificationRequest, locale: Locale) -> Option<(MenuKey, String)> {
    let t = |key| i18n::t_in(locale, key);
    let fmt = |key, args: &[(&str, &str)]| i18n::fmt_in(locale, key, args);
    let meeting = |title: &Option<String>| {
        title
            .clone()
            .unwrap_or_else(|| t(Key::CommonUntitledMeeting).to_owned())
    };
    Some(match request.notice.as_ref()? {
        NoticeKind::MeetingDetected {
            title: None,
            app: None,
        } => (
            MenuKey::NotifyDetectedTitle,
            t(Key::NotifyDetectedAnonymous).into(),
        ),
        NoticeKind::MeetingDetected { .. } => (
            MenuKey::NotifyDetectedTitle,
            fmt(
                Key::NotifyDetectedBody,
                &[("meeting", &prompt_subject(request, locale))],
            ),
        ),
        NoticeKind::CalendarReminder {
            title,
            app,
            minutes,
        } => {
            let meeting = title
                .as_deref()
                .map(|name| quoted(locale, name))
                .unwrap_or_else(|| t(Key::NotifyCalendarMeeting).to_owned());
            let when = if *minutes == 0 {
                fmt(Key::NotifyCalendarNow, &[("meeting", &meeting)])
            } else {
                fmt(
                    Key::NotifyCalendarSoon,
                    &[("meeting", &meeting), ("minutes", &minutes.to_string())],
                )
            };
            let body = match app {
                Some(app) => fmt(Key::NotifyCalendarInApp, &[("when", &when), ("app", app)]),
                None => format!("{when}."),
            };
            (MenuKey::NotifyCalendarTitle, body)
        }
        NoticeKind::LongRecording => (
            MenuKey::NotifyRecordingControlsClosedTitle,
            t(Key::NotifyLong).into(),
        ),
        NoticeKind::DiskLow {
            free_bytes,
            headroom_s,
        } => (
            MenuKey::NotifyDiskTitle,
            fmt(
                Key::NotifyDiskBody,
                &[
                    ("space", &crate::ui::format::bytes_in(locale, *free_bytes)),
                    (
                        "time",
                        &crate::ui::format::estimate_in(locale, *headroom_s as f64),
                    ),
                ],
            ),
        ),
        NoticeKind::VoicesWaiting { count } => (
            MenuKey::NotifyVoicesTitle,
            i18n::plural_in(locale, PluralKey::NotifyVoicesBody, *count as u64),
        ),
        NoticeKind::ActionsDue { count } => (
            MenuKey::NotifyActionsTitle,
            i18n::plural_in(locale, PluralKey::NotifyActionsBody, *count as u64),
        ),
        NoticeKind::FinalTranscript { title, speakers } => {
            let name = meeting(title);
            (
                MenuKey::NotifyFinalTitle,
                if *speakers == 0 {
                    fmt(Key::NotifyFinalAll, &[("title", name.as_str())])
                } else {
                    i18n::fmt_plural_in(
                        locale,
                        PluralKey::NotifyFinalSome,
                        *speakers as u64,
                        &[("title", name.as_str())],
                    )
                },
            )
        }
        NoticeKind::SignIn { provider, account } => (
            MenuKey::NotifySigninTitle,
            fmt(
                if *account {
                    Key::NotifySigninAccount
                } else {
                    Key::NotifySigninCalendar
                },
                &[("provider", provider)],
            ),
        ),
        NoticeKind::AutoStopped {
            app,
            call_ended,
            mic_held,
        } => {
            let app = app.as_deref().unwrap_or_else(|| t(Key::NotifyAutoApp));
            let mut body = fmt(
                if *call_ended {
                    Key::NotifyAutoEnded
                } else {
                    Key::NotifyAutoReleased
                },
                &[("app", app)],
            );
            if *mic_held {
                body.push(' ');
                body.push_str(&fmt(Key::NotifyAutoHeld, &[("app", app)]));
            }
            (MenuKey::NotifyAutoTitle, body)
        }
        NoticeKind::AutoStopFailed => (
            MenuKey::NotifyAutoFailedTitle,
            t(Key::NotifyAutoFailed).into(),
        ),
        NoticeKind::BrowserCall { app, browser } => (
            MenuKey::NotifyBrowserTitle,
            fmt(
                Key::NotifyBrowserBody,
                &[("app", app), ("browser", browser)],
            ),
        ),
        NoticeKind::CallEnded { app } => (
            MenuKey::NotifyCallTitle,
            match app {
                Some(app) => fmt(Key::NotifyCallEndedApp, &[("app", app)]),
                None => t(Key::NotifyCallEnded).into(),
            },
        ),
        NoticeKind::AutoRecordFailed { app, code } => {
            let refusal =
                crate::daemon::start_refusal(&broscribe_ipc::IpcError::new(code, ""), false);
            let cause = match refusal.kind {
                crate::daemon::StartRefusalKind::Fallback(_) => t(Key::NotifyCallRetry).into(),
                _ => refusal.cause_in(locale),
            };
            (
                MenuKey::NotifyCallFailedTitle,
                match app {
                    Some(app) => fmt(Key::NotifyCallFailedApp, &[("app", app), ("cause", &cause)]),
                    None => fmt(Key::NotifyCallFailed, &[("cause", &cause)]),
                },
            )
        }
        NoticeKind::RecordingStopped { code } => {
            (MenuKey::NotifyStopTitle, t(stop_reason_key(code)).into())
        }
        NoticeKind::FinalSaveFailed {
            title,
            prefix,
            recovery,
        } => (
            MenuKey::NotifySaveTitle,
            fmt(
                Key::NotifySaveBody,
                &[
                    ("title", &meeting(title)),
                    (
                        "recovery",
                        &panel::final_save_text_in(locale, prefix, recovery),
                    ),
                ],
            ),
        ),
        NoticeKind::SaveConflict { title, cause } => {
            let cause =
                panel::stopped_cause_key(cause).unwrap_or(Key::FeedbackAgentVerifyRecording);
            (
                MenuKey::NotifySaveConflictTitle,
                fmt(
                    Key::NotifySaveConflict,
                    &[("title", &meeting(title)), ("cause", t(cause))],
                ),
            )
        }
        NoticeKind::TranscriptionFailed { title, cause } => {
            let detail = cause
                .as_deref()
                .and_then(panel::stopped_cause_key)
                .map_or_else(String::new, |key| format!(" {}", t(key)));
            (
                MenuKey::NotifySaveTranscribeTitle,
                fmt(
                    Key::NotifySaveTranscribe,
                    &[("title", &meeting(title)), ("cause", &detail)],
                ),
            )
        }
        NoticeKind::Unknown => return None,
    })
}

/// Drop a title from a structured agent request and rebuild its fallback
/// before retaining it. Only the agent can redact legacy free-form text.
pub(super) fn hide_title(request: &mut NotificationRequest) -> bool {
    let Some(
        NoticeKind::MeetingDetected { title, .. }
        | NoticeKind::CalendarReminder { title, .. }
        | NoticeKind::FinalTranscript { title, .. }
        | NoticeKind::FinalSaveFailed { title, .. }
        | NoticeKind::SaveConflict { title, .. }
        | NoticeKind::TranscriptionFailed { title, .. },
    ) = &mut request.notice
    else {
        return false;
    };
    if title.take().is_none() {
        return false;
    }
    if let Some((_, body)) = agent_words(request, Locale::EnUs) {
        request.body = body;
    }
    true
}

pub(crate) fn localize_notice(
    request: &NotificationRequest,
    locale: Locale,
) -> NotificationRequest {
    let mut shown = request.clone();
    if let Some((title, body)) = agent_words(request, locale) {
        shown.title = heading(locale, title).to_owned();
        shown.body = body;
    }
    for button in &mut shown.actions {
        let key = match button.id.as_str() {
            super::RECORD => Key::TrayPromptRecord,
            super::IGNORE => Key::TrayPromptIgnore,
            super::DISMISS => Key::CommonDismiss,
            super::OPEN
                if matches!(request.notice, Some(NoticeKind::SignIn { .. }))
                    || request.id.starts_with(super::REAUTH_PREFIX) =>
            {
                Key::NotifySigninAction
            }
            super::OPEN if request.meeting_id.is_some() => Key::ActionsOpenMeeting,
            _ => continue,
        };
        button.label = i18n::t_in(locale, key).into();
    }
    shown
}

#[cfg(test)]
mod tests {
    use super::*;
    use broscribe_ipc::NotificationButton;

    #[test]
    fn projections_translate_known_notices_without_exposing_diagnostics_or_changing_routes() {
        use NoticeKind::*;
        let private = "/synthetic/private/diagnostic with spaces";
        let request = NotificationRequest {
            id: "synthetic".into(),
            title: "Legacy title".into(),
            body: "Legacy body".into(),
            notice: None,
            meeting_id: Some("m-000123".into()),
            actions: vec![NotificationButton {
                id: "open".into(),
                label: "Open meeting".into(),
            }],
        };
        let cases = [
            MeetingDetected {
                title: None,
                app: None,
            },
            CalendarReminder {
                title: None,
                app: None,
                minutes: 0,
            },
            CalendarReminder {
                title: Some("Atlas".into()),
                app: Some("Orbit".into()),
                minutes: 5,
            },
            LongRecording,
            DiskLow {
                free_bytes: 1_500_000_000,
                headroom_s: 720,
            },
            VoicesWaiting { count: 1 },
            ActionsDue { count: 2 },
            FinalTranscript {
                title: None,
                speakers: 0,
            },
            FinalTranscript {
                title: Some("Atlas {n}".into()),
                speakers: 2,
            },
            SignIn {
                provider: "Synthetic".into(),
                account: false,
            },
            SignIn {
                provider: "Synthetic".into(),
                account: true,
            },
            AutoStopped {
                app: None,
                call_ended: true,
                mic_held: true,
            },
            AutoStopped {
                app: Some("Orbit".into()),
                call_ended: false,
                mic_held: false,
            },
            AutoStopFailed,
            BrowserCall {
                app: "Orbit".into(),
                browser: "Synthetic".into(),
            },
            CallEnded { app: None },
            AutoRecordFailed {
                app: None,
                code: private.into(),
            },
            RecordingStopped {
                code: "disk_low".into(),
            },
            FinalSaveFailed {
                title: None,
                prefix: broscribe_core::activity::FINAL_SAVE_KEPT_CAPTURE.into(),
                recovery: private.into(),
            },
            SaveConflict {
                title: None,
                cause: private.into(),
            },
            TranscriptionFailed {
                title: None,
                cause: Some(private.into()),
            },
        ];
        for notice in cases {
            let sign_in = matches!(notice, SignIn { .. });
            let original = NotificationRequest {
                notice: Some(notice),
                ..request.clone()
            };
            let mut messages = std::collections::BTreeSet::new();
            for locale in Locale::ALL {
                let shown = localize_notice(&original, locale);
                assert_eq!(shown.id, original.id);
                assert_eq!(shown.meeting_id, original.meeting_id);
                assert_eq!(shown.actions[0].id, "open");
                let action = if sign_in {
                    Key::NotifySigninAction
                } else {
                    Key::ActionsOpenMeeting
                };
                assert_eq!(shown.actions[0].label, i18n::t_in(locale, action));
                assert_ne!(shown.title, original.title);
                assert_ne!(shown.body, original.body);
                assert!(!shown.body.contains(private));
                assert!(
                    messages.insert(shown.body.clone()),
                    "{:?} repeated {}",
                    original.notice,
                    shown.body
                );
            }
        }
        let mut legacy = NotificationRequest {
            body: "Orbit is using the microphone.".into(),
            ..request.clone()
        };
        assert_eq!(prompt_subject(&legacy, Locale::FrFr), "Orbit");
        legacy.body = "A meeting is using the microphone.".into();
        assert_eq!(prompt_subject(&legacy, Locale::FrFr), "une réunion");
        for notice in [None, Some(Unknown)] {
            let old = NotificationRequest {
                notice,
                ..request.clone()
            };
            let shown = localize_notice(&old, Locale::FrFr);
            assert_eq!(shown.title, old.title);
            assert_eq!(shown.body, old.body);
            assert_eq!(shown.actions[0].id, "open");
        }
    }
}
