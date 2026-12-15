//! Settings › General pane and App language picker.

use broscribe_core::config::{AppLanguage, ReadingSize, ThemeChoice};
use broscribe_platform_native::NativePlatform;

use crate::i18n::{self, Key, Locale};
use crate::ui::preferred_languages::{PreferredLanguageAction, PreferredLanguagesEditor};
use crate::ui::select::{OptionItem, Picker};

use super::render::{settings_group, switch_setting};
use super::*;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum LoginError {
    UnexpectedAnswer,
    Cli(String),
}

impl LoginError {
    pub(super) fn message_in(&self, locale: Locale) -> &str {
        match self {
            Self::UnexpectedAnswer => i18n::t_in(locale, Key::CommonUnexpectedAnswer),
            Self::Cli(detail) => detail.as_str(),
        }
    }
}

pub(super) fn theme_choice_label_in(locale: Locale, choice: ThemeChoice) -> &'static str {
    let key = match choice {
        ThemeChoice::System => Key::SettingsGeneralThemeSystem,
        ThemeChoice::Light => Key::SettingsGeneralThemeLight,
        ThemeChoice::Dark => Key::SettingsGeneralThemeDark,
    };
    i18n::t_in(locale, key)
}

pub(super) fn reading_size_label_in(locale: Locale, size: ReadingSize) -> &'static str {
    let key = match size {
        ReadingSize::Small => Key::SettingsGeneralTextSizeSmall,
        ReadingSize::Standard => Key::SettingsGeneralTextSizeStandard,
        ReadingSize::Large => Key::SettingsGeneralTextSizeLarge,
        ReadingSize::Larger => Key::SettingsGeneralTextSizeLarger,
        ReadingSize::Largest => Key::SettingsGeneralTextSizeLargest,
    };
    i18n::t_in(locale, key)
}

pub(super) fn login_description_in(
    locale: Locale,
    place: broscribe_platform::StatusIconPlace,
) -> &'static str {
    use broscribe_platform::StatusIconPlace::*;
    let key = match place {
        MenuBar => Key::SettingsGeneralLoginDescMenuBar,
        NotificationArea => Key::SettingsGeneralLoginDescNotificationArea,
        SystemTray => Key::SettingsGeneralLoginDescSystemTray,
        NoTrayHost => Key::SettingsGeneralLoginDescNoTray,
    };
    i18n::t_in(locale, key)
}

#[cfg(test)]
pub(super) fn login_description(place: broscribe_platform::StatusIconPlace) -> &'static str {
    login_description_in(Locale::EnUs, place)
}

pub(super) fn app_language_options(locale: Locale, resolved_system: Locale) -> Vec<OptionItem> {
    let mut options = Vec::with_capacity(1 + Locale::ALL.len());
    options.push(OptionItem::new(
        "system",
        i18n::system_language_label_in(locale, resolved_system),
    ));
    for candidate in Locale::ALL {
        options.push(OptionItem::new(candidate.tag(), candidate.autonym()));
    }
    options
}

impl SettingsView {
    pub(super) fn append_general_pane(
        &self,
        content: kit::ScrollArea,
        narrow: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> kit::ScrollArea {
        let locale = i18n::locale(cx);
        content
            .child(
                settings_group(cx)
                    .child(heading(
                        "settings-starting",
                        i18n::t_in(locale, Key::SettingsGeneralStartingHeading),
                    ))
                    .child(self.render_login(cx))
                    .when(
                        NativePlatform::host_platform() == broscribe_platform::HostPlatform::MacOs,
                        |el| el.child(self.render_status_item(cx)),
                    ),
            )
            .child(
                settings_group(cx)
                    .child(heading(
                        "settings-text-and-appearance",
                        i18n::t_in(locale, Key::SettingsGeneralAppearanceHeading),
                    ))
                    .child(self.render_reading_size(!narrow && self.use_vertical_fields(cx), cx))
                    .child(self.render_text_size_shortcuts(window, cx))
                    .child(self.render_theme_choice(cx)),
            )
            .child(
                settings_group(cx)
                    .child(heading(
                        "settings-app-language-group",
                        i18n::t_in(locale, Key::SettingsGeneralLanguageHeading),
                    ))
                    .child(self.render_app_language(cx))
                    .child(self.render_your_languages(cx)),
            )
            .child(
                settings_group(cx)
                    .child(heading(
                        "settings-setup-group",
                        i18n::t_in(locale, Key::SettingsGeneralSetupHeading),
                    ))
                    .child(kit::field_row(
                        "settings-setup",
                        i18n::t_in(locale, Key::SettingsGeneralSetupLabel),
                        Some((
                            "settings-setup-help".into(),
                            i18n::t_in(locale, Key::SettingsGeneralSetupHelp).into(),
                        )),
                        self.use_vertical_fields(cx),
                        |_| {
                            Button::new("open-setup")
                                .label(i18n::t_in(locale, Key::SettingsGeneralSetupOpen))
                                .on_click(
                                    cx.listener(|this, _, window, cx| this.open_setup(window, cx)),
                                )
                        },
                        cx,
                    ))
                    .children(self.setting_notice("setup", cx)),
            )
            .child(self.render_agent_maintenance(cx))
    }

    pub(super) fn set_app_language(&mut self, value: &str, cx: &mut Context<Self>) {
        let target = if value == AppLanguage::System.as_canonical_str() {
            AppLanguage::System
        } else if let Some(locale) = Locale::from_tag(value) {
            AppLanguage::Fixed(locale)
        } else {
            return;
        };
        if self.state.read(cx).config().app.language == target {
            return;
        }
        self.apply_setting(
            "app-language",
            move |config| config.app.language = target,
            cx,
        );
    }

    pub(super) fn render_app_language(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let locale = i18n::locale(cx);
        let stored = &self.state.read(cx).config().app.language;
        let resolved_system = AppLanguage::System.resolve(i18n::system_locales(cx));
        let options = app_language_options(locale, resolved_system);
        let selected = stored.as_canonical_str().to_owned();
        let saving = self.saving.contains("app-language");
        let unknown_tag = stored.unknown_stored().map(str::to_owned);
        kit::stack()
            .items_stretch()
            .child(kit::field_row(
                "settings-app-language",
                i18n::t_in(locale, Key::SettingsGeneralAppLanguageLabel),
                Some((
                    "settings-app-language-help".into(),
                    i18n::t_in(locale, Key::SettingsGeneralAppLanguageHelp).into(),
                )),
                self.use_vertical_fields(cx),
                |label| {
                    div().min_w_0().w(gpui::rems(18.)).max_w_full().child(
                        Picker::new(
                            "app-language",
                            label,
                            options,
                            selected,
                            cx,
                            |this, value, _, cx| this.set_app_language(value, cx),
                        )
                        .searchable(false)
                        .disabled(saving),
                    )
                },
                cx,
            ))
            .children(unknown_tag.map(|tag| {
                kit::status_line(
                    "settings-app-language-unknown",
                    StatusKind::Info,
                    i18n::fmt_in(
                        locale,
                        Key::SettingsGeneralAppLanguageUnknown,
                        &[("tag", &tag)],
                    ),
                    cx,
                )
            }))
            .children(self.setting_notice("app-language", cx))
    }

    pub(super) fn apply_preferred_language_action(
        &mut self,
        action: PreferredLanguageAction,
        cx: &mut Context<Self>,
    ) {
        let control = PREFERRED_LANGUAGES_CONTROL;
        if !self.begin_save(control, cx) {
            return;
        }
        let task = save_preferred_language(&self.state, action.clone(), cx);
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                if let PreferredLanguageAction::Add(tag) = action {
                    this.failed_language_add = result.is_err().then_some(tag);
                }
                this.finish_save_cause(control, result, cx);
            });
        })
        .detach();
    }

    pub(super) fn render_your_languages(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let locale = i18n::locale(cx);
        let languages = self.state.read(cx).config().effective_preferred_languages();
        let saving = self.saving.contains(PREFERRED_LANGUAGES_CONTROL);
        kit::stack()
            .items_stretch()
            .child(kit::field(
                "settings-your-languages",
                i18n::t_in(locale, Key::PreferredLanguagesTitle),
                Some((
                    "settings-your-languages-help".into(),
                    i18n::t_in(locale, Key::PreferredLanguagesHelp).into(),
                )),
                |label| {
                    PreferredLanguagesEditor::new("settings-your-languages", &languages, saving)
                        .retry_add(self.failed_language_add.as_deref())
                        .aria_label(label)
                        .render(cx, |this, action, _, cx| {
                            this.apply_preferred_language_action(action, cx);
                        })
                },
                cx,
            ))
            .children(self.setting_notice(PREFERRED_LANGUAGES_CONTROL, cx))
    }

    fn render_text_size_shortcuts(&self, window: &Window, cx: &App) -> Div {
        let locale = i18n::locale(cx);
        row()
            .children(
                gpui::component::kbd::Kbd::binding_for_action(
                    &crate::menu::LargerText,
                    None,
                    window,
                )
                .map(|key| {
                    row()
                        .child(muted(
                            "settings-text-size-Larger",
                            i18n::t_in(locale, Key::SettingsGeneralTextSizeShortcutLarger),
                            cx,
                        ))
                        .child(key)
                }),
            )
            .children(
                gpui::component::kbd::Kbd::binding_for_action(
                    &crate::menu::SmallerText,
                    None,
                    window,
                )
                .map(|key| {
                    row()
                        .child(muted(
                            "settings-text-size-Smaller",
                            i18n::t_in(locale, Key::SettingsGeneralTextSizeShortcutSmaller),
                            cx,
                        ))
                        .child(key)
                }),
            )
            .children(
                gpui::component::kbd::Kbd::binding_for_action(
                    &crate::menu::StandardTextSize,
                    None,
                    window,
                )
                .map(|key| {
                    row()
                        .child(muted(
                            "settings-text-size-Standard",
                            i18n::t_in(locale, Key::SettingsGeneralTextSizeShortcutStandard),
                            cx,
                        ))
                        .child(key)
                }),
            )
    }

    /// Appearance (`[appearance] theme`): System (the default), Light or
    /// Dark, one radio each.
    pub(super) fn render_theme_choice(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let locale = i18n::locale(cx);
        let current = self.state.read(cx).config().appearance.theme;
        let title_text = i18n::t_in(locale, Key::SettingsGeneralThemeTitle);
        let mut group = ChoiceGroup::new(kit::choice_row(), "settings-theme", title_text);
        for (ix, choice) in ThemeChoice::ALL.into_iter().enumerate() {
            group = group.option(kit::radio_option(
                ("theme", ix),
                theme_choice_label_in(locale, choice),
                choice == current,
                true,
                cx,
                move |this, _, cx| this.set_theme_choice(choice, cx),
            ));
        }
        kit::field_heading(
            "settings-theme-title",
            title_text,
            Some((
                "settings-theme-note".into(),
                i18n::t_in(locale, Key::SettingsGeneralThemeNote).into(),
            )),
            |_| group,
            cx,
        )
        .children(self.setting_notice("theme", cx))
    }

    /// Reading size (`[appearance] reading_size`): one radio per step,
    /// smallest first. The app applies it to the theme's text sizes;
    /// colours and theme stay as they are.
    pub(super) fn render_reading_size(
        &self,
        inline: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let locale = i18n::locale(cx);
        let current = self.state.read(cx).config().appearance.reading_size;
        let layout = if inline {
            kit::choice_row()
        } else {
            div().flex().flex_col().items_start().gap(kit::SPACE_1)
        };
        let title_text = i18n::t_in(locale, Key::SettingsGeneralTextSizeTitle);
        let mut group = ChoiceGroup::new(
            layout.debug_selector(|| "settings-reading-size".into()),
            "settings-reading-size",
            title_text,
        );
        for (ix, size) in ReadingSize::ALL.into_iter().enumerate() {
            let selected = size == current;
            let label = reading_size_label_in(locale, size);
            group = group.option(kit::radio_option(
                ("reading-size", ix),
                label,
                selected,
                true,
                cx,
                move |this, _, cx| this.set_reading_size(size, cx),
            ));
        }
        kit::field_heading(
            "settings-reading-size-title",
            title_text,
            Some((
                "settings-reading-size-note".into(),
                i18n::t_in(locale, Key::SettingsGeneralTextSizeNote).into(),
            )),
            |_| group,
            cx,
        )
        .children(self.setting_notice("reading-size", cx))
    }

    pub(super) fn render_status_item(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let locale = i18n::locale(cx);
        let enabled = self.state.read(cx).config().show_status_item();
        let control = Switch::new("settings-status-item")
            .when(self.use_vertical_fields(cx), |switch| switch.large())
            .checked(enabled)
            .disabled(self.saving.contains("status-item"))
            .on_change(cx.listener(|this, checked, _, cx| {
                let show = *checked;
                this.apply_setting(
                    "status-item",
                    move |c| c.app.show_status_item = Some(show),
                    cx,
                );
            }));
        switch_setting(
            "settings-status-item-title",
            "settings-status-item-state",
            i18n::t_in(locale, Key::SettingsGeneralStatusItemTitle),
            (
                "settings-status-item-note",
                i18n::t_in(locale, Key::SettingsGeneralStatusItemNote),
            ),
            enabled,
            control,
            cx,
        )
        .children(self.setting_notice("status-item", cx))
    }

    pub(super) fn render_login(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let locale = i18n::locale(cx);
        let login = &self.login;
        let enabled = login
            .value
            .unwrap_or_else(|| self.state.read(cx).config().open_at_login());
        let pending = if login.running {
            Some(i18n::t_in(locale, Key::CommonSaving))
        } else if login.value.is_none() && login.error.is_none() {
            Some(i18n::t_in(locale, Key::SettingsGeneralLoginChecking))
        } else {
            None
        };
        let control = Switch::new("settings-login")
            .when(self.use_vertical_fields(cx), |switch| switch.large())
            .checked(enabled)
            .disabled(login.running)
            .on_change(cx.listener(|this, checked, _, cx| this.set_open_at_login(*checked, cx)));
        switch_setting(
            "settings-login-title",
            "settings-login-state",
            i18n::t_in(locale, Key::SettingsGeneralLoginTitle),
            (
                "settings-login-note",
                login_description_in(locale, self.tray_place),
            ),
            enabled,
            control,
            cx,
        )
        .children(pending.map(|message| {
            kit::status_line("settings-login-pending", StatusKind::Pending, message, cx)
        }))
        .children(login.error.as_ref().map(|e| {
            kit::status_line(
                "settings-login-error",
                StatusKind::Failed,
                failure_text(
                    i18n::t_in(locale, Key::SettingsChangeFailed),
                    e.message_in(locale),
                    "",
                ),
                cx,
            )
        }))
        .when(
            self.tray_place == broscribe_platform::StatusIconPlace::NoTrayHost,
            |el| {
                el.child(kit::banner(
                    "settings-no-tray",
                    StatusKind::Info,
                    Role::Note,
                    i18n::t_in(locale, Key::ShellTrayNoTray),
                    cx,
                ))
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::super::maintenance::Operation;
    use super::super::render::settings_landmark_in;
    use super::super::tests::{TestCli, settings_host_window_with, settings_root_window_with};
    use super::*;
    use broscribe_core::maintenance::Mode;
    use broscribe_ipc::agent::{AgentPing, AgentReadiness};
    use gpui::Role;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn agent_ready_cli(stopped: Arc<AtomicBool>) -> TestCli {
        TestCli::fake(move |req, _| {
            let cmd = req.full_joined();
            if cmd.contains("daemon stop") {
                stopped.store(true, Ordering::SeqCst);
                Ok(serde_json::json!({"running": false}))
            } else if cmd.contains("daemon status") {
                if stopped.load(Ordering::SeqCst) {
                    Ok(serde_json::json!({
                        "observation": "absent",
                        "service_status": "stopped"
                    }))
                } else {
                    let ping = serde_json::to_value(AgentPing {
                        pid: 1234,
                        version: "0.6.0".into(),
                        protocol: broscribe_ipc::PROTOCOL_VERSION,
                        build: None,
                        mode: Mode::Normal,
                        readiness: AgentReadiness::NormalOperational,
                    })
                    .unwrap();
                    Ok(serde_json::json!({
                        "observation": "verified",
                        "agent": ping
                    }))
                }
            } else {
                Ok(serde_json::json!({"open_at_login": false}))
            }
        })
    }

    fn pick_app_language(visual: &mut gpui::VisualTestContext, option_label: &str) {
        kit::dialog_gate::click(visual, "app-language", Role::ComboBox);
        let (target_idx, current_idx) = visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let list = tree
                .nodes
                .iter()
                .position(|node| node.role == "List")
                .expect("open app-language dropdown list");
            let subtree = tree.subtree(list);
            assert!(
                !subtree.iter().any(|&ix| tree.nodes[ix].role == "TextInput"),
                "app-language picker must be non-searchable"
            );
            let items: Vec<_> = subtree
                .into_iter()
                .filter(|&ix| tree.nodes[ix].role == "ListItem")
                .map(|ix| tree.nodes[ix].name.as_str())
                .collect();
            let target_idx = items
                .iter()
                .position(|&name| name == option_label)
                .unwrap_or_else(|| {
                    panic!("app-language option {option_label:?} missing from {items:?}")
                });
            let json: serde_json::Value =
                serde_json::from_str(&window.debug_a11y_tree_json().expect("a11y tree JSON"))
                    .expect("parse a11y tree JSON");
            let current_idx = json["nodes"]
                .as_object()
                .into_iter()
                .flat_map(|nodes| nodes.values())
                .find(|node| {
                    let aria = &node["aria"];
                    aria["role"].as_str() == Some("ListItem")
                        && (aria["selected"].as_bool() == Some(true)
                            || aria["selected"].as_str() == Some("true"))
                })
                .and_then(|node| node["aria"]["position_in_set"].as_u64())
                .map(|pos| pos as usize);
            (target_idx, current_idx)
        });
        match current_idx {
            Some(cur) if target_idx > cur => {
                for _ in 0..(target_idx - cur) {
                    visual.simulate_keystrokes("down");
                }
            }
            Some(cur) if cur > target_idx => {
                for _ in 0..(cur - target_idx) {
                    visual.simulate_keystrokes("up");
                }
            }
            Some(_) => {}
            None => {
                for _ in 0..=target_idx {
                    visual.simulate_keystrokes("down");
                }
            }
        }
        visual.simulate_keystrokes("enter");
        visual.run_until_parked();
        kit::dialog_gate::draw(visual);
    }

    #[gpui::test]
    fn app_language_picker_switches_live_persists_config_and_relabels_settings_and_agent(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let stopped = Arc::new(AtomicBool::new(false));
        let mut initial = Config::default();
        initial.app.language = AppLanguage::Fixed(Locale::EnUs);
        let (state, main, view, visual) =
            settings_host_window_with(cx, dir.path(), initial, agent_ready_cli(stopped.clone()));
        let data_dir = state.read_with(visual, |state, _| state.paths().data_dir.clone());
        visual.simulate_resize(gpui::size(px(1280.), px(2000.)));
        visual.update(|window, cx| {
            i18n::set_system_locales(vec!["pt-BR".into()], cx);
            crate::menu::install_app_menu(Some(&state), |_, _| {}, cx);
            crate::ui::follow_reading_size(&state, cx);
            view.update(cx, |view, cx| {
                view.tray_place = broscribe_platform::StatusIconPlace::NoTrayHost;
                view.set_page(SettingsPage::General, window, cx);
            });
        });
        visual.run_until_parked();
        let host = main.read_with(visual, |m, _| m.host_for_test());
        assert_eq!(
            visual.window_title(),
            Some(crate::ui::windows::title_for_in(
                Locale::EnUs,
                host,
                "General"
            ))
        );

        // Open the Stop Agent confirmation dialog, then switch to French via picker/config
        // to prove open Agent confirmations, Settings chrome, General rows and text-size
        // shortcut labels all relabel live.
        kit::dialog_gate::click(visual, Operation::AgentStop.id(), Role::Button);
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("settings-operation-title")).1,
                "Stop BroScribe Agent?"
            );
            state.update(cx, |state, cx| {
                let mut config = state.config().clone();
                config.app.language = AppLanguage::Fixed(Locale::FrFr);
                state.set_config(config, cx);
            });
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("settings-operation-title")).1,
                "Arrêter BroScribe Agent\u{a0}?"
            );
            assert_eq!(
                tree.read(tree.find("settings-agent-changes")).1,
                "L’enregistrement et la transcription attendent que BroScribe Agent s’exécute de nouveau."
            );
            assert_eq!(
                tree.read(tree.find("settings-operation-accept")).1,
                "Arrêter l’agent"
            );
            assert_eq!(
                tree.read(tree.find("settings-operation-cancel")).1,
                "Annuler"
            );
        });
        // Confirm Stop Agent and verify live French feedback and reload observation.
        kit::dialog_gate::click(visual, "settings-operation-accept", Role::Button);
        visual.run_until_parked();
        visual.update(|window, cx| {
            assert_eq!(i18n::locale(cx), Locale::FrFr);
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("settings-agent-observation")).1,
                "Arrêté. L’enregistrement et la transcription attendent le démarrage de BroScribe Agent."
            );
            assert_eq!(
                tree.read(tree.find("settings-agent-stop-0")).1,
                "BroScribe Agent arrêté."
            );
            // Reset to English so real Picker UI interaction drives every transition next.
            state.update(cx, |state, cx| {
                let mut config = state.config().clone();
                config.app.language = AppLanguage::Fixed(Locale::EnUs);
                state.set_config(config, cx);
            });
        });
        visual.run_until_parked();

        // Select French in the App language picker and verify persistence + relabeling.
        pick_app_language(visual, "Français (France)");
        let saved = Config::load(&data_dir).unwrap();
        assert_eq!(saved.app.language, AppLanguage::Fixed(Locale::FrFr));
        assert!(
            std::fs::read_to_string(Config::path(&data_dir))
                .unwrap()
                .contains("language = \"fr-FR\"")
        );
        assert_eq!(
            visual.window_title(),
            Some(crate::ui::windows::title_for_in(
                Locale::FrFr,
                host,
                "Général"
            ))
        );
        visual.update(|window, cx| {
            assert_eq!(i18n::locale(cx), Locale::FrFr);
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.nodes[tree.find("settings-sidebar-owner")].name,
                "Sections des réglages"
            );
            assert_eq!(
                tree.read(tree.find("settings-page-title")),
                ("Heading", "Général")
            );
            assert_eq!(
                tree.read(tree.find("settings-app-language")),
                ("Label", "Langue de l’application")
            );
            assert_eq!(
                tree.read(tree.find("settings-text-size-Larger")),
                ("Label", "Plus grand")
            );
            assert_eq!(
                tree.read(tree.find("settings-no-tray")),
                ("Note", i18n::t_in(Locale::FrFr, Key::ShellTrayNoTray))
            );
            assert_eq!(
                tree.read(tree.find("settings-agent-stop-0")).1,
                "BroScribe Agent arrêté."
            );
        });

        // Switch to Portuguese (Brazil), then back to System (resolving to pt-BR from SystemLocales).
        pick_app_language(visual, "Português (Brasil)");
        assert_eq!(
            Config::load(&data_dir).unwrap().app.language,
            AppLanguage::Fixed(Locale::PtBr)
        );
        assert_eq!(
            visual.window_title(),
            Some(crate::ui::windows::title_for_in(
                Locale::PtBr,
                host,
                "Geral"
            ))
        );
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("settings-app-language")),
                ("Label", "Idioma do aplicativo")
            );
            assert_eq!(
                tree.read(tree.find("settings-agent-stop-0")).1,
                "BroScribe Agent parado."
            );
        });

        pick_app_language(visual, "Sistema · Português (Brasil)");
        assert_eq!(
            Config::load(&data_dir).unwrap().app.language,
            AppLanguage::System
        );
        assert!(
            !std::fs::read_to_string(Config::path(&data_dir))
                .unwrap()
                .contains("language ="),
            "System must omit [app] language from config.toml"
        );
    }

    #[gpui::test]
    fn unknown_app_language_shows_info_note_and_survives_unrelated_setting_save(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let stopped = Arc::new(AtomicBool::new(true));
        let mut initial = Config::default();
        initial.app.language = AppLanguage::Unknown("es-ES".into());
        let (state, view, visual) =
            settings_root_window_with(cx, dir.path(), initial, agent_ready_cli(stopped));
        let data_dir = state.read_with(visual, |state, _| state.paths().data_dir.clone());
        visual.simulate_resize(gpui::size(px(1280.), px(900.)));
        visual.update(|window, cx| {
            i18n::set_system_locales(Vec::new(), cx);
            crate::ui::follow_reading_size(&state, cx);
            view.update(cx, |view, cx| {
                view.set_page(SettingsPage::General, window, cx);
            });
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let note = tree.read(tree.find("settings-app-language-unknown"));
            assert_eq!(note.0, "Status");
            assert!(note.1.contains("es-ES"), "{note:?}");
            let select = gpui::base::test_support::snapshots(window)
                .into_iter()
                .find(|node| {
                    node.role() == Some(Role::ComboBox)
                        && node
                            .path()
                            .last()
                            .is_some_and(|part| part.to_string() == "app-language")
                })
                .expect("app-language picker");
            assert_eq!(select.value(), Some("System · English (United States)"));
        });

        // Saving an unrelated setting must keep the unrecognized stored language intact.
        view.update(visual, |view, cx| {
            view.set_theme_choice(ThemeChoice::Dark, cx);
        });
        visual.run_until_parked();
        assert_eq!(
            Config::load(&data_dir).unwrap().app.language,
            AppLanguage::Unknown("es-ES".into())
        );
        assert!(
            std::fs::read_to_string(Config::path(&data_dir))
                .unwrap()
                .contains("language = \"es-ES\"")
        );

        // Explicitly choosing a supported locale replaces the unrecognized tag and hides the note.
        view.update(visual, |view, cx| {
            view.set_app_language("fr-FR", cx);
        });
        visual.run_until_parked();
        assert_eq!(
            Config::load(&data_dir).unwrap().app.language,
            AppLanguage::Fixed(Locale::FrFr)
        );
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(
                !tree.nodes.iter().any(|node| node.name.contains("es-ES")),
                "unknown-language notice should clear once a known language is saved"
            );
        });
    }

    #[test]
    fn settings_landmark_differs_from_title_in_every_locale() {
        use crate::ui::a11y_name;
        for locale in Locale::ALL {
            let (landmark_id, landmark_role, landmark) =
                a11y_name(&settings_landmark_in(locale)).expect("landmark node");
            let page_title = i18n::t_in(locale, Key::SettingsTitle);
            assert_eq!(
                (landmark_id.as_str(), landmark_role),
                ("settings", Role::Main)
            );
            assert_ne!(
                landmark.to_lowercase(),
                page_title.to_lowercase(),
                "{locale:?}"
            );
        }
    }

    #[gpui::test]
    fn general_and_sidebar_fit_without_horizontal_overflow_in_en_fr_pt_at_largest(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let stopped = Arc::new(AtomicBool::new(false));
        let mut initial = Config::default();
        initial.appearance.reading_size = ReadingSize::Largest;
        let (state, main, view, visual) =
            settings_host_window_with(cx, dir.path(), initial, agent_ready_cli(stopped));
        visual.simulate_resize(gpui::size(px(2200.), px(1100.)));
        visual.update(|window, cx| {
            crate::ui::follow_reading_size(&state, cx);
            view.update(cx, |view, cx| {
                view.set_page(SettingsPage::General, window, cx);
            });
        });

        const PAGE_SELECTORS: [&str; 14] = [
            "settings-page-0",
            "settings-page-1",
            "settings-page-2",
            "settings-page-3",
            "settings-page-4",
            "settings-page-5",
            "settings-page-6",
            "settings-page-7",
            "settings-page-8",
            "settings-page-9",
            "settings-page-10",
            "settings-page-11",
            "settings-page-12",
            "settings-page-13",
        ];

        for locale in Locale::ALL {
            visual.update(|window, cx| {
                state.update(cx, |state, cx| {
                    let mut config = state.config().clone();
                    config.app.language = AppLanguage::Fixed(locale);
                    state.set_config(config, cx);
                });
                crate::ui::apply_reading_size(ReadingSize::Largest, cx);
                window.set_rem_size(cx.theme().font_size);
            });
            visual.run_until_parked();
            visual.update(|window, cx| {
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                for (index, page) in SettingsPage::ALL.into_iter().enumerate() {
                    let selector = PAGE_SELECTORS[index];
                    assert_eq!(
                        tree.read(tree.find(selector)),
                        ("ListBoxOption", page.title_in(locale)),
                        "{locale:?} {selector}"
                    );
                }
            });
            let content = visual.debug_bounds("settings-page-content").unwrap();
            let reading_size = visual.debug_bounds("settings-reading-size").unwrap();
            let sidebar = visual.debug_bounds("settings-sidebar-pages").unwrap();
            assert!(
                reading_size.left() >= content.left() && reading_size.right() <= content.right(),
                "{locale:?}: reading size {reading_size:?} exceeds {content:?}"
            );
            assert!(
                reading_size.size.width > px(0.) && reading_size.size.height > px(0.),
                "{locale:?}: empty reading size bounds {reading_size:?}"
            );
            let combo = visual.update(|window, _| {
                gpui::base::test_support::snapshots(window)
                    .into_iter()
                    .find(|node| {
                        node.role() == Some(Role::ComboBox)
                            && node
                                .path()
                                .last()
                                .is_some_and(|part| part.to_string() == "app-language")
                    })
                    .expect("app-language combo box")
                    .bounds()
            });
            assert!(
                combo.left() >= content.left() && combo.right() <= content.right(),
                "{locale:?}: app-language {combo:?} exceeds {content:?}"
            );
            for (index, selector) in PAGE_SELECTORS.into_iter().enumerate() {
                if index >= 9 {
                    let page = SettingsPage::ALL[index];
                    visual.update(|window, cx| {
                        main.update(cx, |main, _| main.scroll_settings_sidebar_to(page));
                        window.draw(cx).clear(cx);
                    });
                }
                let row = visual.debug_bounds(selector).unwrap();
                assert!(
                    row.left() >= sidebar.left() && row.right() <= sidebar.right(),
                    "{locale:?}: {selector} {row:?} exceeds sidebar {sidebar:?}"
                );
                assert!(
                    row.top() >= sidebar.top() && row.bottom() <= sidebar.bottom(),
                    "{locale:?}: {selector} {row:?} overflows sidebar vertically {sidebar:?}"
                );
            }
            visual.update(|window, cx| {
                main.update(cx, |main, _| {
                    main.scroll_settings_sidebar_to(SettingsPage::General)
                });
                window.draw(cx).clear(cx);
            });
        }
    }

    #[gpui::test]
    fn your_languages_editor_adds_reorders_removes_and_persists_without_touching_meeting_language(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let stopped = Arc::new(AtomicBool::new(true));
        let mut initial = Config::default();
        initial.default_language = Some("fr".into());
        initial.setup.completed_steps = vec!["models".into()];
        let (state, view, visual) =
            settings_root_window_with(cx, dir.path(), initial, agent_ready_cli(stopped));
        let data_dir = state.read_with(visual, |state, _| state.paths().data_dir.clone());
        visual.simulate_resize(gpui::size(px(1280.), px(900.)));
        visual.update(|window, cx| {
            crate::ui::follow_reading_size(&state, cx);
            view.update(cx, |view, cx| {
                view.set_page(SettingsPage::General, window, cx);
            });
        });
        visual.run_until_parked();

        let button_snapshot = |window: &mut Window, id: &str| {
            gpui::base::test_support::snapshots(window)
                .into_iter()
                .find(|node| {
                    node.path()
                        .last()
                        .is_some_and(|part| part.to_string() == id)
                })
        };
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("settings-your-languages-chips")),
                ("Group", "Your languages")
            );
            assert_eq!(
                tree.read(tree.find("settings-your-languages-chip-fr")),
                ("Label", "FR · Français · French")
            );
            assert_eq!(
                button_snapshot(window, "settings-your-languages-move-fr")
                    .and_then(|n| n.disabled()),
                Some(true)
            );
            assert_eq!(
                button_snapshot(window, "settings-your-languages-remove-fr")
                    .and_then(|n| n.disabled()),
                Some(true)
            );
            assert_eq!(
                tree.nodes[tree.find("settings-your-languages-remove-fr")].description,
                "Keep at least one language."
            );
        });

        let open_add_list = |visual: &mut gpui::VisualTestContext| {
            let add_bounds = visual.update(|window, cx| {
                crate::ui::a11y_tree::draw_and_read(window, cx);
                gpui::base::test_support::snapshots(window)
                    .into_iter()
                    .find(|node| {
                        node.role() == Some(Role::ComboBox)
                            && node.value() == Some("Add a language…")
                    })
                    .expect("Add a language… ComboBox")
                    .bounds()
            });
            visual.simulate_click(
                gpui::point(add_bounds.center().x, add_bounds.top() + px(12.)),
                Default::default(),
            );
            visual.run_until_parked();
        };

        open_add_list(visual);
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let list_ix = tree
                .nodes
                .iter()
                .position(|node| node.role == "List" && node.name == "Add a language…")
                .expect("Add a language… open list");
            let names: Vec<&str> = tree
                .subtree(list_ix)
                .into_iter()
                .filter(|&ix| tree.nodes[ix].role == "ListItem")
                .map(|ix| tree.nodes[ix].name.as_str())
                .collect();
            assert!(!names.contains(&"Automatic"));
            assert!(!names.contains(&"Français · French"));
        });
        visual.simulate_input("pt-br");
        visual.run_until_parked();
        visual.simulate_keystrokes("enter");
        visual.run_until_parked();

        let saved = Config::load(&data_dir).unwrap();
        assert_eq!(saved.effective_preferred_languages(), vec!["fr", "pt-BR"]);
        assert_eq!(saved.default_language.as_deref(), Some("fr"));
        assert_eq!(saved.setup.completed_steps, vec!["models"]);

        // Re-opening Add a language… no longer offers the newly added Portuguese (Brazil).
        open_add_list(visual);
        visual.simulate_input("Portug");
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let list_ix = tree
                .nodes
                .iter()
                .position(|node| node.role == "List" && node.name == "Add a language…")
                .expect("Add a language… filtered list");
            let names: Vec<&str> = tree
                .subtree(list_ix)
                .into_iter()
                .filter(|&ix| tree.nodes[ix].role == "ListItem")
                .map(|ix| tree.nodes[ix].name.as_str())
                .collect();
            assert!(
                !names.contains(&"Português (Brasil) · Portuguese (Brazil)"),
                "{names:?}"
            );
        });
        // Add an unlisted custom tag "yue-Hant".
        visual.simulate_keystrokes("escape");
        visual.run_until_parked();
        open_add_list(visual);
        visual.simulate_input("yue-hant");
        visual.run_until_parked();
        visual.simulate_keystrokes("enter");
        visual.run_until_parked();
        assert_eq!(
            Config::load(&data_dir)
                .unwrap()
                .effective_preferred_languages(),
            vec!["fr", "pt-BR", "yue-Hant"]
        );
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("settings-your-languages-chip-yue-Hant")),
                ("Label", "yue-Hant")
            );
        });

        // Keyboard focus follows "Move yue-Hant earlier" when promoted twice to index 0.
        for _ in 0..32 {
            let focused = visual.update(|window, cx| {
                crate::ui::a11y_tree::draw_and_read(window, cx);
                button_snapshot(window, "settings-your-languages-move-yue-Hant")
                    .and_then(|n| n.focused())
                    == Some(true)
            });
            if focused {
                break;
            }
            visual.simulate_keystrokes("tab");
            visual.run_until_parked();
        }
        visual.update(|window, cx| {
            crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                button_snapshot(window, "settings-your-languages-move-yue-Hant")
                    .and_then(|n| n.focused()),
                Some(true),
                "tab navigation should reach Move yue-Hant earlier"
            );
        });
        let press_enter = |visual: &mut gpui::VisualTestContext| {
            let keystroke = gpui::Keystroke::parse("enter").unwrap();
            visual.simulate_event(gpui::KeyDownEvent {
                keystroke: keystroke.clone(),
                is_held: false,
                prefer_character_input: false,
            });
            visual.simulate_event(gpui::KeyUpEvent { keystroke });
            visual.run_until_parked();
        };
        press_enter(visual);
        assert_eq!(
            Config::load(&data_dir)
                .unwrap()
                .effective_preferred_languages(),
            vec!["fr", "yue-Hant", "pt-BR"]
        );
        visual.update(|window, cx| {
            crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                button_snapshot(window, "settings-your-languages-move-yue-Hant")
                    .and_then(|n| n.focused()),
                Some(true),
                "keyboard focus must follow yue-Hant after first Move earlier"
            );
        });
        press_enter(visual);
        assert_eq!(
            Config::load(&data_dir)
                .unwrap()
                .effective_preferred_languages(),
            vec!["yue-Hant", "fr", "pt-BR"]
        );
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                button_snapshot(window, "settings-your-languages-move-yue-Hant")
                    .and_then(|n| n.focused()),
                Some(true),
                "keyboard focus stays on the first Move earlier button with its disabled reason"
            );
            assert_eq!(
                button_snapshot(window, "settings-your-languages-move-yue-Hant")
                    .and_then(|n| n.disabled()),
                Some(true)
            );
            assert_eq!(
                tree.nodes[tree.find("settings-your-languages-move-yue-Hant")].description,
                "Already first."
            );
        });

        // Removing chips via keyboard preserves focus on the neighbor chip and then moves to Add.
        for _ in 0..32 {
            let focused = visual.update(|window, cx| {
                crate::ui::a11y_tree::draw_and_read(window, cx);
                button_snapshot(window, "settings-your-languages-remove-fr")
                    .and_then(|n| n.focused())
                    == Some(true)
            });
            if focused {
                break;
            }
            visual.simulate_keystrokes("tab");
            visual.run_until_parked();
        }
        visual.update(|window, cx| {
            crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                button_snapshot(window, "settings-your-languages-remove-fr")
                    .and_then(|n| n.focused()),
                Some(true),
                "tab navigation should reach Remove French"
            );
        });
        press_enter(visual);
        assert_eq!(
            Config::load(&data_dir)
                .unwrap()
                .effective_preferred_languages(),
            vec!["yue-Hant", "pt-BR"]
        );
        visual.update(|window, cx| {
            crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                button_snapshot(window, "settings-your-languages-remove-pt-BR")
                    .and_then(|n| n.focused()),
                Some(true),
                "keyboard focus must transfer to the neighbor Remove button after removing fr"
            );
        });
        press_enter(visual);
        assert_eq!(
            Config::load(&data_dir)
                .unwrap()
                .effective_preferred_languages(),
            vec!["yue-Hant"]
        );
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("settings-your-languages-chip-yue-Hant")),
                ("Label", "yue-Hant")
            );
            assert_eq!(
                button_snapshot(window, "settings-your-languages-remove-yue-Hant")
                    .and_then(|n| n.disabled()),
                Some(true)
            );
            let add_combo = gpui::base::test_support::snapshots(window)
                .into_iter()
                .find(|node| {
                    node.role() == Some(Role::ComboBox)
                        && node
                            .path()
                            .last()
                            .is_some_and(|part| part.to_string() == "settings-your-languages-add")
                })
                .expect("settings-your-languages-add ComboBox");
            assert_eq!(
                add_combo.focused(),
                Some(true),
                "keyboard focus must land on the Add language picker when one language remains"
            );
        });
    }

    #[gpui::test]
    fn your_languages_reconciles_a_stale_removal_and_can_retry_a_failed_add(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let mut initial = Config::default();
        initial.set_preferred_languages(["en", "fr"]).unwrap();
        let (state, view, visual) = settings_root_window_with(
            cx,
            dir.path(),
            initial,
            agent_ready_cli(Arc::new(AtomicBool::new(true))),
        );
        let data = state.read_with(visual, |s, _| s.paths().data_dir.clone());
        visual.simulate_resize(gpui::size(px(1280.), px(1400.)));
        visual.update(|window, cx| {
            view.update(cx, |v, cx| v.set_page(SettingsPage::General, window, cx))
        });
        visual.run_until_parked();
        Config::update(&data, |c| c.set_preferred_languages(["fr"])).unwrap();
        view.update(visual, |v, cx| {
            v.apply_preferred_language_action(PreferredLanguageAction::Remove("fr".into()), cx)
        });
        visual.run_until_parked();
        assert_eq!(
            state.read_with(visual, |s, _| s.config().effective_preferred_languages()),
            ["fr"]
        );
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(
                tree.nodes[tree.find("status-preferred-languages")]
                    .name
                    .contains("Keep at least one language.")
            );
        });

        let path = Config::path(&data);
        let saved = std::fs::read(&path).unwrap();
        std::fs::write(&path, "[invalid").unwrap();
        view.update(visual, |v, cx| {
            v.apply_preferred_language_action(PreferredLanguageAction::Add("yue-Hant".into()), cx)
        });
        visual.run_until_parked();
        std::fs::write(&path, saved).unwrap();
        let retry = visual.update(|window, cx| {
            crate::ui::a11y_tree::draw_and_read(window, cx);
            gpui::base::test_support::snapshots(window)
                .into_iter()
                .find(|node| {
                    node.path()
                        .last()
                        .is_some_and(|id| id.to_string() == "settings-your-languages-retry")
                })
                .expect("retry for failed language")
                .bounds()
                .center()
        });
        visual.simulate_click(retry, Default::default());
        visual.run_until_parked();
        assert_eq!(
            Config::load(&data).unwrap().effective_preferred_languages(),
            ["fr", "yue-Hant"]
        );
    }

    #[gpui::test]
    fn your_languages_fits_across_locales_themes_text_sizes_and_widths(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let stopped = Arc::new(AtomicBool::new(true));
        let mut initial = Config::default();
        initial
            .set_preferred_languages([
                "pt-BR",
                "fr-CA",
                "yue-Hant",
                "en-abcdefgh-abcdefgh-abcdefgh-abcdefgh-abcdefgh-abcdef",
            ])
            .unwrap();
        let (state, view, visual) =
            settings_root_window_with(cx, dir.path(), initial, agent_ready_cli(stopped));
        visual.update(|window, cx| {
            crate::ui::follow_reading_size(&state, cx);
            view.update(cx, |view, cx| {
                view.set_page(SettingsPage::General, window, cx);
            });
        });

        for (locale, expected_title, expected_add) in [
            (Locale::EnUs, "Your languages", "Add a language…"),
            (Locale::FrFr, "Vos langues", "Ajouter une langue…"),
        ] {
            for theme in [ThemeChoice::Light, ThemeChoice::Dark] {
                for size in [ReadingSize::Standard, ReadingSize::Largest] {
                    for width in [px(880.), px(1280.)] {
                        visual.simulate_resize(gpui::size(width, px(900.)));
                        visual.update(|window, cx| {
                            state.update(cx, |state, cx| {
                                let mut config = state.config().clone();
                                config.app.language = AppLanguage::Fixed(locale);
                                config.appearance.theme = theme;
                                config.appearance.reading_size = size;
                                state.set_config(config, cx);
                            });
                            crate::ui::apply_reading_size(size, cx);
                            crate::ui::theme::apply_theme_choice(theme, cx);
                            window.set_rem_size(cx.theme().font_size);
                        });
                        visual.run_until_parked();
                        visual.update(|window, cx| {
                            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                            assert_eq!(
                                tree.read(tree.find("settings-your-languages")),
                                ("Label", expected_title)
                            );
                            let add_combo = gpui::base::test_support::snapshots(window)
                                .into_iter()
                                .find(|node| {
                                    node.role() == Some(Role::ComboBox)
                                        && node.value() == Some(expected_add)
                                });
                            assert!(
                                add_combo.is_some(),
                                "{locale:?}/{theme:?}/{size:?}/{width:?}: missing {expected_add:?}"
                            );
                        });
                        let content = visual.debug_bounds("settings-page-content").unwrap();
                        let chips = visual
                            .debug_bounds("settings-your-languages-chips")
                            .unwrap();
                        assert!(
                            chips.left() >= content.left()
                                && chips.right() <= content.right()
                                && chips.size.width > px(0.)
                                && chips.size.height > px(0.),
                            "{locale:?}/{theme:?}/{size:?}/{width:?}: chips {chips:?} overflow {content:?}"
                        );
                        for (idx, selector) in [
                            "settings-your-languages-chip-box-0",
                            "settings-your-languages-chip-box-1",
                            "settings-your-languages-chip-box-2",
                            "settings-your-languages-chip-box-3",
                        ]
                        .into_iter()
                        .enumerate()
                        {
                            let chip = visual.debug_bounds(selector).unwrap();
                            assert!(
                                chip.left() >= content.left()
                                    && chip.right() <= content.right()
                                    && chip.size.width > px(0.)
                                    && chip.size.height > px(0.),
                                "{locale:?}/{theme:?}/{size:?}/{width:?}: chip {idx} {chip:?} overflow {content:?}"
                            );
                        }
                        let add_wrap = visual
                            .debug_bounds("settings-your-languages-add-wrap")
                            .unwrap();
                        assert!(
                            add_wrap.left() >= content.left()
                                && add_wrap.right() <= content.right()
                                && add_wrap.size.width > px(0.)
                                && add_wrap.size.height > px(0.),
                            "{locale:?}/{theme:?}/{size:?}/{width:?}: add picker {add_wrap:?} overflow {content:?}"
                        );
                    }
                }
            }
        }
    }
}
