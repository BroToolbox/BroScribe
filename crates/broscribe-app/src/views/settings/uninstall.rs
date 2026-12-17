//! The Settings confirmation uses the same plan and execution as the CLI.

use super::*;
use crate::i18n::{self, Key};
use crate::ui::kit::Checkbox;
use crate::ui::kit::DialogBody as _;
use gpui::component::WindowExt as _;
use serde::Deserialize;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Selection {
    data: bool,
    library: bool,
}

impl Selection {
    fn command(self, apply: bool) -> Vec<OsString> {
        let mut args = super::args(["uninstall", if apply { "--yes" } else { "--dry-run" }]);
        if !apply {
            args.push("--from-settings".into());
        }
        if self.data {
            args.push("--remove-data".into());
        }
        if self.library {
            args.push("--remove-library".into());
        }
        args
    }
}

#[derive(Clone, Deserialize)]
struct Report {
    ready: bool,
    confirmation: Option<String>,
    steps: Vec<Step>,
    manual_steps: Vec<String>,
}

impl Report {
    fn requires_quit(&self) -> bool {
        self.steps
            .iter()
            .any(|step| matches!(step.status.as_str(), "done" | "pending"))
    }
}

#[derive(Clone, Deserialize)]
struct Step {
    action: String,
    path: Option<String>,
    status: String,
    detail: Option<String>,
}

impl Step {
    fn text(&self) -> String {
        let path = self
            .path
            .as_deref()
            .map_or_else(String::new, |path| format!(" ({path})"));
        let action = match self.status.as_str() {
            "done" => format!("Done. {}", self.action),
            "failed" => format!("Failed. {}", self.action),
            "pending" => format!("Pending. {}", self.action),
            "partial" => format!("Partially completed. {}", self.action),
            "warning" => format!("Warning. {}", self.action),
            "skipped" => format!("Skip {}", self.action.to_lowercase()),
            _ => self.action.clone(),
        };
        let detail = self
            .detail
            .as_deref()
            .map_or_else(String::new, |detail| format!(" · {detail}"));
        format!("{action}{path}{detail}")
    }
}

#[derive(Default)]
pub(super) struct RemovalDialog {
    selection: Selection,
    revision: u64,
    phase: Phase,
}

#[derive(Clone, Default)]
enum Phase {
    #[default]
    Loading,
    Preview(Report),
    Applying,
    Result(Report),
    Failed(String),
}

impl RemovalDialog {
    pub(super) fn applying(&self) -> bool {
        matches!(self.phase, Phase::Applying)
    }
}

impl SettingsView {
    pub(super) fn uninstall_button(&self, cx: &mut Context<Self>) -> Button {
        Button::new("settings-uninstall")
            .label("Uninstall BroScribe…")
            .danger()
            .outline()
            .self_start()
            .track_focus(&self.uninstall_focus)
            .on_click(cx.listener(|this, _, window, cx| this.open_uninstall(window, cx)))
    }

    pub(super) fn open_uninstall(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if window.has_active_dialog(cx) {
            return;
        }
        self.uninstall.selection = Selection::default();
        self.load_uninstall(false, window, cx);
        let owner = cx.weak_entity();
        let cancel = cx.focus_handle();
        let first = Cell::new(true);
        let focus_result = Cell::new(true);
        window.open_alert_dialog(cx, move |dialog, window, cx| {
            if first.replace(false) { cancel.focus(window, cx); }
            let Some(entity) = owner.upgrade() else { return dialog; };
            let state = &entity.read(cx).uninstall;
            let selection = state.selection;
            let phase = state.phase.clone();
            let applying = matches!(phase, Phase::Applying);
            let preview = matches!(phase, Phase::Loading | Phase::Preview(_));
            let ready = matches!(&phase, Phase::Preview(report) if report.ready && report.confirmation.is_some());
            let finished = matches!(phase, Phase::Result(_));
            // A failed check or removal asks nothing: only Close is left
            // (round 15: it still asked "Uninstall BroScribe?").
            let failed = matches!(phase, Phase::Failed(_));
            let quit = matches!(&phase, Phase::Result(report) if report.requires_quit());
            let mut body = div().flex().flex_col().gap_2();
            match &phase {
                Phase::Loading => body = body.child(text_line("uninstall-checking", Role::Status, "Checking what BroScribe can remove…")),
                Phase::Applying => body = body.child(text_line("uninstall-applying", Role::Status, "Uninstalling BroScribe…")),
                Phase::Failed(message) => body = body.child(text_line("uninstall-failed", Role::Alert, message.clone())),
                Phase::Preview(report) | Phase::Result(report) => {
                    let mut steps = kit::scroll_y("uninstall-steps").text_region("Uninstall steps").max_h(gpui::rems(13.75))
                        .flex().flex_col().gap_2();
                    for (i, step) in report.steps.iter().enumerate() {
                        steps = steps.child(text_line(("uninstall-step", i), Role::Label, step.text()));
                    }
                    body = body.child(steps);
                    for (i, line) in report.manual_steps.iter().enumerate() {
                        body = body.child(text_line(("uninstall-manual", i), Role::Label, line.clone()));
                    }
                }
            }
            if preview {
                for (id, label, checked, data) in [
                    ("uninstall-data", "Delete BroScribe-created data and settings", selection.data, true),
                    ("uninstall-library", "Delete the meeting library", selection.library, false),
                ] {
                    let owner = owner.clone();
                    body = body.child(Checkbox::new(id).label(label).checked(checked).on_change(move |_, window, cx| {
                        let _ = owner.update(cx, |this, cx| {
                            if data { this.uninstall.selection.data = !this.uninstall.selection.data; }
                            else { this.uninstall.selection.library = !this.uninstall.selection.library; }
                            this.load_uninstall(false, window, cx);
                        });
                    }));
                }
            }
            let drafts = super::exit_drafts_pending(cx);
            if drafts && (preview || quit) {
                body = body.child(text_line("uninstall-drafts", Role::Alert, i18n::t(Key::FeedbackSettingsExitDrafts, cx)));
            }
            let parent_focus = entity.read(cx).uninstall_focus.clone();
            let dismiss = Button::new("uninstall-dismiss")
                .label(i18n::t(if quit {
                    Key::CommonQuitBroscribe
                } else if preview {
                    Key::CommonCancel
                } else {
                    Key::CommonClose
                }, cx))
                .outline()
                .disabled(applying)
                .track_focus(&cancel)
                .on_click(move |_, window, cx| {
                    if quit {
                        if super::exit_drafts_pending(cx) { window.refresh(); }
                        else { cx.quit(); }
                    } else { window.close_dialog(cx); parent_focus.focus(window, cx); }
                });
            let mut footer = div().flex().justify_end().gap(kit::CONTROL_GAP);
            if preview {
                let owner = owner.clone();
                footer = footer.child(kit::confirm_actions(
                    dismiss,
                    Button::new("uninstall-confirm").label("Uninstall BroScribe").danger().outline().disabled(!ready)
                        .on_click(move |_, window, cx| {
                            let _ = owner.update(cx, |this, cx| {
                                if matches!(&this.uninstall.phase, Phase::Preview(report) if report.ready) {
                                    this.load_uninstall(true, window, cx);
                                }
                            });
                        }),
                    cx,
                ));
            } else {
                if !applying && focus_result.replace(false) { cancel.focus(window, cx); }
                footer = footer.child(dismiss);
            }
            let owner = owner.clone();
            dialog.title(crate::ui::kit::dialog_heading("uninstall-title", if finished || failed { "BroScribe removal" } else { "Uninstall BroScribe?" }))
                .bg(cx.theme().popover)
                .width(window.rem_size() * 33.)
                .entrance(gpui::component::dialog::DialogEntrance::None)
                .keyboard(!applying && !quit)
                .on_cancel(move |_, _, cx| {
                    owner.upgrade().is_none_or(|view| {
                        let phase = &view.read(cx).uninstall.phase;
                        !matches!(phase, Phase::Applying)
                            && !matches!(phase, Phase::Result(report) if report.requires_quit())
                    })
                })
                .on_ok(|_, _, _| false)
                .scroll_body("uninstall-body", body)
                .footer(footer)
        });
    }

    fn load_uninstall(&mut self, apply: bool, window: &mut Window, cx: &mut Context<Self>) {
        let confirmation = if apply {
            if self.has_unsaved_edits(cx) || super::other_window_drafts(cx) {
                window.refresh();
                return;
            }
            let Phase::Preview(report) = &self.uninstall.phase else {
                return;
            };
            let Some(token) = &report.confirmation else {
                return;
            };
            Some(token.clone())
        } else {
            None
        };
        self.uninstall.revision += 1;
        let revision = self.uninstall.revision;
        self.uninstall.phase = if apply {
            Phase::Applying
        } else {
            Phase::Loading
        };
        let selection = self.uninstall.selection;
        let args = selection.command(apply);
        let suspended = apply && selection.data;
        let flush = if suspended {
            crate::ui_state::suspend_for_uninstall(cx)
        } else {
            Task::ready(())
        };
        cx.notify();
        window.refresh();
        cx.spawn_in(window, async move |this, cx| {
            flush.await;
            let Ok(task) = this.update(cx, |this, cx| {
                let locale = i18n::locale(cx);
                let state = this.state.read(cx);
                if let Some(token) = confirmation {
                    if this.has_unsaved_edits(cx) || super::other_window_drafts(cx) {
                        return Task::ready(Err(
                            i18n::t(Key::FeedbackSettingsExitDrafts, cx).into()
                        ));
                    }
                    let task =
                        state
                            .cli()
                            .uninstall_after_exit(args, token, cx.background_executor());
                    cx.background_executor().spawn(async move {
                        task.await
                            .map(|path| Report {
                                ready: true,
                                confirmation: None,
                                steps: vec![Step {
                                    action: "Remove BroScribe after it quits".into(),
                                    path: Some(path.display().to_string()),
                                    status: "pending".into(),
                                    detail: Some(
                                        "The uninstall report will be written here.".into(),
                                    ),
                                }],
                                manual_steps: Vec::new(),
                            })
                            .map_err(|error| {
                                failure_text(
                                    i18n::t_in(locale, Key::FeedbackSettingsScheduleUninstall),
                                    &core_user_text_in(locale, &error),
                                    i18n::t_in(locale, Key::PeopleStateRetry),
                                )
                            })
                    })
                } else {
                    let task = state.run_cli(args, ChildKind::Command, cx);
                    cx.background_executor().spawn(async move {
                        let value = task.await.map_err(|e| e.user_text_in(locale))?;
                        serde_json::from_value::<Report>(value).map_err(|_| {
                            i18n::t_in(locale, Key::FeedbackSettingsUninstallReport).to_owned()
                        })
                    })
                }
            }) else {
                if suspended {
                    let _ = cx.update(|_, cx| crate::ui_state::resume_after_failed_uninstall(cx));
                }
                return;
            };
            let result = task.await;
            if suspended && result.is_err() {
                let _ = cx.update(|_, cx| crate::ui_state::resume_after_failed_uninstall(cx));
            }
            let _ = this.update_in(cx, |this, window, cx| {
                if this.uninstall.revision != revision {
                    return;
                }
                this.uninstall.phase = match result {
                    Ok(report) if apply => Phase::Result(report),
                    Ok(report) => Phase::Preview(report),
                    Err(message) => Phase::Failed(message),
                };
                cx.notify();
                window.refresh();
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn r21_settings_file_close_is_blocked_while_uninstalling(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (handle, settings) = super::super::tests::open_settings_for_close_tests(dir.path(), cx);
        let mut visual = gpui::VisualTestContext::from_window(handle, cx);
        visual.update(|window, cx| {
            settings.update(cx, |view, cx| {
                view.open_uninstall(window, cx);
                // Stand in for a launched uninstall without running any CLI.
                view.uninstall.revision += 1;
                view.uninstall.phase = Phase::Applying;
                cx.notify();
            });
        });
        cx.update(crate::menu::select_file_close);
        assert!(
            cx.windows().contains(&handle),
            "uninstall must keep Settings open"
        );
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            tree.find("uninstall-applying");
        });
        visual.simulate_keystrokes("secondary-w");
        visual.update(|window, cx| {
            assert!(window.has_active_dialog(cx));
            assert!(settings.read(cx).uninstall.applying());
        });
    }

    #[test]
    fn uninstall_only_requires_quit_when_a_step_ran_or_is_pending() {
        for (status, quit) in [
            ("failed", false),
            ("skipped", false),
            ("done", true),
            ("pending", true),
        ] {
            let report = Report {
                ready: false,
                confirmation: None,
                steps: vec![Step {
                    action: "Synthetic removal step".into(),
                    path: None,
                    status: status.into(),
                    detail: None,
                }],
                manual_steps: Vec::new(),
            };
            assert_eq!(report.requires_quit(), quit);
        }
    }

    #[test]
    fn deleting_data_and_library_are_independent_explicit_choices() {
        let command = Selection::default().command(false);
        assert!(command.contains(&"--dry-run".into()));
        assert!(!command.contains(&"--yes".into()));
        assert!(!command.contains(&"--remove-data".into()));
        assert!(!command.contains(&"--remove-library".into()));
        let command = Selection {
            data: true,
            library: false,
        }
        .command(true);
        assert!(command.contains(&"--yes".into()));
        assert!(command.contains(&"--remove-data".into()));
        assert!(!command.contains(&"--remove-library".into()));
        let command = Selection {
            data: false,
            library: true,
        }
        .command(true);
        assert!(command.contains(&"--remove-library".into()));
        assert!(!command.contains(&"--remove-data".into()));
    }
}
