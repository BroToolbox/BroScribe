//! Settings › Notifications pane.

use broscribe_core::config::{CALENDAR_LEAD_CHOICES, NotificationsSettings};
use broscribe_platform::{HostPlatform, SettingsPane, SystemSettingsOpener as _};

use crate::i18n::{self, Key, Locale};
use crate::ui::select::{OptionItem, Picker};

use super::render::{settings_card, settings_card_row, settings_group, settings_section};
use super::*;

fn system_notifications_title(locale: Locale, host: HostPlatform) -> &'static str {
    let key = match host {
        HostPlatform::MacOs => Key::SettingsNotificationsSystemTitleMacos,
        HostPlatform::Windows => Key::SettingsNotificationsSystemTitleWindows,
        HostPlatform::Linux => Key::SettingsNotificationsSystemTitleOther,
    };
    i18n::t_in(locale, key)
}

impl SettingsView {
    /// One switch of `[notifications]`: `field` is both what it shows and what
    /// it saves.
    fn notification_row(
        &self,
        divided: bool,
        id: &'static str,
        text: [Key; 2],
        field: fn(&mut NotificationsSettings) -> &mut bool,
        cx: &Context<Self>,
    ) -> Div {
        let mut shown = self.state.read(cx).config().notifications.clone();
        settings_card_row(divided, cx).child(self.config_switch_row(
            ["-title", "-state", "-note", "-switch"].map(|part| format!("{id}{part}")),
            id,
            text,
            *field(&mut shown),
            move |config, on| *field(&mut config.notifications) = on,
            cx,
        ))
    }

    pub(super) fn append_notifications_pane(
        &self,
        content: kit::ScrollArea,
        cx: &mut Context<Self>,
    ) -> kit::ScrollArea {
        let locale = i18n::locale(cx);
        let settings = self.state.read(cx).config().notifications.clone();

        let when_card = settings_card(cx)
            .child(
                settings_card_row(false, cx)
                    .child(self.render_calendar_lead_row(locale, &settings, cx)),
            )
            .child(self.notification_row(
                true,
                "notif-meeting-started",
                [
                    Key::SettingsNotificationsMeetingStartedTitle,
                    Key::SettingsNotificationsMeetingStartedNote,
                ],
                |n| &mut n.meeting_started_ask,
                cx,
            ))
            .child(self.notification_row(
                true,
                "notif-transcript-ready",
                [
                    Key::SettingsNotificationsTranscriptReadyTitle,
                    Key::SettingsNotificationsTranscriptReadyNote,
                ],
                |n| &mut n.transcript_ready,
                cx,
            ))
            .child(self.notification_row(
                true,
                "notif-voices-waiting",
                [
                    Key::SettingsNotificationsVoicesWaitingTitle,
                    Key::SettingsNotificationsVoicesWaitingNote,
                ],
                |n| &mut n.voices_waiting,
                cx,
            ))
            .child(self.notification_row(
                true,
                "notif-summary-ready",
                [
                    Key::SettingsNotificationsSummaryReadyTitle,
                    Key::SettingsNotificationsSummaryReadyNote,
                ],
                |n| &mut n.summary_ready,
                cx,
            ))
            .child(self.notification_row(
                true,
                "notif-actions-due",
                [
                    Key::SettingsNotificationsActionsDueTitle,
                    Key::SettingsNotificationsActionsDueNote,
                ],
                |n| &mut n.actions_due_today,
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
            .child(self.notification_row(
                false,
                "notif-long-recording",
                [
                    Key::SettingsNotificationsLongRecordingTitle,
                    Key::SettingsNotificationsLongRecordingNote,
                ],
                |n| &mut n.long_recording_reminder,
                cx,
            ))
            .child(settings_card_row(true, cx).child(low_disk_row));

        let appearance_card = settings_card(cx)
            .child(self.notification_row(
                false,
                "notif-sound",
                [
                    Key::SettingsNotificationsSoundTitle,
                    Key::SettingsNotificationsSoundNote,
                ],
                |n| &mut n.sound,
                cx,
            ))
            .child(self.notification_row(
                true,
                "notif-show-title",
                [
                    Key::SettingsNotificationsShowTitleTitle,
                    Key::SettingsNotificationsShowTitleNote,
                ],
                |n| &mut n.show_meeting_title,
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
