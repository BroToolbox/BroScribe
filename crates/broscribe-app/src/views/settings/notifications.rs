//! Settings › Notifications pane.

use broscribe_core::config::{CALENDAR_LEAD_CHOICES, NotificationsSettings};
use broscribe_platform::{HostPlatform, SettingsPane, SystemSettingsOpener as _};

use crate::i18n::{self, Key, Locale};
use crate::ui::select::{OptionItem, Picker};

use super::render::{
    settings_card, settings_card_row, settings_group, settings_section, switch_setting,
};
use super::*;

#[derive(Clone, Copy)]
enum NotificationToggle {
    MeetingStartedAsk,
    TranscriptReady,
    VoicesWaiting,
    SummaryReady,
    ActionsDueToday,
    LongRecordingReminder,
    Sound,
    ShowMeetingTitle,
}

impl NotificationToggle {
    fn get(self, settings: &NotificationsSettings) -> bool {
        match self {
            Self::MeetingStartedAsk => settings.meeting_started_ask,
            Self::TranscriptReady => settings.transcript_ready,
            Self::VoicesWaiting => settings.voices_waiting,
            Self::SummaryReady => settings.summary_ready,
            Self::ActionsDueToday => settings.actions_due_today,
            Self::LongRecordingReminder => settings.long_recording_reminder,
            Self::Sound => settings.sound,
            Self::ShowMeetingTitle => settings.show_meeting_title,
        }
    }

    fn set(self, settings: &mut NotificationsSettings, on: bool) {
        match self {
            Self::MeetingStartedAsk => settings.meeting_started_ask = on,
            Self::TranscriptReady => settings.transcript_ready = on,
            Self::VoicesWaiting => settings.voices_waiting = on,
            Self::SummaryReady => settings.summary_ready = on,
            Self::ActionsDueToday => settings.actions_due_today = on,
            Self::LongRecordingReminder => settings.long_recording_reminder = on,
            Self::Sound => settings.sound = on,
            Self::ShowMeetingTitle => settings.show_meeting_title = on,
        }
    }
}

fn system_notifications_title(locale: Locale, host: HostPlatform) -> &'static str {
    let key = match host {
        HostPlatform::MacOs => Key::SettingsNotificationsSystemTitleMacos,
        HostPlatform::Windows => Key::SettingsNotificationsSystemTitleWindows,
        HostPlatform::Linux => Key::SettingsNotificationsSystemTitleOther,
    };
    i18n::t_in(locale, key)
}

fn notification_switch_row(
    divided: bool,
    setting_row: Div,
    notice: Option<Stateful<Div>>,
    cx: &App,
) -> Div {
    settings_card_row(divided, cx).child(
        kit::stack()
            .items_stretch()
            .child(setting_row)
            .children(notice),
    )
}

impl SettingsView {
    fn notification_switch(
        &self,
        switch: Switch,
        saving: bool,
        checked: bool,
        apply: impl Fn(&mut SettingsView, bool, &mut Context<Self>) + 'static,
        cx: &Context<Self>,
    ) -> Switch {
        switch
            .when(self.use_vertical_fields(cx), |s| s.large())
            .checked(checked)
            .disabled(saving)
            .on_change(cx.listener(move |this, value: &bool, _, cx| {
                apply(this, *value, cx);
            }))
    }

    pub(super) fn append_notifications_pane(
        &self,
        content: kit::ScrollArea,
        cx: &mut Context<Self>,
    ) -> kit::ScrollArea {
        let locale = i18n::locale(cx);
        let settings = self.state.read(cx).config().notifications.clone();

        let meeting_started_on = NotificationToggle::MeetingStartedAsk.get(&settings);
        let transcript_ready_on = NotificationToggle::TranscriptReady.get(&settings);
        let voices_waiting_on = NotificationToggle::VoicesWaiting.get(&settings);
        let summary_ready_on = NotificationToggle::SummaryReady.get(&settings);
        let actions_due_on = NotificationToggle::ActionsDueToday.get(&settings);
        let long_recording_on = NotificationToggle::LongRecordingReminder.get(&settings);
        let sound_on = NotificationToggle::Sound.get(&settings);
        let show_title_on = NotificationToggle::ShowMeetingTitle.get(&settings);

        let when_card = settings_card(cx)
            .child(
                settings_card_row(false, cx)
                    .child(self.render_calendar_lead_row(locale, &settings, cx)),
            )
            .child(notification_switch_row(
                true,
                switch_setting(
                    "notif-meeting-started-title",
                    "notif-meeting-started-state",
                    i18n::t_in(locale, Key::SettingsNotificationsMeetingStartedTitle),
                    (
                        "notif-meeting-started-note",
                        i18n::t_in(locale, Key::SettingsNotificationsMeetingStartedNote),
                    ),
                    meeting_started_on,
                    self.notification_switch(
                        Switch::new("notif-meeting-started-switch"),
                        self.saving.contains("notif-meeting-started"),
                        meeting_started_on,
                        |this, on, cx| {
                            this.apply_setting(
                                "notif-meeting-started",
                                move |c| {
                                    NotificationToggle::MeetingStartedAsk
                                        .set(&mut c.notifications, on)
                                },
                                cx,
                            );
                        },
                        cx,
                    ),
                    cx,
                ),
                self.setting_notice("notif-meeting-started", cx),
                cx,
            ))
            .child(notification_switch_row(
                true,
                switch_setting(
                    "notif-transcript-ready-title",
                    "notif-transcript-ready-state",
                    i18n::t_in(locale, Key::SettingsNotificationsTranscriptReadyTitle),
                    (
                        "notif-transcript-ready-note",
                        i18n::t_in(locale, Key::SettingsNotificationsTranscriptReadyNote),
                    ),
                    transcript_ready_on,
                    self.notification_switch(
                        Switch::new("notif-transcript-ready-switch"),
                        self.saving.contains("notif-transcript-ready"),
                        transcript_ready_on,
                        |this, on, cx| {
                            this.apply_setting(
                                "notif-transcript-ready",
                                move |c| {
                                    NotificationToggle::TranscriptReady
                                        .set(&mut c.notifications, on)
                                },
                                cx,
                            );
                        },
                        cx,
                    ),
                    cx,
                ),
                self.setting_notice("notif-transcript-ready", cx),
                cx,
            ))
            .child(notification_switch_row(
                true,
                switch_setting(
                    "notif-voices-waiting-title",
                    "notif-voices-waiting-state",
                    i18n::t_in(locale, Key::SettingsNotificationsVoicesWaitingTitle),
                    (
                        "notif-voices-waiting-note",
                        i18n::t_in(locale, Key::SettingsNotificationsVoicesWaitingNote),
                    ),
                    voices_waiting_on,
                    self.notification_switch(
                        Switch::new("notif-voices-waiting-switch"),
                        self.saving.contains("notif-voices-waiting"),
                        voices_waiting_on,
                        |this, on, cx| {
                            this.apply_setting(
                                "notif-voices-waiting",
                                move |c| {
                                    NotificationToggle::VoicesWaiting.set(&mut c.notifications, on)
                                },
                                cx,
                            );
                        },
                        cx,
                    ),
                    cx,
                ),
                self.setting_notice("notif-voices-waiting", cx),
                cx,
            ))
            .child(notification_switch_row(
                true,
                switch_setting(
                    "notif-summary-ready-title",
                    "notif-summary-ready-state",
                    i18n::t_in(locale, Key::SettingsNotificationsSummaryReadyTitle),
                    (
                        "notif-summary-ready-note",
                        i18n::t_in(locale, Key::SettingsNotificationsSummaryReadyNote),
                    ),
                    summary_ready_on,
                    self.notification_switch(
                        Switch::new("notif-summary-ready-switch"),
                        self.saving.contains("notif-summary-ready"),
                        summary_ready_on,
                        |this, on, cx| {
                            this.apply_setting(
                                "notif-summary-ready",
                                move |c| {
                                    NotificationToggle::SummaryReady.set(&mut c.notifications, on)
                                },
                                cx,
                            );
                        },
                        cx,
                    ),
                    cx,
                ),
                self.setting_notice("notif-summary-ready", cx),
                cx,
            ))
            .child(notification_switch_row(
                true,
                switch_setting(
                    "notif-actions-due-title",
                    "notif-actions-due-state",
                    i18n::t_in(locale, Key::SettingsNotificationsActionsDueTitle),
                    (
                        "notif-actions-due-note",
                        i18n::t_in(locale, Key::SettingsNotificationsActionsDueNote),
                    ),
                    actions_due_on,
                    self.notification_switch(
                        Switch::new("notif-actions-due-switch"),
                        self.saving.contains("notif-actions-due"),
                        actions_due_on,
                        |this, on, cx| {
                            this.apply_setting(
                                "notif-actions-due",
                                move |c| {
                                    NotificationToggle::ActionsDueToday
                                        .set(&mut c.notifications, on)
                                },
                                cx,
                            );
                        },
                        cx,
                    ),
                    cx,
                ),
                self.setting_notice("notif-actions-due", cx),
                cx,
            ));

        let always_on = i18n::t_in(locale, Key::SettingsNotificationsAlwaysOn);
        let low_disk_title = i18n::t_in(locale, Key::SettingsNotificationsLowDiskTitle);
        let low_disk_row = kit::field_row(
            "notif-low-disk-title",
            low_disk_title,
            Some((
                "notif-low-disk-note".into(),
                i18n::t_in(locale, Key::SettingsNotificationsLowDiskNote).into(),
            )),
            self.use_vertical_fields(cx),
            |_| {
                kit::badge(kit::BadgeTone::Quiet, always_on, cx)
                    .id("notif-low-disk-state")
                    .spoken(Role::Label, format!("{low_disk_title} · {always_on}"))
            },
            cx,
        );
        let recording_card = settings_card(cx)
            .child(notification_switch_row(
                false,
                switch_setting(
                    "notif-long-recording-title",
                    "notif-long-recording-state",
                    i18n::t_in(locale, Key::SettingsNotificationsLongRecordingTitle),
                    (
                        "notif-long-recording-note",
                        i18n::t_in(locale, Key::SettingsNotificationsLongRecordingNote),
                    ),
                    long_recording_on,
                    self.notification_switch(
                        Switch::new("notif-long-recording-switch"),
                        self.saving.contains("notif-long-recording"),
                        long_recording_on,
                        |this, on, cx| {
                            this.apply_setting(
                                "notif-long-recording",
                                move |c| {
                                    NotificationToggle::LongRecordingReminder
                                        .set(&mut c.notifications, on)
                                },
                                cx,
                            );
                        },
                        cx,
                    ),
                    cx,
                ),
                self.setting_notice("notif-long-recording", cx),
                cx,
            ))
            .child(settings_card_row(true, cx).child(low_disk_row));

        let appearance_card = settings_card(cx)
            .child(notification_switch_row(
                false,
                switch_setting(
                    "notif-sound-title",
                    "notif-sound-state",
                    i18n::t_in(locale, Key::SettingsNotificationsSoundTitle),
                    (
                        "notif-sound-note",
                        i18n::t_in(locale, Key::SettingsNotificationsSoundNote),
                    ),
                    sound_on,
                    self.notification_switch(
                        Switch::new("notif-sound-switch"),
                        self.saving.contains("notif-sound"),
                        sound_on,
                        |this, on, cx| {
                            this.apply_setting(
                                "notif-sound",
                                move |c| NotificationToggle::Sound.set(&mut c.notifications, on),
                                cx,
                            );
                        },
                        cx,
                    ),
                    cx,
                ),
                self.setting_notice("notif-sound", cx),
                cx,
            ))
            .child(notification_switch_row(
                true,
                switch_setting(
                    "notif-show-title-title",
                    "notif-show-title-state",
                    i18n::t_in(locale, Key::SettingsNotificationsShowTitleTitle),
                    (
                        "notif-show-title-note",
                        i18n::t_in(locale, Key::SettingsNotificationsShowTitleNote),
                    ),
                    show_title_on,
                    self.notification_switch(
                        Switch::new("notif-show-title-switch"),
                        self.saving.contains("notif-show-title"),
                        show_title_on,
                        |this, on, cx| {
                            this.apply_setting(
                                "notif-show-title",
                                move |c| {
                                    NotificationToggle::ShowMeetingTitle
                                        .set(&mut c.notifications, on)
                                },
                                cx,
                            );
                        },
                        cx,
                    ),
                    cx,
                ),
                self.setting_notice("notif-show-title", cx),
                cx,
            ));

        content
            .child(self.render_notifications_system_card(locale, cx))
            .child(settings_section(
                "settings-notif-when-heading",
                i18n::t_in(locale, Key::SettingsNotificationsWhenHeading),
                None,
                when_card,
                cx,
            ))
            .child(settings_section(
                "settings-notif-recording-heading",
                i18n::t_in(locale, Key::SettingsNotificationsRecordingHeading),
                None,
                recording_card,
                cx,
            ))
            .child(settings_section(
                "settings-notif-appearance-heading",
                i18n::t_in(locale, Key::SettingsNotificationsAppearanceHeading),
                None,
                appearance_card,
                cx,
            ))
    }

    fn render_notifications_system_card(&self, locale: Locale, cx: &mut Context<Self>) -> Div {
        let opener = NativePlatform::system_settings();
        let platform = opener.host_platform();
        let status =
            super::permission_status_badge_for_notifications(self.notifications_permission);
        let (tone, badge_key) = match status {
            super::PermissionStatusBadge::Allowed => {
                (kit::BadgeTone::Strong, Key::SettingsRecordingPermAllowed)
            }
            super::PermissionStatusBadge::NotAllowed => (
                kit::BadgeTone::Attention,
                Key::SettingsRecordingPermNotAllowed,
            ),
            super::PermissionStatusBadge::NotAsked => {
                (kit::BadgeTone::Quiet, Key::SettingsRecordingPermNotAsked)
            }
            super::PermissionStatusBadge::Unknown => {
                (kit::BadgeTone::Quiet, Key::SettingsRecordingPermUnknown)
            }
        };
        let badge_words = i18n::t_in(locale, badge_key);
        let open_key = match platform {
            HostPlatform::MacOs => Key::SettingsRecordingOpenSystemSettings,
            HostPlatform::Windows | HostPlatform::Linux => {
                Key::SettingsNotificationsOpenNotificationSettings
            }
        };
        let system_title = system_notifications_title(locale, platform);
        let open_label = i18n::t_in(locale, open_key);
        settings_group(cx)
            .child(kit::field_row(
                "notif-system-title",
                system_title,
                Some((
                    "notif-system-note".into(),
                    i18n::t_in(locale, Key::SettingsNotificationsSystemNote).into(),
                )),
                self.use_vertical_fields(cx),
                |_| {
                    row()
                        .child(
                            kit::badge(tone, badge_words, cx)
                                .id("notif-system-status")
                                .spoken(Role::Label, format!("{system_title} · {badge_words}")),
                        )
                        .when(opener.supports(SettingsPane::Notifications), |row| {
                            row.child(
                                Button::new("notif-open-system-settings")
                                    .label(open_label)
                                    .outline()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.open_system_settings_pane(
                                            SettingsPane::Notifications,
                                            cx,
                                        );
                                    })),
                            )
                        })
                },
                cx,
            ))
            .children(self.setting_notice("system-checks", cx))
    }

    fn render_calendar_lead_row(
        &self,
        locale: Locale,
        settings: &NotificationsSettings,
        cx: &mut Context<Self>,
    ) -> Div {
        let enabled = settings.calendar_lead_minutes.is_some();
        let active_minutes = settings
            .calendar_lead_minutes
            .unwrap_or(self.calendar_lead_last);
        let saving = self.saving.contains("notif-calendar-lead");
        let title_text = i18n::t_in(locale, Key::SettingsNotificationsCalendarTitle);
        let lead_options = vec![
            OptionItem::new("0", i18n::t_in(locale, Key::SettingsNotificationsLead0)),
            OptionItem::new("1", i18n::t_in(locale, Key::SettingsNotificationsLead1)),
            OptionItem::new("5", i18n::t_in(locale, Key::SettingsNotificationsLead5)),
        ];
        let picker = Picker::new(
            "notif-calendar-lead",
            i18n::t_in(locale, Key::SettingsNotificationsCalendarLeadAria),
            lead_options,
            active_minutes.to_string(),
            cx,
            |this, chosen, _, cx| {
                let Ok(minutes) = chosen.parse::<u8>() else {
                    return;
                };
                if !CALENDAR_LEAD_CHOICES.contains(&minutes) {
                    return;
                }
                this.calendar_lead_last = minutes;
                this.try_apply_setting(
                    "notif-calendar-lead",
                    move |config| {
                        config
                            .notifications
                            .set_calendar_lead_minutes(Some(minutes))
                    },
                    cx,
                );
            },
        )
        .searchable(false)
        .disabled(!enabled || saving);
        let switch = Switch::new("notif-calendar-switch")
            .when(self.use_vertical_fields(cx), |switch| switch.large())
            .accessibility_label(title_text)
            .checked(enabled)
            .disabled(saving)
            .on_change(cx.listener(|this, checked, _, cx| {
                let target = if *checked {
                    let last = this.calendar_lead_last;
                    Some(if CALENDAR_LEAD_CHOICES.contains(&last) {
                        last
                    } else {
                        1
                    })
                } else {
                    None
                };
                this.try_apply_setting(
                    "notif-calendar-lead",
                    move |config| config.notifications.set_calendar_lead_minutes(target),
                    cx,
                );
            }));

        kit::stack()
            .items_stretch()
            .child(kit::field_row(
                "notif-calendar-title",
                title_text,
                Some((
                    "notif-calendar-note".into(),
                    i18n::t_in(locale, Key::SettingsNotificationsCalendarNote).into(),
                )),
                self.use_vertical_fields(cx),
                |_| {
                    row()
                        .child(div().w(gpui::rems(10.)).max_w_full().child(picker))
                        .child(kit::focus_target(switch))
                },
                cx,
            ))
            .children(self.setting_notice("notif-calendar-lead", cx))
    }
}
