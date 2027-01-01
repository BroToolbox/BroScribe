//! Settings › Privacy pane.

use std::collections::BTreeSet;

use broscribe_core::config::VisualAppId;
use broscribe_platform::{HostPlatform, SystemSettingsOpener as _};
use gpui::component::{Icon, IconName};

use crate::i18n::{self, Key, Locale};

use super::agents::AiToolsPrivacyState;
use super::integrations::CalendarsPrivacyState;
use super::providers::{CloudAiPrivacyState, cloud_ai_privacy};
use super::render::{settings_card, settings_card_row, settings_group, settings_section};
use super::update::UpdatesPrivacyState;
use super::*;

pub(super) enum OpenApps {
    Closed,
    Loading { _task: Task<()> },
    Listed(BTreeSet<VisualAppId>),
    Failed,
}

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

fn privacy_local_row(
    divided: bool,
    id: &'static str,
    title: &'static str,
    note: &'static str,
    cx: &App,
) -> Div {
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
                    .child(text_line(id, Role::Label, title).text_role(TextRole::Label))
                    .child(muted(format!("{id}-note"), note, cx)),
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
            .child(self.render_visual_context_requests(locale, cx))
            .child(self.render_visual_exclusions(locale, cx))
            .child(self.render_privacy_people_section(locale, cx))
            .child(settings_section(
                "settings-removal-heading",
                i18n::t_in(locale, Key::SettingsPrivacyUninstallHeading),
                None,
                uninstall_card,
                cx,
            ))
    }

    fn render_visual_context_requests(&self, locale: Locale, cx: &Context<Self>) -> Div {
        let state = self.state.read(cx);
        let requests = &state.config().visual_context;
        let note = if state
            .dictation()
            .is_some_and(|ctl| ctl.read(cx).has_preview_panel())
        {
            Key::SettingsPrivacyVisualPreview
        } else {
            Key::SettingsPrivacyVisualNote
        };
        let dictation = self.config_switch_row(
            [
                "visual-dictation-title",
                "visual-dictation-state",
                "visual-dictation-note",
                "visual-dictation",
            ],
            "visual-dictation",
            [
                Key::SettingsPrivacyVisualDictationTitle,
                Key::SettingsPrivacyVisualDictationNote,
            ],
            requests.dictation,
            |config, on| config.visual_context.dictation = on,
            cx,
        );
        let meetings = self.config_switch_row(
            [
                "visual-meetings-title",
                "visual-meetings-state",
                "visual-meetings-note",
                "visual-meetings",
            ],
            "visual-meetings",
            [
                Key::SettingsPrivacyVisualMeetingsTitle,
                Key::SettingsPrivacyVisualMeetingsNote,
            ],
            requests.meetings,
            |config, on| config.visual_context.meetings = on,
            cx,
        );
        settings_section(
            "privacy-visual-context",
            i18n::t_in(locale, Key::SettingsPrivacyVisualHeading),
            Some(("privacy-visual-note", i18n::t_in(locale, note).into())),
            settings_card(cx)
                .child(settings_card_row(false, cx).child(dictation))
                .child(settings_card_row(true, cx).child(meetings)),
            cx,
        )
    }

    fn toggle_open_apps(&mut self, cx: &mut Context<Self>) {
        if matches!(self.visual_apps, OpenApps::Closed | OpenApps::Failed) {
            let result = self.state.read(cx).run_cli(
                args(["settings", "visual-exclusions", "--list-apps"]),
                ChildKind::Command,
                cx,
            );
            // Closing the list or leaving Privacy drops the task, even if a
            // native window enumeration is still finishing in the child.
            let task = cx.spawn(async move |this, cx| {
                let apps = result.await.ok().and_then(|mut data| {
                    serde_json::from_value(data.get_mut("open_apps")?.take()).ok()
                });
                let _ = this.update(cx, |this, cx| {
                    this.visual_apps = apps.map_or(OpenApps::Failed, OpenApps::Listed);
                    cx.notify();
                });
            });
            self.visual_apps = OpenApps::Loading { _task: task };
        } else {
            self.visual_apps = OpenApps::Closed;
        }
        cx.notify();
    }

    fn render_visual_exclusions(&self, locale: Locale, cx: &Context<Self>) -> Div {
        let excluded = &self.state.read(cx).config().visual_context.excluded_apps;
        let show = matches!(self.visual_apps, OpenApps::Closed | OpenApps::Failed);
        let toggle = Button::new("visual-open-apps")
            .track_focus(&self.visual_apps_focus)
            .outline()
            .label(i18n::t_in(
                locale,
                if show {
                    Key::SettingsPrivacyVisualShow
                } else {
                    Key::SettingsPrivacyVisualHide
                },
            ))
            .on_click(cx.listener(|this, _, _, cx| this.toggle_open_apps(cx)));
        let controls = kit::stack()
            .child(kit::focus_target(toggle))
            .children(self.setting_notice("visual-exclusions", cx));
        let row = |app: &VisualAppId, remove: bool| {
            let action = if remove {
                Key::SettingsPrivacyVisualRemove
            } else {
                Key::SettingsPrivacyVisualExclude
            };
            let label = i18n::t_in(locale, action);
            let id = app.as_str();
            let item = app.clone();
            settings_card_row(true, cx).child(kit::field_row(
                format!("visual-app-{id}"),
                id.to_owned(),
                None,
                self.use_vertical_fields(cx),
                |_| {
                    Button::new(format!(
                        "visual-{}-{id}",
                        if remove { "remove" } else { "exclude" }
                    ))
                    .label(label)
                    .outline()
                    .accessibility_label(format!("{label} {id}"))
                    .disabled(self.saving.contains("visual-exclusions"))
                    .on_click(cx.listener(
                        move |this, event: &ClickEvent, window, cx| {
                            // GPUI delivers assistive clicks as mouse events.
                            if event.is_keyboard() || window.is_a11y_active() {
                                this.visual_apps_focus.focus(window, cx);
                            }
                            let item = item.clone();
                            this.apply_setting(
                                "visual-exclusions",
                                move |config| {
                                    let apps = &mut config.visual_context.excluded_apps;
                                    if remove {
                                        apps.remove(&item);
                                    } else {
                                        apps.insert(item);
                                    }
                                },
                                cx,
                            );
                        },
                    ))
                },
                cx,
            ))
        };
        let mut list = settings_card(cx)
            .child(settings_card_row(false, cx).child(controls))
            .children(excluded.iter().map(|app| row(app, true)));
        match &self.visual_apps {
            OpenApps::Closed => {}
            OpenApps::Loading { .. } => {
                list = list.child(settings_card_row(true, cx).child(kit::status_line(
                    "visual-loading",
                    StatusKind::Pending,
                    i18n::t_in(locale, Key::CommonLoading),
                    cx,
                )))
            }
            OpenApps::Failed => {
                list = list.child(settings_card_row(true, cx).child(kit::status_line(
                    "visual-failed",
                    StatusKind::Failed,
                    i18n::t_in(locale, Key::SettingsPrivacyVisualFailed),
                    cx,
                )))
            }
            OpenApps::Listed(apps) if apps.is_subset(excluded) => {
                list = list.child(settings_card_row(true, cx).child(muted(
                    "visual-empty",
                    i18n::t_in(locale, Key::SettingsPrivacyVisualEmpty),
                    cx,
                )));
            }
            OpenApps::Listed(apps) => {
                list = list.children(apps.difference(excluded).map(|app| row(app, false)))
            }
        }
        settings_section(
            "privacy-visual-exclusions",
            i18n::t_in(locale, Key::SettingsPrivacyVisualExclusions),
            Some((
                "privacy-visual-exclusions-note",
                i18n::t_in(locale, Key::SettingsPrivacyVisualExclusionsNote).into(),
            )),
            list,
            cx,
        )
    }

    fn render_privacy_local_section(&self, locale: Locale, cx: &App) -> Div {
        let rows = [
            (
                "privacy-local-audio",
                Key::SettingsPrivacyLocalAudioTitle,
                Key::SettingsPrivacyLocalAudioNote,
            ),
            (
                "privacy-local-voices",
                Key::SettingsPrivacyLocalVoicesTitle,
                Key::SettingsPrivacyLocalVoicesNote,
            ),
            (
                "privacy-local-transcripts",
                Key::SettingsPrivacyLocalTranscriptsTitle,
                Key::SettingsPrivacyLocalTranscriptsNote,
            ),
            (
                "privacy-local-notes",
                Key::SettingsPrivacyLocalNotesTitle,
                Key::SettingsPrivacyLocalNotesNote,
            ),
        ];
        let card = settings_card(cx).children(rows.into_iter().enumerate().map(
            |(ix, (id, title, note))| {
                privacy_local_row(
                    ix > 0,
                    id,
                    i18n::t_in(locale, title),
                    i18n::t_in(locale, note),
                    cx,
                )
            },
        ));
        settings_section(
            "privacy-local",
            i18n::t_in(locale, Key::SettingsPrivacyLocalHeading),
            None,
            card,
            cx,
        )
    }

    fn render_privacy_optional_section(&self, locale: Locale, cx: &mut Context<Self>) -> Div {
        let config = self.state.read(cx).config();
        let (cloud_ai, providers_page) = cloud_ai_privacy(config, self.providers.read(cx));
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
        let channels = [
            (
                [
                    "privacy-providers",
                    "privacy-badge-providers",
                    "privacy-open-providers",
                ],
                Key::SettingsPrivacyProvidersTitle,
                Key::SettingsPrivacyProvidersNote,
                cloud_ai_badge(locale, cloud_ai),
                providers_page,
            ),
            (
                ["privacy-tools", "privacy-badge-tools", "privacy-open-tools"],
                Key::SettingsPrivacyToolsTitle,
                Key::SettingsPrivacyToolsNote,
                ai_tools_badge(locale, tools_state),
                SettingsPage::AiTools,
            ),
            (
                [
                    "privacy-calendars",
                    "privacy-badge-calendars",
                    "privacy-open-calendars",
                ],
                Key::SettingsPrivacyCalendarsTitle,
                calendar_note_key,
                calendars_badge(locale, calendars_state),
                SettingsPage::Calendars,
            ),
            (
                [
                    "privacy-updates",
                    "privacy-badge-updates",
                    "privacy-open-updates",
                ],
                Key::SettingsPrivacyUpdatesTitle,
                Key::SettingsPrivacyUpdatesNote,
                updates_badge(locale, updates_state),
                SettingsPage::Updates,
            ),
            (
                [
                    "privacy-downloads",
                    "privacy-badge-downloads",
                    "privacy-open-downloads",
                ],
                Key::SettingsPrivacyDownloadsTitle,
                Key::SettingsPrivacyDownloadsNote,
                (
                    kit::BadgeTone::Quiet,
                    i18n::t_in(locale, Key::SettingsPrivacyBadgeWhenAsked),
                ),
                SettingsPage::SpeechModels,
            ),
        ];
        let mut card = settings_card(cx);
        for (ix, ([id, badge_id, open_id], title, note, (tone, state), page)) in
            channels.into_iter().enumerate()
        {
            let title = i18n::t_in(locale, title);
            let open_label = i18n::fmt_in(
                locale,
                Key::SettingsOpenSection,
                &[("section", page.title_in(locale))],
            );
            card = card.child(settings_card_row(ix > 0, cx).child(kit::field_row(
                id,
                title,
                Some((format!("{id}-note").into(), i18n::t_in(locale, note).into())),
                vertical,
                |_| {
                    row()
                        .child(
                            kit::badge(tone, state, cx)
                                .id(badge_id)
                                .spoken(Role::Label, format!("{title} · {state}")),
                        )
                        .child(Button::new(open_id).label(open_label).ghost().on_click(
                            cx.listener(move |this, _, window, cx| {
                                this.request_page(page, true, window, cx);
                            }),
                        ))
                },
                cx,
            )));
        }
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
                        this.leave_to(crate::state::Route::People { person: None }, window, cx);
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
