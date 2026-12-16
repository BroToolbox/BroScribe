//! Settings › About pane: unified About hero, Build facts, third-party
//! licenses, and folded Help & diagnostics.

use broscribe_platform::about::{
    AboutDocumentKind, AboutFacts, BuildInfoState, LicenceInventoryState, LocationNote, Mismatch,
    Packaging,
};
use gpui::{FontWeight, px};

use crate::i18n::{self, Key, Locale};

use super::render::{settings_card, settings_card_row, settings_group, settings_section};
use super::*;

fn localized_architecture(locale: Locale, os: &str, arch: &str) -> &'static str {
    i18n::t_in(locale, super::about_architecture_key(os, arch))
}

fn localized_translation(locale: Locale, translated: Option<bool>) -> &'static str {
    let key = match translated {
        Some(true) => Key::SettingsAboutTranslationTranslated,
        Some(false) => Key::SettingsAboutTranslationNative,
        None => Key::SettingsAboutTranslationUnknown,
    };
    i18n::t_in(locale, key)
}

fn localized_packaging(locale: Locale, packaging: Packaging, notes: &[LocationNote]) -> String {
    let mut text = i18n::t_in(
        locale,
        match packaging {
            Packaging::AppBundle => Key::SettingsAboutPackagingAppBundle,
            Packaging::InstallFolder => Key::SettingsAboutPackagingInstallFolder,
            Packaging::Unbundled => Key::SettingsAboutPackagingUnbundled,
        },
    )
    .to_owned();
    for note in notes {
        let suffix = match note {
            LocationNote::Translocated => Key::SettingsAboutNoteTranslocated,
            LocationNote::ReadOnlyVolume => Key::SettingsAboutNoteReadOnly,
            LocationNote::NetworkVolume => Key::SettingsAboutNoteNetwork,
            LocationNote::Temporary => Key::SettingsAboutNoteTemporary,
        };
        text.push_str(i18n::t_in(locale, suffix));
    }
    text
}

fn localized_mismatch(locale: Locale, mismatch: &Mismatch) -> String {
    match mismatch {
        Mismatch::AppVersion {
            running,
            build_info,
        } => i18n::fmt_in(
            locale,
            Key::SettingsAboutMismatchAppVersion,
            &[("running", running), ("build_info", build_info)],
        ),
        Mismatch::BundleVersion { bundle, build_info } => i18n::fmt_in(
            locale,
            Key::SettingsAboutMismatchBundleVersion,
            &[("bundle", bundle), ("build_info", build_info)],
        ),
        Mismatch::BundleBuild { bundle, build_info } => {
            let bundle = bundle.to_string();
            let build_info = build_info.to_string();
            i18n::fmt_in(
                locale,
                Key::SettingsAboutMismatchBundleBuild,
                &[("bundle", &bundle), ("build_info", &build_info)],
            )
        }
        Mismatch::Target { .. } => i18n::t_in(locale, Key::SettingsAboutMismatchTarget).to_owned(),
        Mismatch::InventoryTarget { .. } => {
            i18n::t_in(locale, Key::SettingsAboutMismatchInventoryTarget).to_owned()
        }
    }
}

fn open_doc_button(locale: Locale, facts: &AboutFacts, kind: AboutDocumentKind) -> Button {
    let button = match kind {
        AboutDocumentKind::ThirdPartyNotices => Button::new("about-open-notices")
            .label(i18n::t_in(locale, Key::SettingsAboutOpenNotices)),
        AboutDocumentKind::Licence => Button::new("about-open-licence")
            .label(i18n::t_in(locale, Key::SettingsAboutOpenLicense)),
        AboutDocumentKind::Notice => {
            Button::new("about-open-notice").label(i18n::t_in(locale, Key::SettingsAboutOpenNotice))
        }
    };
    let path = facts
        .documents
        .iter()
        .find(|document| document.kind == kind)
        .map(|document| document.path().to_path_buf());
    button
        .outline()
        .disabled(path.is_none())
        .on_click(move |_, _, cx: &mut App| {
            if let Some(path) = &path {
                cx.open_with_system(path);
            }
        })
}

impl SettingsView {
    pub(super) fn append_about_pane(
        &self,
        content: kit::ScrollArea,
        cx: &mut Context<Self>,
    ) -> kit::ScrollArea {
        let locale = i18n::locale(cx);
        content
            .child(self.render_about_hero_card(locale, cx))
            .child(self.render_about_build_section(locale, cx))
            .children(self.render_help(cx))
    }

    fn render_about_hero_card(&self, locale: Locale, cx: &mut Context<Self>) -> Stateful<Div> {
        let build_number = self
            .about_facts
            .as_ref()
            .and_then(|facts| facts.as_ref().ok())
            .and_then(|facts| match &facts.build {
                BuildInfoState::Present(info) => Some(info.build.to_string()),
                BuildInfoState::Missing | BuildInfoState::Invalid { .. } => None,
            });
        let version_text = match build_number {
            Some(build) => i18n::fmt_in(
                locale,
                Key::SettingsAboutVersionWithBuild,
                &[
                    ("version", crate::views::about::APP_VERSION),
                    ("build", &build),
                ],
            ),
            None => i18n::fmt_in(
                locale,
                Key::SettingsAboutVersion,
                &[("version", crate::views::about::APP_VERSION)],
            ),
        };
        let protocol_mismatch = self
            .state
            .read(cx)
            .daemon()
            .and_then(|agent| agent.read(cx).incompatible_agent)
            .map(|protocol| {
                let agent_proto = protocol.map_or_else(
                    || i18n::t_in(locale, Key::SettingsAboutAgentProtocolUnknown).to_owned(),
                    |p| p.to_string(),
                );
                let app_proto = broscribe_ipc::PROTOCOL_VERSION.to_string();
                kit::status_line(
                    "about-agent-protocol",
                    StatusKind::Failed,
                    i18n::fmt_in(
                        locale,
                        Key::SettingsAboutAgentProtocolMismatch,
                        &[("agent", &agent_proto), ("app", &app_proto)],
                    ),
                    cx,
                )
            });

        settings_group(cx)
            .id("about-hero-card")
            .items_center()
            .gap(kit::SPACE_2)
            .child(kit::bro_logo(px(kit::ABOUT_TILE_SIZE), cx))
            .child(
                heading("about-name", i18n::t_in(locale, Key::SettingsAboutAppName))
                    .text_role(TextRole::Title),
            )
            .child(muted("about-version", version_text, cx))
            .child(muted(
                "about-license",
                i18n::t_in(locale, Key::SettingsAboutApacheLicense),
                cx,
            ))
            .children(protocol_mismatch)
            .child(muted(
                "about-tagline",
                i18n::t_in(locale, Key::SettingsAboutTagline),
                cx,
            ))
            .child(
                row()
                    .justify_center()
                    .pt(kit::SPACE_1)
                    .child(
                        Button::new("about-open-setup")
                            .label(i18n::t_in(locale, Key::SettingsAboutOpenSetup))
                            .outline()
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_setup(window, cx);
                            })),
                    )
                    .child(
                        Button::new("settings-licences")
                            .label(i18n::t_in(locale, Key::SettingsAboutThirdPartyLicenses))
                            .outline()
                            .on_click(cx.listener(|this, _, window, cx| {
                                if let Some(Ok(facts)) = &this.about_facts
                                    && let Some(doc) = facts.documents.iter().find(|doc| {
                                        doc.kind == AboutDocumentKind::ThirdPartyNotices
                                    })
                                {
                                    let path = doc.path().to_path_buf();
                                    cx.open_with_system(&path);
                                } else {
                                    this.about_licence_counts_open = true;
                                    this.about_licences_focus.focus(window, cx);
                                    let anchor = this.about_licences_anchor.clone();
                                    let focus = this.about_licences_focus.clone();
                                    let view = cx.weak_entity();
                                    window.on_next_frame(move |window, cx| {
                                        let still_about = view
                                            .read_with(cx, |this, _| {
                                                this.active
                                                    && this.window_page == Some(SettingsPage::About)
                                            })
                                            .unwrap_or(false);
                                        if !still_about {
                                            return;
                                        }
                                        anchor.scroll_to(window, cx);
                                        focus.focus(window, cx);
                                        window.refresh();
                                    });
                                    cx.notify();
                                }
                            })),
                    ),
            )
            .children(self.setting_notice("setup", cx))
    }

    fn render_about_build_section(&self, locale: Locale, cx: &mut Context<Self>) -> Div {
        let body = match &self.about_facts {
            None => div().w_full().child(
                settings_group(cx)
                    .id("about-loading-group")
                    .anchor_scroll(Some(self.about_licences_anchor.clone()))
                    .track_focus(&self.about_licences_focus)
                    .child(kit::status_line(
                        "about-loading",
                        StatusKind::Pending,
                        i18n::t_in(locale, Key::SettingsAboutLoading),
                        cx,
                    )),
            ),
            Some(Err(why)) => div().w_full().child(
                settings_group(cx)
                    .id("about-unavailable-group")
                    .anchor_scroll(Some(self.about_licences_anchor.clone()))
                    .track_focus(&self.about_licences_focus)
                    .child(kit::retry_line(
                        "about-unavailable",
                        failure_text(i18n::t_in(locale, Key::SettingsAboutUnavailable), why, ""),
                        cx,
                        |this, _, cx| this.load_about_facts(cx),
                    )),
            ),
            Some(Ok(facts)) => self.render_about_loaded_facts(locale, facts, cx),
        };
        settings_section(
            "about-build-heading",
            i18n::t_in(locale, Key::SettingsAboutBuildHeading),
            None,
            body,
            cx,
        )
    }

    fn render_about_loaded_facts(
        &self,
        locale: Locale,
        facts: &AboutFacts,
        cx: &mut Context<Self>,
    ) -> Div {
        let architecture = &facts.architecture;
        let arch_text = localized_architecture(locale, &architecture.os, &architecture.arch);
        let translation_text = localized_translation(locale, architecture.translated);
        let build_text = match &facts.build {
            BuildInfoState::Present(info) => info.build.to_string(),
            BuildInfoState::Missing => {
                i18n::t_in(locale, Key::SettingsAboutBuildMissing).to_owned()
            }
            BuildInfoState::Invalid { reason } => i18n::fmt_in(
                locale,
                Key::SettingsAboutBuildInvalid,
                &[("reason", reason)],
            ),
        };
        let installation_text = localized_packaging(locale, facts.packaging, &facts.location_notes);

        let facts_card = settings_card(cx)
            .id("about-build-card")
            .child(settings_card_row(false, cx).child(kit::fact_row(
                "about-architecture",
                i18n::t_in(locale, Key::SettingsAboutArchLabel),
                arch_text,
                cx,
            )))
            .child(settings_card_row(true, cx).child(kit::fact_row(
                "about-translation",
                i18n::t_in(locale, Key::SettingsAboutTranslationLabel),
                translation_text,
                cx,
            )))
            .child(settings_card_row(true, cx).child(kit::fact_row(
                "about-build",
                i18n::t_in(locale, Key::SettingsAboutBuildLabel),
                build_text,
                cx,
            )))
            .child(settings_card_row(true, cx).child(kit::fact_row(
                "about-installation",
                i18n::t_in(locale, Key::SettingsAboutInstallationLabel),
                installation_text,
                cx,
            )));

        let mismatches = facts.mismatches();
        let mut licences_card = settings_group(cx)
            .id("about-third-party-licences")
            .anchor_scroll(Some(self.about_licences_anchor.clone()))
            .track_focus(&self.about_licences_focus);
        match &facts.licences {
            LicenceInventoryState::Present(inventory) => {
                licences_card = licences_card
                    .child(
                        text_line(
                            "about-licences",
                            Role::Status,
                            i18n::fmt_in(
                                locale,
                                Key::SettingsAboutLicensesComponents,
                                &[("count", &inventory.components.to_string())],
                            ),
                        )
                        .font_weight(FontWeight::SEMIBOLD),
                    )
                    .when(!inventory.complete, |card| {
                        card.child(kit::status_line(
                            "about-licences-incomplete",
                            StatusKind::Failed,
                            i18n::fmt_in(
                                locale,
                                Key::SettingsAboutLicensesIncomplete,
                                &[("unresolved", &inventory.unresolved.to_string())],
                            ),
                            cx,
                        ))
                    })
                    .child(
                        kit::stack()
                            .items_stretch()
                            .gap(kit::SPACE_1)
                            .child(kit::focus_target(kit::disclosure(
                                "about-licence-toggle",
                                i18n::t_in(locale, Key::SettingsAboutLicenseCountsToggle),
                                self.about_licence_counts_open,
                                cx,
                                |this, _, cx| {
                                    this.about_licence_counts_open =
                                        !this.about_licence_counts_open;
                                    cx.notify();
                                },
                            )))
                            .when(self.about_licence_counts_open, |list| {
                                list.children(inventory.by_licence.iter().enumerate().map(
                                    |(i, (licence, count))| {
                                        muted(
                                            format!("about-licence-{i}"),
                                            i18n::fmt_in(
                                                locale,
                                                Key::SettingsAboutLicenseCountRow,
                                                &[
                                                    ("license", licence),
                                                    ("count", &count.to_string()),
                                                ],
                                            ),
                                            cx,
                                        )
                                    },
                                ))
                            }),
                    );
            }
            LicenceInventoryState::Missing => {
                licences_card = licences_card.child(kit::status_line(
                    "about-licences-missing",
                    StatusKind::Failed,
                    i18n::t_in(locale, Key::SettingsAboutLicensesMissing),
                    cx,
                ));
            }
            LicenceInventoryState::Invalid { reason } => {
                licences_card = licences_card.child(kit::status_line(
                    "about-licences-invalid",
                    StatusKind::Failed,
                    i18n::fmt_in(
                        locale,
                        Key::SettingsAboutLicensesInvalid,
                        &[("reason", reason)],
                    ),
                    cx,
                ));
            }
        }
        licences_card = licences_card.child(
            row().children(
                [
                    AboutDocumentKind::ThirdPartyNotices,
                    AboutDocumentKind::Licence,
                    AboutDocumentKind::Notice,
                ]
                .map(|kind| kit::focus_target(open_doc_button(locale, facts, kind))),
            ),
        );

        kit::stack()
            .flex_none()
            .items_stretch()
            .gap(kit::SPACE_4)
            .child(facts_card)
            .children(mismatches.iter().enumerate().map(|(i, mismatch)| {
                kit::status_line(
                    format!("about-mismatch-{i}"),
                    StatusKind::Failed,
                    localized_mismatch(locale, mismatch),
                    cx,
                )
            }))
            .child(licences_card)
    }
}
