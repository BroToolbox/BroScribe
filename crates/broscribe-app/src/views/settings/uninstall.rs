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

#[derive(Clone, Deserialize)]
struct Step {
    action: String,
    path: Option<String>,
    status: String,
    detail: Option<String>,
    code: Option<String>,
}

// The CLI sends English action names, including on earlier releases. Use
// only its fixed vocabulary for display. In particular, a failed step's
// detail can contain an OS error, a command line or a previous helper log.
fn plan_key(value: &str, known: &[Key]) -> Option<Key> {
    known
        .iter()
        .copied()
        .find(|&key| i18n::t_in(Locale::EnUs, key) == value)
}

fn manual_step_in(locale: Locale, value: &str) -> &'static str {
    let key = plan_key(value, &[Key::UninstallPermissions, Key::UninstallLogin])
        .unwrap_or(Key::UninstallManual);
    i18n::t_in(locale, key)
}

// These three CLI remedies use terminal flags. In Settings, show the
// actual checkbox for keeping audio and identify terminal-only choices.
const SAVED_AUDIO: &str = "A saved recording's original audio is kept at {path}. Removing BroScribe data would delete it. Move this folder away first, or uninstall without --remove-data to keep it.";
const ORPHAN_AUDIO: &str = "Unsaved or processing recordings may remain at {path}. Move this folder away, or use --remove-data --discard-unsaved to delete its BroScribe journal files.";
const UNSAVED_AUDIO: &str = "This profile holds unsaved or processing recordings. Save them first, or use --remove-data --discard-unsaved to permanently delete those journals.";

impl Step {
    fn detail_in(&self, locale: Locale) -> Option<String> {
        let detail = self.detail.as_deref().filter(|s| !s.is_empty())?;
        // Report::outcome uses Error::Display, including the error category.
        let detail = if self.code.as_deref() == Some("invalid_input") {
            detail.strip_prefix("invalid input: ").unwrap_or(detail)
        } else {
            detail
        };
        if detail == UNSAVED_AUDIO {
            return Some(i18n::t_in(locale, Key::UninstallUnsaved).into());
        }
        if let Some(key) = plan_key(
            detail,
            &[
                Key::UninstallProfileDone,
                Key::UninstallProfileChanged,
                Key::UninstallNoProfile,
                Key::UninstallLockNote,
                Key::UninstallForeign,
                Key::UninstallUpdating,
                Key::UninstallAgentUnknown,
                Key::UninstallProtectedProfile,
                Key::UninstallProtectedLibrary,
                Key::UninstallProtectedTarget,
                Key::UninstallProfileOpen,
                Key::UninstallProfileDirectory,
                Key::UninstallProfileConfig,
                Key::UninstallNoConfig,
                Key::UninstallActive,
                Key::UninstallJob,
            ],
        ) {
            return Some(i18n::t_in(locale, key).into());
        }
        // Only these plan templates include another path the user needs to
        // identify before choosing what to remove. Do not parse error prose.
        for key in [
            Key::UninstallSavedAudio,
            Key::UninstallOrphan,
            Key::UninstallMissingHelper,
            Key::UninstallJournalLink,
            Key::UninstallVerifyAudio,
            Key::UninstallVerifyLibrary,
        ] {
            let template = match key {
                Key::UninstallSavedAudio => SAVED_AUDIO,
                Key::UninstallOrphan => ORPHAN_AUDIO,
                Key::UninstallMissingHelper => {
                    "The helper folder {path} is missing. Applying this plan clears the obsolete reference."
                }
                _ => i18n::t_in(Locale::EnUs, key),
            };
            let Some((before, after)) = template.split_once("{path}") else {
                continue;
            };
            if let Some(path) = detail
                .strip_prefix(before)
                .and_then(|s| s.strip_suffix(after))
            {
                return Some(if key == Key::UninstallSavedAudio {
                    i18n::fmt_in(
                        locale,
                        key,
                        &[
                            ("path", path),
                            ("data", i18n::t_in(locale, Key::UninstallData)),
                        ],
                    )
                } else {
                    i18n::fmt_in(locale, key, &[("path", path)])
                });
            }
        }
        match self.status.as_str() {
            "failed" => Some(
                self.code
                    .as_deref()
                    .and_then(|code| crate::jobs::answered_cause_in(locale, code))
                    .unwrap_or_else(|| i18n::t_in(locale, Key::UninstallFailure))
                    .into(),
            ),
            _ => None,
        }
    }

    fn text_in(&self, locale: Locale) -> String {
        let action_key = plan_key(
            &self.action,
            &[
                Key::UninstallDiscoverLogin,
                Key::UninstallDiscoverShortcuts,
                Key::UninstallInspectProfile,
                Key::UninstallCheckProfile,
                Key::UninstallRetire,
                Key::UninstallStop,
                Key::UninstallCredentials,
                Key::UninstallGoogle,
                Key::UninstallTools,
                Key::UninstallDesktop,
                Key::UninstallCache,
                Key::UninstallFolder,
                Key::UninstallRemoveLibrary,
                Key::UninstallApp,
                Key::UninstallProfile,
                Key::UninstallReceipts,
                Key::UninstallKeepLock,
                Key::UninstallKeepOther,
                Key::UninstallKeepDirectory,
                Key::UninstallKeepQuarantine,
                Key::UninstallListQuarantine,
                Key::UninstallCheckApp,
                Key::UninstallRunner,
                Key::UninstallCheckUpdate,
                Key::UninstallRecording,
                Key::UninstallTargets,
                Key::UninstallTerminal,
                Key::UninstallInstallation,
                Key::UninstallHelper,
                Key::UninstallReadHelper,
                Key::UninstallReadUpdate,
                Key::UninstallProfiles,
                Key::UninstallInventory,
                Key::UninstallSecondaryUpdate,
                Key::UninstallValidateApp,
                Key::UninstallValidateCache,
                Key::UninstallValidateData,
                Key::UninstallValidateLibrary,
                Key::UninstallValidateClaims,
                Key::UninstallValidateOptions,
            ],
        )
        .unwrap_or(Key::UninstallOther);
        // A skipped removal in the preview means this item will stay.
        // Say so directly, without following "skipped" with a delete command.
        let kept = match (self.status.as_str(), action_key) {
            ("skipped", Key::UninstallRemoveLibrary) => Some(Key::UninstallKeepLibrary),
            ("skipped", Key::UninstallFolder) => Some(Key::UninstallKeepData),
            ("skipped", Key::UninstallApp) => Some(Key::UninstallKeepApp),
            _ => None,
        };
        let action = i18n::t_in(locale, kept.unwrap_or(action_key));
        let status = match self.status.as_str() {
            "done" => Some(Key::UninstallDone),
            "failed" => Some(Key::UninstallFailed),
            "pending" => Some(Key::UninstallPending),
            "partial" => Some(Key::UninstallPartial),
            "warning" => Some(Key::UninstallWarning),
            "skipped" if kept.is_none() => Some(Key::UninstallSkipped),
            _ => None,
        };
        let mut line = status.map_or_else(
            || action.to_owned(),
            |key| i18n::fmt_in(locale, key, &[("action", action)]),
        );
        if let Some(path) = &self.path {
            line.push_str(&format!(" ({path})"));
        }
        if let Some(detail) = self.detail_in(locale) {
            line.push_str(" · ");
            line.push_str(&detail);
        }
        line
    }
}

#[derive(Clone)]
enum UninstallFailure {
    Label(Key),
    Preview(CliError),
    Schedule(std::sync::Arc<broscribe_core::Error>),
}

impl UninstallFailure {
    fn text_in(&self, locale: Locale) -> String {
        match self {
            Self::Label(key) => i18n::t_in(locale, *key).into(),
            Self::Preview(error) => error.user_text_in(locale),
            Self::Schedule(error) => failure_text(
                i18n::t_in(locale, Key::FeedbackSettingsScheduleUninstall),
                &core_user_text_in(locale, error),
                i18n::t_in(locale, Key::PeopleStateRetry),
            ),
        }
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
    Scheduled(std::path::PathBuf),
    Failed(UninstallFailure),
}

impl Phase {
    // The preview may include steps completed by a previous helper. Only
    // launching the after-exit helper for this request requires a quit.
    fn requires_quit(&self) -> bool {
        matches!(self, Self::Scheduled(_))
    }
}

impl RemovalDialog {
    pub(super) fn applying(&self) -> bool {
        matches!(self.phase, Phase::Applying)
    }
}

impl SettingsView {
    pub(super) fn uninstall_button(&self, cx: &mut Context<Self>) -> Button {
        Button::new("settings-uninstall")
            .label(i18n::t(Key::UninstallButton, cx))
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
            if first.replace(false) {
                cancel.focus(window, cx);
            }
            let Some(entity) = owner.upgrade() else {
                return dialog;
            };
            let state = &entity.read(cx).uninstall;
            let selection = state.selection;
            let phase = state.phase.clone();
            let applying = matches!(phase, Phase::Applying);
            let preview = matches!(phase, Phase::Loading | Phase::Preview(_));
            let ready =
                matches!(&phase, Phase::Preview(report) if report.ready && report.confirmation.is_some());
            let quit = phase.requires_quit();
            // A failed check or removal asks nothing: only Close is left
            // (round 15: it still asked "Uninstall BroScribe?").
            let failed = matches!(phase, Phase::Failed(_));
            let locale = i18n::locale(cx);
            let mut body = div().flex().flex_col().gap_2();
            // Leave room for both independent deletion choices at large text sizes.
            let step_height = gpui::rems(13.75)
                .to_pixels(window.rem_size())
                .min(window.viewport_size().height * 0.42);
            let steps = || {
                kit::scroll_y("uninstall-steps")
                    .text_region(i18n::t_in(locale, Key::UninstallSteps))
                    .max_h(step_height)
                    .flex()
                    .flex_col()
                    .gap_2()
            };
            match &phase {
                Phase::Loading => {
                    body = body.child(text_line(
                        "uninstall-checking",
                        Role::Status,
                        i18n::t_in(locale, Key::UninstallChecking),
                    ))
                }
                Phase::Applying => {
                    body = body.child(text_line(
                        "uninstall-applying",
                        Role::Status,
                        i18n::t_in(locale, Key::UninstallApplying),
                    ))
                }
                Phase::Failed(message) => {
                    body = body.child(text_line(
                        "uninstall-failed",
                        Role::Alert,
                        message.text_in(locale),
                    ))
                }
                Phase::Scheduled(path) => {
                    let action = i18n::t_in(locale, Key::UninstallAfterExit);
                    let pending = i18n::fmt_in(locale, Key::UninstallPending, &[("action", action)]);
                    let note = i18n::t_in(locale, Key::UninstallReport);
                    body = body.child(steps().child(text_line(
                        ("uninstall-step", 0usize),
                        Role::Label,
                        format!("{pending} ({}) · {note}", path.display()),
                    )));
                }
                Phase::Preview(report) => {
                    let mut steps = steps();
                    for (i, step) in report.steps.iter().enumerate() {
                        steps = steps.child(text_line(
                            ("uninstall-step", i),
                            Role::Label,
                            step.text_in(locale),
                        ));
                    }
                    body = body.child(steps);
                    for (i, line) in report.manual_steps.iter().enumerate() {
                        body = body.child(text_line(
                            ("uninstall-manual", i),
                            Role::Label,
                            manual_step_in(locale, line),
                        ));
                    }
                }
            }
            if preview {
                for (id, label, checked, data) in [
                    (
                        "uninstall-data",
                        i18n::t_in(locale, Key::UninstallData),
                        selection.data,
                        true,
                    ),
                    (
                        "uninstall-library",
                        i18n::t_in(locale, Key::UninstallLibrary),
                        selection.library,
                        false,
                    ),
                ] {
                    let owner = owner.clone();
                    body = body.child(Checkbox::new(id).label(label).checked(checked).on_change(
                        move |_, window, cx| {
                            let _ = owner.update(cx, |this, cx| {
                                if data {
                                    this.uninstall.selection.data = !this.uninstall.selection.data;
                                } else {
                                    this.uninstall.selection.library = !this.uninstall.selection.library;
                                }
                                this.load_uninstall(false, window, cx);
                            });
                        },
                    ));
                }
            }
            let drafts = super::exit_drafts_pending(cx);
            if drafts && (preview || quit) {
                body = body.child(text_line(
                    "uninstall-drafts",
                    Role::Alert,
                    i18n::t(Key::FeedbackSettingsExitDrafts, cx),
                ));
            }
            let parent_focus = entity.read(cx).uninstall_focus.clone();
            let dismiss = Button::new("uninstall-dismiss")
                .label(i18n::t(
                    if quit {
                        Key::CommonQuitBroscribe
                    } else if preview {
                        Key::CommonCancel
                    } else {
                        Key::CommonClose
                    },
                    cx,
                ))
                .outline()
                .disabled(applying)
                .track_focus(&cancel)
                .on_click(move |_, window, cx| {
                    if quit {
                        if super::exit_drafts_pending(cx) {
                            window.refresh();
                        } else {
                            cx.quit();
                        }
                    } else {
                        window.close_dialog(cx);
                        parent_focus.focus(window, cx);
                    }
                });
            let mut footer = div().flex().justify_end().gap(kit::CONTROL_GAP);
            if preview {
                let owner = owner.clone();
                footer = footer.child(kit::confirm_actions(
                    dismiss,
                    kit::wrapping_action(
                        Button::new("uninstall-confirm"),
                        i18n::t_in(locale, Key::UninstallConfirm),
                        kit::CONTROL_MD,
                    )
                    .danger()
                    .outline()
                    .disabled(!ready)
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
                if !applying && focus_result.replace(false) {
                    cancel.focus(window, cx);
                }
                footer = footer.child(dismiss);
            }
            let owner = owner.clone();
            dialog
                .title(crate::ui::kit::dialog_heading(
                    "uninstall-title",
                    i18n::t_in(
                        locale,
                        if quit || failed {
                            Key::UninstallResult
                        } else {
                            Key::UninstallTitle
                        },
                    ),
                ))
                .bg(cx.theme().popover)
                .width(window.rem_size() * 33.)
                .entrance(gpui::component::dialog::DialogEntrance::None)
                .keyboard(!applying && !quit)
                .on_cancel(move |_, _, cx| {
                    owner.upgrade().is_none_or(|view| {
                        let phase = &view.read(cx).uninstall.phase;
                        !matches!(phase, Phase::Applying) && !phase.requires_quit()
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
                let state = this.state.read(cx);
                if let Some(token) = confirmation {
                    if this.has_unsaved_edits(cx) || super::other_window_drafts(cx) {
                        return Task::ready(Err(UninstallFailure::Label(
                            Key::FeedbackSettingsExitDrafts,
                        )));
                    }
                    let task =
                        state
                            .cli()
                            .uninstall_after_exit(args, token, cx.background_executor());
                    cx.background_executor().spawn(async move {
                        task.await
                            .map(Phase::Scheduled)
                            .map_err(|error| UninstallFailure::Schedule(error.into()))
                    })
                } else {
                    let task = state.run_cli(args, ChildKind::Command, cx);
                    cx.background_executor().spawn(async move {
                        let value = task.await.map_err(UninstallFailure::Preview)?;
                        serde_json::from_value::<Report>(value)
                            .map(Phase::Preview)
                            .map_err(|_| {
                                UninstallFailure::Label(Key::FeedbackSettingsUninstallReport)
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
                this.uninstall.phase = result.unwrap_or_else(Phase::Failed);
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
    fn failed_recording_checks_keep_the_remedy_but_hide_unknown_diagnostics() {
        let path = "/synthetic/{path}";
        let failed = |message| {
            let error = broscribe_core::Error::InvalidInput(message);
            serde_json::from_value::<Step>(serde_json::json!({
                "status": "failed", "action": "Check for recording and processing work",
                "code": error.code(), "detail": error.to_string(),
            }))
            .unwrap()
        };
        // Use the journal check's actual wording, independently of the
        // English display catalogue, including the InvalidInput prefix.
        let audio = failed(format!(
            "Cannot verify the recording audio at {path}. Move this file away before removing BroScribe data."
        ));
        let link = failed(format!(
            "Cannot verify journals at {path} because the path is a link."
        ));
        for locale in Locale::ALL {
            for (step, key) in [
                (&audio, Key::UninstallVerifyAudio),
                (&link, Key::UninstallJournalLink),
            ] {
                assert!(
                    step.text_in(locale)
                        .contains(&i18n::t_in(locale, key).replace("{path}", path))
                );
            }
        }
        let saved = failed(SAVED_AUDIO.replace("{path}", path));
        let orphan = failed(ORPHAN_AUDIO.replace("{path}", path));
        let unsaved = failed(UNSAVED_AUDIO.into());
        for locale in Locale::ALL {
            let remedy = saved.text_in(locale);
            assert!(remedy.contains(path));
            assert!(remedy.contains(i18n::t_in(locale, Key::UninstallData)));
            assert!(!remedy.contains("--remove-data"));
            assert!(orphan.text_in(locale).contains(path));
            for step in [&orphan, &unsaved] {
                assert!(
                    step.text_in(locale)
                        .contains("--remove-data --discard-unsaved")
                );
            }
            for key in [Key::UninstallActive, Key::UninstallJob] {
                let step = failed(i18n::t_in(Locale::EnUs, key).into());
                assert!(step.text_in(locale).contains(i18n::t_in(locale, key)));
            }
        }
        let unknown = failed("unrecognized failure /synthetic/private".into());
        for locale in Locale::ALL {
            assert!(!unknown.text_in(locale).contains("/synthetic"));
        }
    }

    #[test]
    fn profile_failures_identify_the_check_without_showing_os_errors() {
        for key in [
            Key::UninstallDiscoverLogin,
            Key::UninstallDiscoverShortcuts,
            Key::UninstallInspectProfile,
            Key::UninstallCheckProfile,
        ] {
            let step: Step = serde_json::from_value(serde_json::json!({
                "status": "failed", "action": i18n::t_in(Locale::EnUs, key),
                "detail": "/synthetic/private"
            }))
            .unwrap();
            for locale in Locale::ALL {
                let text = step.text_in(locale);
                assert!(text.contains(i18n::t_in(locale, key)));
                assert!(!text.contains("/synthetic"));
            }
        }
    }

    #[test]
    fn only_a_scheduled_uninstall_requires_quit() {
        for status in ["failed", "skipped", "done", "pending"] {
            let report: Report = serde_json::from_value(serde_json::json!({
                "ready":false, "manual_steps":[], "steps":[{"status":status, "action":"Remove library", "path":"/synthetic/library", "detail":"/synthetic/private-error"}]
            })).unwrap();
            for locale in Locale::ALL {
                let line = report.steps[0].text_in(locale);
                let key = if status == "skipped" {
                    Key::UninstallKeepLibrary
                } else {
                    Key::UninstallRemoveLibrary
                };
                assert!(line.contains(i18n::t_in(locale, key)));
                assert!(line.contains("/synthetic/library"));
                assert!(!line.contains("private-error"));
            }
            assert!(!Phase::Preview(report).requires_quit());
        }
        assert!(Phase::Scheduled("/synthetic/report".into()).requires_quit());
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
