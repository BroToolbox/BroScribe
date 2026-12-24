//! Settings › Calendars extra controls (`In meetings` card).

use crate::i18n::{self, Key};

use super::render::{settings_card, settings_card_row, settings_section};
use super::*;

impl SettingsView {
    pub(super) fn render_calendars_in_meetings_card(&self, cx: &mut Context<Self>) -> Div {
        let locale = i18n::locale(cx);
        let calendar = &self.state.read(cx).config().calendar;
        let invitees_row = self.config_switch_row(
            [
                "settings-calendar-invitees-title",
                "settings-calendar-invitees-state",
                "settings-calendar-invitees-note",
                "settings-calendar-invitees",
            ],
            "calendar-invitees",
            [
                Key::SettingsCalendarsInviteesTitle,
                Key::SettingsCalendarsInviteesNote,
            ],
            calendar.use_invitees_for_suggestions.unwrap_or(true),
            |config, on| config.calendar.use_invitees_for_suggestions = Some(on),
            cx,
        );
        let remind_row = kit::field_row(
            "settings-calendar-remind-title",
            i18n::t_in(locale, Key::SettingsCalendarsRemindTitle),
            Some((
                "settings-calendar-remind-note".into(),
                i18n::t_in(locale, Key::SettingsCalendarsRemindNote).into(),
            )),
            self.use_vertical_fields(cx),
            |_| {
                Button::new("settings-calendar-open-notifications")
                    .label(i18n::t_in(
                        locale,
                        Key::SettingsCalendarsNotificationsButton,
                    ))
                    .outline()
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.request_page(SettingsPage::Notifications, true, window, cx);
                    }))
            },
            cx,
        );
        let card = settings_card(cx)
            .child(settings_card_row(false, cx).child(invitees_row))
            .child(settings_card_row(true, cx).child(remind_row));
        settings_section(
            "settings-calendars-in-meetings-heading",
            i18n::t_in(locale, Key::SettingsCalendarsInMeetingsHeading),
            None,
            card,
            cx,
        )
    }
}
