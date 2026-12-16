//! Settings › Privacy pane.

use broscribe_platform::{HostPlatform, SystemSettingsOpener as _};
use gpui::component::{Icon, IconName};

use crate::i18n::{self, Key, Locale};

use super::agents::AiToolsPrivacyState;
use super::integrations::CalendarsPrivacyState;
use super::providers::{CloudAiPrivacyState, cloud_ai_privacy_state};
use super::render::{settings_card, settings_card_row, settings_group, settings_section};
use super::update::UpdatesPrivacyState;
use super::*;

fn cloud_ai_badge(locale: Locale, state: CloudAiPrivacyState) -> (kit::BadgeTone, &'static str) {
    match state {
        CloudAiPrivacyState::On => (
            kit::BadgeTone::Suggested,
            i18n::t_in(locale, Key::SettingsPrivacyBadgeOn),
        ),
        CloudAiPrivacyState::Off => (
            kit::BadgeTone::Quiet,
            i18n::t_in(locale, Key::SettingsPrivacyBadgeOff),
        ),
        CloudAiPrivacyState::Loading => (
            kit::BadgeTone::Quiet,
            i18n::t_in(locale, Key::SettingsPrivacyBadgeLoading),
        ),
        CloudAiPrivacyState::Unknown => (
            kit::BadgeTone::Quiet,
            i18n::t_in(locale, Key::SettingsPrivacyBadgeUnknown),
        ),
    }
}

fn ai_tools_badge(locale: Locale, state: AiToolsPrivacyState) -> (kit::BadgeTone, &'static str) {
    match state {
        AiToolsPrivacyState::On => (
            kit::BadgeTone::Suggested,
            i18n::t_in(locale, Key::SettingsPrivacyBadgeOn),
        ),
        AiToolsPrivacyState::CommandAndSkill => (
            kit::BadgeTone::Quiet,
            i18n::t_in(locale, Key::SettingsPrivacyBadgeCommandAndSkill),
        ),
        AiToolsPrivacyState::CommandOnly => (
            kit::BadgeTone::Quiet,
            i18n::t_in(locale, Key::SettingsPrivacyBadgeCommandOnly),
        ),
        AiToolsPrivacyState::SkillOnly => (
            kit::BadgeTone::Quiet,
            i18n::t_in(locale, Key::SettingsPrivacyBadgeSkillOnly),
        ),
        AiToolsPrivacyState::Off => (
            kit::BadgeTone::Quiet,
            i18n::t_in(locale, Key::SettingsPrivacyBadgeOff),
        ),
        AiToolsPrivacyState::Loading => (
            kit::BadgeTone::Quiet,
            i18n::t_in(locale, Key::SettingsPrivacyBadgeLoading),
        ),
        AiToolsPrivacyState::Unknown => (
            kit::BadgeTone::Quiet,
            i18n::t_in(locale, Key::SettingsPrivacyBadgeUnknown),
        ),
    }
}

fn calendars_badge(locale: Locale, state: CalendarsPrivacyState) -> (kit::BadgeTone, &'static str) {
    match state {
        CalendarsPrivacyState::Connected => (
            kit::BadgeTone::Suggested,
            i18n::t_in(locale, Key::SettingsPrivacyBadgeConnected),
        ),
        CalendarsPrivacyState::ThisComputerOnly => (
            kit::BadgeTone::Quiet,
            i18n::t_in(locale, Key::SettingsPrivacyBadgeLocalOnly),
        ),
        CalendarsPrivacyState::Off => (
            kit::BadgeTone::Quiet,
            i18n::t_in(locale, Key::SettingsPrivacyBadgeOff),
        ),
        CalendarsPrivacyState::Loading => (
            kit::BadgeTone::Quiet,
            i18n::t_in(locale, Key::SettingsPrivacyBadgeLoading),
        ),
        CalendarsPrivacyState::Unknown => (
            kit::BadgeTone::Quiet,
            i18n::t_in(locale, Key::SettingsPrivacyBadgeUnknown),
        ),
    }
}

fn updates_badge(
    locale: Locale,
    state: Option<UpdatesPrivacyState>,
) -> (kit::BadgeTone, &'static str) {
    match state {
        Some(UpdatesPrivacyState::Automatic) => (
            kit::BadgeTone::Suggested,
            i18n::t_in(locale, Key::SettingsPrivacyBadgeAutomatic),
        ),
        Some(UpdatesPrivacyState::Off) => (
            kit::BadgeTone::Quiet,
            i18n::t_in(locale, Key::SettingsPrivacyBadgeOff),
        ),
        Some(UpdatesPrivacyState::NotSetUp) => (
            kit::BadgeTone::Quiet,
            i18n::t_in(locale, Key::SettingsPrivacyBadgeNotSetUp),
        ),
        Some(UpdatesPrivacyState::Loading) | None => (
            kit::BadgeTone::Quiet,
            i18n::t_in(locale, Key::SettingsPrivacyBadgeLoading),
        ),
        Some(UpdatesPrivacyState::Unknown) => (
            kit::BadgeTone::Quiet,
            i18n::t_in(locale, Key::SettingsPrivacyBadgeUnknown),
        ),
    }
}

fn privacy_local_row(divided: bool, title: Stateful<Div>, note: Stateful<Div>, cx: &App) -> Div {
    let success_color = crate::ui::brand::brand(cx).success;
    settings_card_row(divided, cx).child(
        div()
            .flex()
            .items_start()
            .gap(kit::SPACE_3)
            .child(
                div().pt(gpui::px(2.)).flex_none().child(
                    Icon::new(IconName::Check)
                        .size_4()
                        .text_color(success_color),
                ),
            )
            .child(
                kit::stack()
                    .flex_1()
                    .min_w_0()
                    .gap_0()
                    .child(title.text_role(TextRole::Label))
                    .child(note),
            ),
    )
}

impl SettingsView {
    pub(super) fn append_privacy_pane(
        &self,
        content: kit::ScrollArea,
        cx: &mut Context<Self>,
    ) -> kit::ScrollArea {
        let locale = i18n::locale(cx);
        let uninstall_card = settings_group(cx)
            .child(muted(
                "settings-removal-note",
                i18n::t_in(locale, Key::SettingsPrivacyUninstallNote),
                cx,
            ))
            .child(self.uninstall_button(cx));
        content
            .child(self.render_privacy_local_section(locale, cx))
            .child(self.render_privacy_optional_section(locale, cx))
            .child(self.render_privacy_people_section(locale, cx))
            .child(settings_section(
                "settings-removal-heading",
                i18n::t_in(locale, Key::SettingsPrivacyUninstallHeading),
                None,
                uninstall_card,
                cx,
            ))
    }

    #[cfg(test)]
    pub(super) fn render_privacy_sections(&self, cx: &mut Context<Self>) -> Div {
        let locale = i18n::locale(cx);
        kit::stack()
            .items_stretch()
            .gap(kit::SPACE_6)
            .child(self.render_privacy_local_section(locale, cx))
            .child(self.render_privacy_optional_section(locale, cx))
            .child(self.render_privacy_people_section(locale, cx))
    }

    fn render_privacy_local_section(&self, locale: Locale, cx: &App) -> Div {
        let card = settings_card(cx)
            .child(privacy_local_row(
                false,
                text_line(
                    "privacy-local-audio",
                    Role::Label,
                    i18n::t_in(locale, Key::SettingsPrivacyLocalAudioTitle),
                ),
                muted(
                    "privacy-local-audio-note",
                    i18n::t_in(locale, Key::SettingsPrivacyLocalAudioNote),
                    cx,
                ),
                cx,
            ))
            .child(privacy_local_row(
                true,
                text_line(
                    "privacy-local-voices",
                    Role::Label,
                    i18n::t_in(locale, Key::SettingsPrivacyLocalVoicesTitle),
                ),
                muted(
                    "privacy-local-voices-note",
                    i18n::t_in(locale, Key::SettingsPrivacyLocalVoicesNote),
                    cx,
                ),
                cx,
            ))
            .child(privacy_local_row(
                true,
                text_line(
                    "privacy-local-transcripts",
                    Role::Label,
                    i18n::t_in(locale, Key::SettingsPrivacyLocalTranscriptsTitle),
                ),
                muted(
                    "privacy-local-transcripts-note",
                    i18n::t_in(locale, Key::SettingsPrivacyLocalTranscriptsNote),
                    cx,
                ),
                cx,
            ))
            .child(privacy_local_row(
                true,
                text_line(
                    "privacy-local-notes",
                    Role::Label,
                    i18n::t_in(locale, Key::SettingsPrivacyLocalNotesTitle),
                ),
                muted(
                    "privacy-local-notes-note",
                    i18n::t_in(locale, Key::SettingsPrivacyLocalNotesNote),
                    cx,
                ),
                cx,
            ));
        settings_section(
            "privacy-local",
            i18n::t_in(locale, Key::SettingsPrivacyLocalHeading),
            None,
            card,
            cx,
        )
    }

    fn privacy_open_button(
        &self,
        btn: Button,
        page: SettingsPage,
        locale: Locale,
        cx: &mut Context<Self>,
    ) -> Button {
        let open_label = i18n::fmt_in(
            locale,
            Key::SettingsOpenSection,
            &[("section", page.title_in(locale))],
        );
        btn.label(open_label)
            .ghost()
            .on_click(cx.listener(move |this, _, window, cx| {
                this.request_page(page, true, window, cx);
            }))
    }

    fn render_privacy_optional_section(&self, locale: Locale, cx: &mut Context<Self>) -> Div {
        let config = self.state.read(cx).config();
        let cloud_ai = cloud_ai_privacy_state(
            config,
            self.providers.read(cx),
            self.search_providers.read(cx),
        );
        let tools_state = self.agents.read(cx).privacy_summary();
        let calendars_state = self.integrations.read(cx).privacy_summary();
        let updates_state = self
            .updates
            .as_ref()
            .map(|updates| updates.read(cx).privacy_summary());
        let calendar_note_key = match NativePlatform::system_settings().host_platform() {
            HostPlatform::MacOs => Key::SettingsPrivacyCalendarsNoteMacos,
            HostPlatform::Windows | HostPlatform::Linux => Key::SettingsPrivacyCalendarsNoteOther,
        };
        let vertical = self.use_vertical_fields(cx);

        let providers_badge = cloud_ai_badge(locale, cloud_ai);
        let tools_badge = ai_tools_badge(locale, tools_state);
        let cal_badge = calendars_badge(locale, calendars_state);
        let upd_badge = updates_badge(locale, updates_state);
        let dl_badge = (
            kit::BadgeTone::Quiet,
            i18n::t_in(locale, Key::SettingsPrivacyBadgeWhenAsked),
        );

        let providers_page = super::providers::cloud_ai_privacy_target(
            config,
            self.providers.read(cx),
            self.search_providers.read(cx),
        );
        let providers_open = self.privacy_open_button(
            Button::new("privacy-open-providers"),
            providers_page,
            locale,
            cx,
        );
        let tools_open = self.privacy_open_button(
            Button::new("privacy-open-tools"),
            SettingsPage::AiTools,
            locale,
            cx,
        );
        let cal_open = self.privacy_open_button(
            Button::new("privacy-open-calendars"),
            SettingsPage::Calendars,
            locale,
            cx,
        );
        let upd_open = self.privacy_open_button(
            Button::new("privacy-open-updates"),
            SettingsPage::Updates,
            locale,
            cx,
        );
        let dl_open = self.privacy_open_button(
            Button::new("privacy-open-downloads"),
            SettingsPage::SpeechModels,
            locale,
            cx,
        );

        let providers_title = i18n::t_in(locale, Key::SettingsPrivacyProvidersTitle);
        let tools_title = i18n::t_in(locale, Key::SettingsPrivacyToolsTitle);
        let calendars_title = i18n::t_in(locale, Key::SettingsPrivacyCalendarsTitle);
        let updates_title = i18n::t_in(locale, Key::SettingsPrivacyUpdatesTitle);
        let downloads_title = i18n::t_in(locale, Key::SettingsPrivacyDownloadsTitle);

        let card = settings_card(cx)
            .child(settings_card_row(false, cx).child(kit::field_row(
                "privacy-providers",
                providers_title,
                Some((
                    "privacy-providers-note".into(),
                    i18n::t_in(locale, Key::SettingsPrivacyProvidersNote).into(),
                )),
                vertical,
                |_| {
                    row()
                        .child(
                            kit::badge(providers_badge.0, providers_badge.1, cx)
                                .id("privacy-badge-providers")
                                .spoken(
                                    Role::Label,
                                    format!("{providers_title} · {}", providers_badge.1),
                                ),
                        )
                        .child(providers_open)
                },
                cx,
            )))
            .child(settings_card_row(true, cx).child(kit::field_row(
                "privacy-tools",
                tools_title,
                Some((
                    "privacy-tools-note".into(),
                    i18n::t_in(locale, Key::SettingsPrivacyToolsNote).into(),
                )),
                vertical,
                |_| {
                    row()
                        .child(
                            kit::badge(tools_badge.0, tools_badge.1, cx)
                                .id("privacy-badge-tools")
                                .spoken(Role::Label, format!("{tools_title} · {}", tools_badge.1)),
                        )
                        .child(tools_open)
                },
                cx,
            )))
            .child(settings_card_row(true, cx).child(kit::field_row(
                "privacy-calendars",
                calendars_title,
                Some((
                    "privacy-calendars-note".into(),
                    i18n::t_in(locale, calendar_note_key).into(),
                )),
                vertical,
                |_| {
                    row()
                        .child(
                            kit::badge(cal_badge.0, cal_badge.1, cx)
                                .id("privacy-badge-calendars")
                                .spoken(
                                    Role::Label,
                                    format!("{calendars_title} · {}", cal_badge.1),
                                ),
                        )
                        .child(cal_open)
                },
                cx,
            )))
            .child(settings_card_row(true, cx).child(kit::field_row(
                "privacy-updates",
                updates_title,
                Some((
                    "privacy-updates-note".into(),
                    i18n::t_in(locale, Key::SettingsPrivacyUpdatesNote).into(),
                )),
                vertical,
                |_| {
                    row()
                        .child(
                            kit::badge(upd_badge.0, upd_badge.1, cx)
                                .id("privacy-badge-updates")
                                .spoken(Role::Label, format!("{updates_title} · {}", upd_badge.1)),
                        )
                        .child(upd_open)
                },
                cx,
            )))
            .child(settings_card_row(true, cx).child(kit::field_row(
                "privacy-downloads",
                downloads_title,
                Some((
                    "privacy-downloads-note".into(),
                    i18n::t_in(locale, Key::SettingsPrivacyDownloadsNote).into(),
                )),
                vertical,
                |_| {
                    row()
                        .child(
                            kit::badge(dl_badge.0, dl_badge.1, cx)
                                .id("privacy-badge-downloads")
                                .spoken(Role::Label, format!("{downloads_title} · {}", dl_badge.1)),
                        )
                        .child(dl_open)
                },
                cx,
            )));
        settings_section(
            "privacy-optional",
            i18n::t_in(locale, Key::SettingsPrivacyOptionalHeading),
            None,
            card,
            cx,
        )
    }

    fn render_privacy_people_section(&self, locale: Locale, cx: &mut Context<Self>) -> Div {
        let vertical = self.use_vertical_fields(cx);
        let card = settings_group(cx).child(kit::field_row(
            "privacy-forget",
            i18n::t_in(locale, Key::SettingsPrivacyForgetTitle),
            Some((
                "privacy-forget-note".into(),
                i18n::t_in(locale, Key::SettingsPrivacyForgetNote).into(),
            )),
            vertical,
            |_| {
                Button::new("privacy-open-people")
                    .label(i18n::t_in(locale, Key::SettingsPrivacyOpenPeople))
                    .outline()
                    .on_click(cx.listener(|this, _, window, cx| {
                        if !crate::ui::settings_window::leave_to_route(
                            crate::state::Route::People { person: None },
                            window,
                            cx,
                        ) {
                            this.state.update(cx, |state, cx| {
                                state.navigate(crate::state::Route::People { person: None }, cx);
                                cx.emit(crate::state::AppEvent::OpenMainWindow);
                            });
                        }
                    }))
            },
            cx,
        ));
        settings_section(
            "privacy-people-heading",
            i18n::t_in(locale, Key::SettingsPrivacyPeopleHeading),
            None,
            card,
            cx,
        )
    }
}
