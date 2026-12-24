//! Settings › About pane: unified About hero, Build facts, third-party
//! licenses, and folded Help & diagnostics.

use broscribe_platform::about::{
    AboutDocumentKind, AboutFacts, BuildInfoState, LicenceInventoryState,
};
use gpui::px;

use crate::i18n::{self, Key, Locale};
use crate::views::about::{
    agent_protocol_in, build_fact_rows, licence_lines, license_count_in, mismatch_lines,
    open_doc_button,
};

use super::render::{settings_card, settings_card_row, settings_group, settings_section};
use super::*;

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
                kit::status_line(
                    "about-agent-protocol",
                    StatusKind::Failed,
                    agent_protocol_in(locale, protocol),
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
                                                    && this.window_page == SettingsPage::About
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
                        failure_text(
                            i18n::t_in(locale, Key::SettingsAboutUnavailable),
                            &core_user_text_in(locale, why),
                            "",
                        ),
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
        let facts_card = settings_card(cx).id("about-build-card").children(
            build_fact_rows(locale, facts, cx)
                .into_iter()
                .enumerate()
                .map(|(ix, fact)| settings_card_row(ix > 0, cx).child(fact)),
        );

        let mut licences_card = settings_group(cx)
            .id("about-third-party-licences")
            .anchor_scroll(Some(self.about_licences_anchor.clone()))
            .track_focus(&self.about_licences_focus)
            .children(licence_lines(locale, &facts.licences, cx));
        if let LicenceInventoryState::Present(inventory) = &facts.licences {
            licences_card = licences_card.child(
                kit::stack()
                    .items_stretch()
                    .gap(kit::SPACE_1)
                    .child(kit::focus_target(kit::disclosure(
                        "about-licence-toggle",
                        i18n::t_in(locale, Key::SettingsAboutLicenseCountsToggle),
                        self.about_licence_counts_open,
                        cx,
                        |this, _, cx| {
                            this.about_licence_counts_open = !this.about_licence_counts_open;
                            cx.notify();
                        },
                    )))
                    .when(self.about_licence_counts_open, |list| {
                        list.children(inventory.by_licence.iter().enumerate().map(
                            |(i, (licence, count))| {
                                muted(
                                    format!("about-licence-{i}"),
                                    license_count_in(locale, licence, *count),
                                    cx,
                                )
                            },
                        ))
                    }),
            );
        }
        licences_card = licences_card.child(
            row().children(
                [
                    AboutDocumentKind::ThirdPartyNotices,
                    AboutDocumentKind::Licence,
                    AboutDocumentKind::Notice,
                ]
                .map(|kind| kit::focus_target(open_doc_button(locale, facts, kind).outline())),
            ),
        );

        kit::stack()
            .flex_none()
            .items_stretch()
            .gap(kit::SPACE_4)
            .child(facts_card)
            .children(mismatch_lines(locale, facts, cx))
            .child(licences_card)
    }
}
