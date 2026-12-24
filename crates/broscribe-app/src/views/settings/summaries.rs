//! Summaries & AI pane sections rendered under the AI provider settings.

use broscribe_core::config::{AutoEnrich, INSTRUCTIONS_MAX_CHARS};
use gpui::component::button::ButtonVariants as _;
use gpui::component::{Disableable as _, Sizable as _};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    Context, Div, InteractiveElement as _, IntoElement, ParentElement as _, Styled as _, div,
};

use crate::i18n::{self, Key, Locale};
use crate::ui::format::integer_in;
use crate::ui::kit::{self, StatusKind, Switch, Textarea};

use super::maintenance::{Operation, Request};
use super::render::{
    settings_card, settings_card_row, settings_group, settings_section, switch_setting,
};
use super::{SettingsView, heading, muted, row};

impl SettingsView {
    pub(super) fn append_summaries_and_ai_pane(
        &self,
        content: kit::ScrollArea,
        cx: &mut Context<Self>,
    ) -> kit::ScrollArea {
        content
            .child(
                kit::stack()
                    .items_stretch()
                    .id("summary-settings-providers")
                    .track_focus(&self.summary_section_focus[0])
                    .child(self.providers.clone()),
            )
            .child(
                kit::stack()
                    .items_stretch()
                    .id("summary-settings-automatic")
                    .track_focus(&self.summary_section_focus[1])
                    .child(self.render_summaries_section(cx)),
            )
            .child(
                kit::stack()
                    .items_stretch()
                    .id("summary-settings-bulk")
                    .track_focus(&self.summary_section_focus[3])
                    .child(self.render_bulk_summary(cx)),
            )
    }

    pub(super) fn render_summaries_section(&self, cx: &mut Context<Self>) -> Div {
        let locale = i18n::locale(cx);
        let card = settings_card(cx)
            .child(settings_card_row(false, cx).child(self.render_auto_enrich_row(locale, cx)))
            .child(settings_card_row(true, cx).child(self.render_auto_recorded_row(locale, cx)))
            .child(settings_card_row(true, cx).child(self.render_summary_instructions(locale, cx)));
        settings_section(
            "settings-summaries",
            i18n::t_in(locale, Key::SettingsSummariesSectionHeading),
            None,
            card,
            cx,
        )
    }

    fn render_auto_enrich_row(&self, locale: Locale, cx: &mut Context<Self>) -> Div {
        let config = self.state.read(cx).config();
        let destinations = self.state.read(cx).summary_receiver_names(locale);
        let enabled = config.auto_enrich == AutoEnrich::New;
        let control = Switch::new("settings-auto-enrich")
            .when(self.use_vertical_fields(cx), |switch| switch.large())
            .checked(enabled)
            .disabled(self.saving.contains("summary-mode"))
            .on_change(cx.listener(|this, checked, _, cx| {
                this.set_auto_enrich(
                    if *checked {
                        AutoEnrich::New
                    } else {
                        AutoEnrich::Off
                    },
                    cx,
                );
            }));
        kit::stack()
            .items_stretch()
            .w_full()
            .gap(kit::SPACE_2)
            .child(switch_setting(
                "settings-auto-enrich-title",
                "settings-auto-enrich-state",
                i18n::t_in(locale, Key::SettingsSummariesAutoTitle),
                (
                    "settings-auto-enrich-note",
                    i18n::fmt_in(
                        locale,
                        Key::SettingsSummariesAutoNote,
                        &[("destinations", &destinations)],
                    ),
                ),
                enabled,
                control,
                cx,
            ))
            .children(self.setting_notice("summary-mode", cx))
    }

    fn render_auto_recorded_row(&self, locale: Locale, cx: &mut Context<Self>) -> Div {
        let config = self.state.read(cx).config();
        let state = self.state.read(cx);
        let destinations = state.summary_receiver_names(locale);
        let enabled = state.summarizes_recorded_meetings();
        let consented = (config.providers.values()).any(|p| p.is_consented());
        let receivers = state.known_summary_receivers();
        // What the user agrees to is what is on screen. Nobody named there is
        // no confirmation: that press is refused and reads the names again.
        let shown = match receivers {
            Some(Ok(Some(receivers))) => receivers.confirmation.clone(),
            _ => String::new(),
        };
        let unnamed = match receivers {
            None => Some(kit::status_line(
                "summary-provider-unread",
                StatusKind::Pending,
                i18n::t_in(locale, Key::SettingsSummariesRecordedChecking),
                cx,
            )),
            Some(Err(_)) => Some(kit::status_line(
                "summary-provider-unread",
                StatusKind::Failed,
                i18n::t_in(locale, Key::SettingsSummariesRecordedUnknown),
                cx,
            )),
            Some(Ok(None)) => Some(kit::status_line(
                "summary-no-provider",
                StatusKind::Attention,
                i18n::t_in(locale, Key::SettingsSummariesAutoNeedsProvider),
                cx,
            )),
            Some(Ok(Some(_))) => None,
        };
        let control = Switch::new("settings-auto-recorded")
            .when(self.use_vertical_fields(cx), |switch| switch.large())
            .checked(enabled)
            .disabled(self.saving.contains("summary-recorded") || !(enabled || consented))
            .on_change(cx.listener(move |this, checked, _, cx| {
                this.set_auto_enrich_recorded(*checked, &shown, cx);
            }));
        kit::stack()
            .items_stretch()
            .w_full()
            .gap(kit::SPACE_2)
            .child(switch_setting(
                "settings-auto-recorded-title",
                "settings-auto-recorded-state",
                i18n::t_in(locale, Key::SettingsSummariesRecordedTitle),
                (
                    "settings-auto-recorded-note",
                    i18n::fmt_in(
                        locale,
                        Key::SettingsSummariesRecordedNote,
                        &[("destinations", &destinations)],
                    ),
                ),
                enabled,
                control,
                cx,
            ))
            .children(self.setting_notice("summary-recorded", cx))
            .children(unnamed)
    }

    pub(super) fn render_summary_instructions(
        &self,
        locale: Locale,
        cx: &mut Context<Self>,
    ) -> Div {
        let length = self.summary_instructions.read(cx).value().chars().count();
        let dirty = self.instructions_dirty(cx);
        let invalid = length > INSTRUCTIONS_MAX_CHARS;
        let count_text = i18n::fmt_in(
            locale,
            Key::SettingsSummariesInstructionsCount,
            &[
                ("count", &integer_in(locale, length)),
                ("limit", &integer_in(locale, INSTRUCTIONS_MAX_CHARS)),
            ],
        );
        kit::stack()
            .items_stretch()
            .w_full()
            .gap(kit::SPACE_2)
            .child(kit::field(
                "settings-summary-instructions-title",
                i18n::t_in(locale, Key::SettingsSummariesInstructionsLabel),
                Some((
                    "settings-summary-instructions-note".into(),
                    i18n::t_in(locale, Key::SettingsSummariesInstructionsNote).into(),
                )),
                |label| {
                    Textarea::new(&self.summary_instructions)
                        .h(gpui::rems(6.))
                        .aria_label(label)
                        .disabled(self.instructions_saving)
                },
                cx,
            ))
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_wrap()
                    .justify_between()
                    .items_center()
                    .gap(kit::SPACE_2)
                    .child(
                        row()
                            .child(
                                super::Button::new("summary-instructions-save")
                                    .label(i18n::t_in(
                                        locale,
                                        Key::SettingsSummariesInstructionsSave,
                                    ))
                                    .outline()
                                    .disabled(self.instructions_saving || !dirty || invalid)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.save_summary_instructions(cx)
                                    })),
                            )
                            .when(dirty, |row| {
                                row.child(
                                    super::Button::new("summary-instructions-revert")
                                        .label(i18n::t_in(
                                            locale,
                                            Key::SettingsSummariesInstructionsRevert,
                                        ))
                                        .ghost()
                                        .disabled(self.instructions_saving)
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.revert_instructions(window, cx)
                                        })),
                                )
                                .child(muted(
                                    "summary-instructions-unsaved",
                                    i18n::t_in(locale, Key::SettingsSummariesInstructionsUnsaved),
                                    cx,
                                ))
                            }),
                    )
                    .child(if invalid {
                        kit::status_line(
                            "summary-instructions-count",
                            StatusKind::Failed,
                            count_text,
                            cx,
                        )
                    } else {
                        muted("summary-instructions-count", count_text, cx)
                    }),
            )
            .when_some(self.instructions_notice.as_ref(), |el, outcome| {
                let (kind, text) = match outcome {
                    Ok(key) => (StatusKind::Done, i18n::t_in(locale, *key).to_owned()),
                    Err(error) => (
                        StatusKind::Failed,
                        crate::jobs::failure_text(
                            i18n::t_in(locale, Key::SettingsSummariesInstructionsSaveFailed),
                            &error.user_text_in(locale),
                            i18n::t_in(locale, Key::SettingsSummariesInstructionsTextKept),
                        ),
                    ),
                };
                el.child(kit::status_line(
                    "settings-summary-instructions-notice",
                    kind,
                    text,
                    cx,
                ))
            })
    }

    pub(super) fn render_bulk_summary(&self, cx: &Context<Self>) -> impl IntoElement {
        let locale = i18n::locale(cx);
        let operation = Operation::Summarise;
        let config = self.state.read(cx).config();
        let busy = self.maintenance.is_busy(operation, cx);
        let disabled = if busy {
            Some(i18n::t_in(locale, Key::SettingsSummariesBulkBusy))
        } else if !self.providers.read(cx).has_active_summary_provider(config) {
            Some(i18n::t_in(locale, Key::SettingsSummariesBulkNoProvider))
        } else {
            None
        };
        let include_outdated = self.maintenance.include_outdated_summaries;
        settings_group(cx).child(
            kit::stack()
                .w_full()
                .child(heading(
                    format!("{}-heading", operation.id()),
                    i18n::t_in(locale, Key::SettingsSummariesBulkHeading),
                ))
                .child(muted(
                    format!("{}-help", operation.id()),
                    i18n::t_in(locale, Key::SettingsSummariesBulkHelp),
                    cx,
                ))
                .child(kit::focus_target(
                    kit::Checkbox::new("settings-batch-summary-include-outdated")
                        .debug_selector(|| "settings-batch-summary-include-outdated".into())
                        .label(i18n::t_in(
                            locale,
                            Key::SettingsSummariesBulkIncludeOutdated,
                        ))
                        .checked(include_outdated)
                        .disabled(busy)
                        .on_change(cx.listener(|this, checked: &bool, _, cx| {
                            this.maintenance.include_outdated_summaries = *checked;
                            this.maintenance.feedback.remove(&Operation::Summarise);
                            cx.notify();
                        })),
                ))
                .child(kit::focus_target(
                    self.maintenance_button(
                        operation,
                        i18n::t_in(locale, Key::SettingsSummariesBulkButton),
                        kit::ActionVariant::Primary,
                        disabled,
                        cx,
                        |this, window, cx| {
                            let include_outdated = this.maintenance.include_outdated_summaries;
                            this.request_maintenance(
                                Request::Summarise { include_outdated },
                                window,
                                cx,
                            )
                        },
                    )
                    .self_start(),
                ))
                .child(self.maintenance_feedback(operation, cx)),
        )
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::Arc;

    use broscribe_core::Library;
    use broscribe_core::config::{Config, ProviderConfig};
    use broscribe_platform::fakes::{FakeMicCapture, FakePaths, FakeSystemInfo};
    use broscribe_platform::resolve_paths;
    use gpui::{AppContext as _, Entity, TestAppContext};

    use super::super::SettingsView;
    use super::super::tests::{TestCli, settings_root_window_with, synthetic_cli};
    use crate::i18n::{self, Key, Locale};
    use crate::state::{AppState, SettingsPage};
    use crate::views::setup::SetupDeps;

    #[gpui::test]
    fn summaries_pane_and_exit_draft_render_in_pt_br_and_fr_fr(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (_state, view, visual) =
            settings_root_window_with(cx, dir.path(), Config::default(), synthetic_cli(dir.path()));
        visual.update(|window, cx| {
            view.update(cx, |this, cx| {
                this.set_page(SettingsPage::SummariesAndAi, window, cx);
            });
        });
        crate::ui::kit::resize(visual, 880., 720.);
        crate::ui::kit::use_text_size(visual, broscribe_core::config::ReadingSize::Largest);
        for locale in [Locale::PtBr, Locale::FrFr, Locale::EnUs] {
            visual.update(|window, cx| {
                i18n::apply_locale(locale, cx);
                window.refresh();
            });
            visual.run_until_parked();
            visual.update(|window, cx| {
                let expected_placeholder =
                    i18n::t_in(locale, Key::SettingsSummariesInstructionsPlaceholder);
                window.draw(cx).clear(cx);
                super::super::tests::assert_hint_fits(window, expected_placeholder);
            });
        }
        visual.update(|window, cx| {
            view.update(cx, |this, cx| {
                this.summary_instructions
                    .update(cx, |input, cx| input.set_value("Éco", window, cx));
            });
        });
        visual.run_until_parked();

        visual.update(|_, cx| {
            view.update(cx, |this, _| {
                this.instructions_notice = Some(Err(crate::jobs::CliError::new(
                    "spawn",
                    "/synthetic/private",
                )));
            })
        });

        for (locale, expected_count, expected_bulk, expected_dialog) in [
            (
                Locale::PtBr,
                "3 / 4.000",
                "Pré-visualizar resumos",
                "Salvar as instruções de resumo?",
            ),
            (
                Locale::FrFr,
                "3 / 4\u{00a0}000",
                "Prévisualiser les résumés",
                "Enregistrer les instructions de résumé\u{00a0}?",
            ),
        ] {
            visual.update(|window, cx| {
                i18n::apply_locale(locale, cx);
                window.refresh();
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                assert_eq!(
                    tree.read(tree.find("summary-instructions-count")).1,
                    expected_count
                );
                assert_eq!(
                    tree.read(tree.find("settings-summaries")).1,
                    i18n::t_in(locale, Key::SettingsSummariesSectionHeading)
                );
                assert!(
                    tree.nodes
                        .iter()
                        .any(|n| n.role == "Button" && n.name == expected_bulk),
                    "expected localized bulk button {expected_bulk:?}"
                );
                let notice = tree
                    .read(tree.find("settings-summary-instructions-notice"))
                    .1;
                assert!(notice.starts_with(i18n::t_in(
                    locale,
                    Key::SettingsSummariesInstructionsSaveFailed
                )));
                assert!(notice.contains(i18n::t_in(locale, Key::FeedbackCauseToolFailed)));
                assert!(!notice.contains("/synthetic"));
                view.update(cx, |this, cx| {
                    assert!(!this.should_close(
                        window,
                        cx,
                        crate::ui::windows::close_window_checked
                    ));
                });
                let dialog_tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                assert_eq!(
                    dialog_tree.read(dialog_tree.find("summary-instructions-save-title")),
                    ("Heading", expected_dialog)
                );
                i18n::apply_locale(Locale::EnUs, cx);
                window.refresh();
                let dialog_tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                assert_eq!(
                    dialog_tree
                        .read(dialog_tree.find("summary-instructions-save-title"))
                        .1,
                    i18n::t_in(Locale::EnUs, Key::SettingsSummariesDraftDialogTitle)
                );
                assert_eq!(
                    view.read(cx).summary_instructions.read(cx).value().as_ref(),
                    "Éco"
                );
            });
            visual.simulate_keystrokes("escape");
            visual.run_until_parked();
        }
        visual.update(|_, cx| i18n::apply_locale(Locale::EnUs, cx));
    }

    #[gpui::test]
    fn no_provider_warning_waits_for_loaded_providers_and_clears_when_consented(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.providers.insert(
            "claude-cli".into(),
            ProviderConfig {
                enabled: true,
                consented_at: Some("2026-11-14T00:00:00+00:00".parse().unwrap()),
                ..Default::default()
            },
        );
        let paths = resolve_paths(&FakePaths::new(dir.path())).unwrap();
        std::fs::create_dir_all(&paths.data_dir).unwrap();
        config.save(&paths.data_dir).unwrap();
        // The command line reads the settings file; this one follows the test.
        let excluded = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let nobody = excluded.clone();
        let cli = TestCli::fake(move |req, _| {
            let words = req.words();
            let second = words.get(1).map(|w| w.as_ref()).unwrap_or("");
            if second == "automatic-summaries" && !nobody.load(std::sync::atomic::Ordering::SeqCst)
            {
                return crate::test_support::cli_result_json(serde_json::json!({
                    "providers": ["Claude"],
                    "provider_confirmation": "synthetic-grant",
                    "recorded_recipients": "synthetic-recipients"
                }));
            }
            if second == "list" {
                return crate::test_support::cli_result_json(serde_json::json!({
                    "providers": [{
                        "id": "claude-cli",
                        "name": "Claude",
                        "runtime": "agent-cli",
                        "purpose": "llm",
                        "enabled": true,
                        "consented": true,
                        "detection": {"status": "ready"}
                    }]
                }));
            }
            if second == "models" {
                return crate::test_support::cli_result_json(serde_json::json!({
                    "source": "none",
                    "models": []
                }));
            }
            crate::test_support::cli_result_json(serde_json::json!({}))
        });
        let library = Library::open(dir.path().join("lib")).unwrap();
        let state = cx.new(|cx| AppState::new(cli.into_init(paths, config, library), cx));
        let deps = SetupDeps {
            mic: Arc::new(FakeMicCapture::new(16_000)),
            system: Arc::new(FakeSystemInfo::default()),
        };
        cx.update(crate::ui::theme::init);
        let view_slot: Rc<RefCell<Option<Entity<SettingsView>>>> = Rc::default();
        let slot = view_slot.clone();
        let view_state = state.clone();
        let (_, visual) = cx.add_window_view(move |window, cx| {
            let view = cx.new(|cx| {
                SettingsView::open_for_test(view_state, deps, SettingsPage::General, window, cx)
            });
            *slot.borrow_mut() = Some(view.clone());
            gpui::component::Root::new(view, window, cx)
        });
        let view = view_slot.borrow().clone().unwrap();

        // Draw BEFORE `run_until_parked()` finishes `providers list`: no false warning flash.
        visual.update(|window, cx| {
            view.update(cx, |this, cx| {
                this.set_page(SettingsPage::SummariesAndAi, window, cx);
            });
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(
                tree.all("summary-no-provider").is_empty(),
                "must not flash no-provider warning while providers are still loading"
            );
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(
                tree.all("summary-no-provider").is_empty(),
                "no warning when a consented LLM provider exists"
            );
        });

        // Excluding the consented provider via profile.llm shows summary-no-provider and disables Bulk summary.
        excluded.store(true, std::sync::atomic::Ordering::SeqCst);
        visual.update(|_, cx| {
            state.update(cx, |s, cx| {
                let mut cfg = s.config().clone();
                cfg.profile.llm = vec!["other-disabled".into()];
                s.set_config(cfg, cx);
            });
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            tree.find("summary-no-provider");
            let bulk = gpui::base::test_support::snapshots(window)
                .into_iter()
                .find(|n| {
                    n.path()
                        .last()
                        .is_some_and(|p| p.to_string() == "settings-batch-summary")
                })
                .expect("bulk summary button snapshot");
            assert_eq!(bulk.disabled(), Some(true));
        });
    }

    #[gpui::test]
    fn cold_general_page_skips_model_discovery_until_summaries_opened(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.providers.insert(
            "cli-a".into(),
            ProviderConfig {
                enabled: true,
                consented_at: Some("2026-11-14T00:00:00+00:00".parse().unwrap()),
                ..Default::default()
            },
        );
        let paths = resolve_paths(&FakePaths::new(dir.path())).unwrap();
        std::fs::create_dir_all(&paths.data_dir).unwrap();
        config.save(&paths.data_dir).unwrap();
        let log = dir.path().join("args.log");
        let cli = TestCli::fake({
            let log = log.clone();
            move |req, _| {
                crate::test_support::append_log_line(&log, &req.full_joined());
                let words = req.words();
                let second = words.get(1).map(|w| w.as_ref()).unwrap_or("");
                if second == "list" {
                    return crate::test_support::cli_result_json(serde_json::json!({
                        "providers": [{
                            "id": "cli-a",
                            "name": "CLI Alpha",
                            "runtime": "agent-cli",
                            "purpose": "llm",
                            "enabled": true,
                            "consented": true,
                            "detection": {"status": "ready"}
                        }]
                    }));
                }
                if second == "models" {
                    return crate::test_support::cli_result_json(serde_json::json!({
                        "source": "cli",
                        "models": [{"id": "alpha"}]
                    }));
                }
                crate::test_support::cli_result_json(serde_json::json!({}))
            }
        });
        let library = Library::open(dir.path().join("lib")).unwrap();
        let state = cx.new(|cx| AppState::new(cli.into_init(paths, config, library), cx));
        let deps = SetupDeps {
            mic: Arc::new(FakeMicCapture::new(16_000)),
            system: Arc::new(FakeSystemInfo::default()),
        };
        cx.update(crate::ui::theme::init);
        let view_slot: Rc<RefCell<Option<Entity<SettingsView>>>> = Rc::default();
        let slot = view_slot.clone();
        let (_, visual) = cx.add_window_view(move |window, cx| {
            let view = cx.new(|cx| {
                SettingsView::open_for_test(state, deps, SettingsPage::General, window, cx)
            });
            *slot.borrow_mut() = Some(view.clone());
            gpui::component::Root::new(view, window, cx)
        });
        let view = view_slot.borrow().clone().unwrap();

        visual.update(|window, cx| {
            view.update(cx, |this, cx| {
                this.set_page(SettingsPage::General, window, cx);
            });
        });
        visual.run_until_parked();
        let before = std::fs::read_to_string(&log).unwrap_or_default();
        assert!(
            !before.contains("providers"),
            "cold General entry must not list providers or models: {before}"
        );

        visual.update(|window, cx| {
            view.update(cx, |this, cx| {
                this.set_page(SettingsPage::SummariesAndAi, window, cx);
            });
        });
        visual.run_until_parked();
        let after = std::fs::read_to_string(&log).unwrap_or_default();
        assert!(
            after.contains("providers models cli-a"),
            "opening Summaries and AI should load models for the active default provider: {after}"
        );
    }
}
