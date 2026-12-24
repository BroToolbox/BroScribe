//! The Settings confirmation uses the same plan and execution as the CLI.

use super::*;
use crate::i18n::{self, Key};
use crate::ui::kit::Checkbox;
use crate::ui::kit::DialogBody as _;
use broscribe_core::uninstall::{UninstallAction, UninstallDetail, UninstallManualStep};
use gpui::component::WindowExt as _;
use serde::{Deserialize, Deserializer};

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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum WireId<T> {
    #[default]
    Absent,
    Known(T),
    Unknown,
}

fn deserialize_wire_id<'de, D, T>(deserializer: D) -> std::result::Result<WireId<T>, D::Error>
where
    D: Deserializer<'de>,
    T: serde::de::DeserializeOwned,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).map_or(WireId::Unknown, WireId::Known))
}

fn deserialize_known<'de, D, T>(deserializer: D) -> std::result::Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: serde::de::DeserializeOwned,
{
    Ok(Option::<serde_json::Value>::deserialize(deserializer)?
        .and_then(|value| serde_json::from_value(value).ok()))
}

fn deserialize_known_vec<'de, D, T>(
    deserializer: D,
) -> std::result::Result<Option<Vec<Option<T>>>, D::Error>
where
    D: Deserializer<'de>,
    T: serde::de::DeserializeOwned,
{
    let values = Option::<Vec<serde_json::Value>>::deserialize(deserializer)?.unwrap_or_default();
    Ok(Some(
        values
            .into_iter()
            .map(|value| serde_json::from_value(value).ok())
            .collect(),
    ))
}

#[derive(Clone, Deserialize)]
struct Report {
    ready: bool,
    confirmation: Option<String>,
    steps: Vec<Step>,
    manual_steps: Vec<String>,
    #[serde(default, deserialize_with = "deserialize_known_vec")]
    manual_step_ids: Option<Vec<Option<UninstallManualStep>>>,
}

impl Report {
    fn manual_count(&self) -> usize {
        self.manual_step_ids
            .as_ref()
            .map_or(self.manual_steps.len(), |ids| {
                ids.len().max(self.manual_steps.len())
            })
    }

    fn manual_step(&self, index: usize) -> Option<UninstallManualStep> {
        match &self.manual_step_ids {
            Some(ids) => ids.get(index).copied().flatten(),
            None => self.manual_steps.get(index).and_then(|text| {
                UninstallManualStep::ALL
                    .into_iter()
                    .find(|step| step.english() == text)
            }),
        }
    }

    fn has_unknown_planned_action(&self) -> bool {
        self.steps
            .iter()
            .any(|step| step.status == "planned" && step.resolved_action().is_none())
    }

    fn can_confirm(&self) -> bool {
        self.ready && self.confirmation.is_some() && !self.has_unknown_planned_action()
    }
}

#[derive(Clone, Deserialize)]
struct Step {
    #[serde(default, deserialize_with = "deserialize_wire_id")]
    action_id: WireId<UninstallAction>,
    #[serde(default)]
    action: String,
    path: Option<String>,
    status: String,
    #[serde(default, deserialize_with = "deserialize_known")]
    detail_id: Option<UninstallDetail>,
    #[serde(default)]
    detail_path: Option<String>,
    detail: Option<String>,
    code: Option<String>,
}

fn manual_step_key(step: UninstallManualStep) -> Key {
    match step {
        UninstallManualStep::ReviewPermissions => Key::UninstallPermissions,
        UninstallManualStep::ReviewLoginItems => Key::UninstallLogin,
    }
}

fn manual_step_in(locale: Locale, step: Option<UninstallManualStep>) -> &'static str {
    let key = step.map_or(Key::UninstallManual, manual_step_key);
    i18n::t_in(locale, key)
}

fn action_key(action: UninstallAction) -> Key {
    match action {
        UninstallAction::DiscoverLogin => Key::UninstallDiscoverLogin,
        UninstallAction::DiscoverShortcuts => Key::UninstallDiscoverShortcuts,
        UninstallAction::InspectProfile => Key::UninstallInspectProfile,
        UninstallAction::CheckProfile => Key::UninstallCheckProfile,
        UninstallAction::Retire => Key::UninstallRetire,
        UninstallAction::Stop => Key::UninstallStop,
        UninstallAction::Credentials => Key::UninstallCredentials,
        UninstallAction::Google => Key::UninstallGoogle,
        UninstallAction::Tools => Key::UninstallTools,
        UninstallAction::Desktop => Key::UninstallDesktop,
        UninstallAction::Cache => Key::UninstallCache,
        UninstallAction::Folder => Key::UninstallFolder,
        UninstallAction::RemoveLibrary => Key::UninstallRemoveLibrary,
        UninstallAction::App => Key::UninstallApp,
        UninstallAction::Profile => Key::UninstallProfile,
        UninstallAction::Receipts => Key::UninstallReceipts,
        UninstallAction::KeepLock => Key::UninstallKeepLock,
        UninstallAction::KeepOther => Key::UninstallKeepOther,
        UninstallAction::KeepDirectory => Key::UninstallKeepDirectory,
        UninstallAction::KeepQuarantine => Key::UninstallKeepQuarantine,
        UninstallAction::ListQuarantine => Key::UninstallListQuarantine,
        UninstallAction::CheckApp => Key::UninstallCheckApp,
        UninstallAction::Runner => Key::UninstallRunner,
        UninstallAction::CheckUpdate => Key::UninstallCheckUpdate,
        UninstallAction::Recording => Key::UninstallRecording,
        UninstallAction::Targets => Key::UninstallTargets,
        UninstallAction::Terminal => Key::UninstallTerminal,
        UninstallAction::Installation => Key::UninstallInstallation,
        UninstallAction::Helper => Key::UninstallHelper,
        UninstallAction::ReadHelper => Key::UninstallReadHelper,
        UninstallAction::ReadUpdate => Key::UninstallReadUpdate,
        UninstallAction::Profiles => Key::UninstallProfiles,
        UninstallAction::Inventory => Key::UninstallInventory,
        UninstallAction::SecondaryUpdate => Key::UninstallSecondaryUpdate,
        UninstallAction::ValidateApp => Key::UninstallValidateApp,
        UninstallAction::ValidateCache => Key::UninstallValidateCache,
        UninstallAction::ValidateData => Key::UninstallValidateData,
        UninstallAction::ValidateLibrary => Key::UninstallValidateLibrary,
        UninstallAction::ValidateClaims => Key::UninstallValidateClaims,
        UninstallAction::ValidateOptions => Key::UninstallValidateOptions,
    }
}

fn detail_key(detail: UninstallDetail) -> Key {
    match detail {
        UninstallDetail::ProfileDone => Key::UninstallProfileDone,
        UninstallDetail::ProfileChanged => Key::UninstallProfileChanged,
        UninstallDetail::NoProfile => Key::UninstallNoProfile,
        UninstallDetail::LockNote => Key::UninstallLockNote,
        UninstallDetail::Foreign => Key::UninstallForeign,
        UninstallDetail::Updating => Key::UninstallUpdating,
        UninstallDetail::AgentUnknown => Key::UninstallAgentUnknown,
        UninstallDetail::ProtectedProfile => Key::UninstallProtectedProfile,
        UninstallDetail::ProtectedLibrary => Key::UninstallProtectedLibrary,
        UninstallDetail::ProtectedTarget => Key::UninstallProtectedTarget,
        UninstallDetail::ProfileOpen => Key::UninstallProfileOpen,
        UninstallDetail::ProfileDirectory => Key::UninstallProfileDirectory,
        UninstallDetail::ProfileConfig => Key::UninstallProfileConfig,
        UninstallDetail::NoConfig => Key::UninstallNoConfig,
        UninstallDetail::Active => Key::UninstallActive,
        UninstallDetail::Job => Key::UninstallJob,
        UninstallDetail::Unsaved => Key::UninstallUnsaved,
        UninstallDetail::SavedAudio => Key::UninstallSavedAudio,
        UninstallDetail::OrphanAudio => Key::UninstallOrphan,
        UninstallDetail::MissingHelper => Key::UninstallMissingHelper,
        UninstallDetail::JournalLink => Key::UninstallJournalLink,
        UninstallDetail::VerifyAudio => Key::UninstallVerifyAudio,
        UninstallDetail::VerifyLibrary => Key::UninstallVerifyLibrary,
    }
}

impl Step {
    fn resolved_action(&self) -> Option<UninstallAction> {
        match self.action_id {
            WireId::Known(action) => Some(action),
            WireId::Unknown => None,
            WireId::Absent => UninstallAction::ALL
                .into_iter()
                .find(|action| action.english() == self.action),
        }
    }

    fn detail_in(&self, locale: Locale) -> Option<String> {
        if let Some(detail) = self.detail_id {
            let key = detail_key(detail);
            if !detail.needs_path() {
                return Some(i18n::t_in(locale, key).into());
            }
            if let Some(path) = self.detail_path.as_deref().filter(|s| !s.is_empty()) {
                return Some(if detail == UninstallDetail::SavedAudio {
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
        self.detail.as_deref().filter(|s| !s.is_empty())?;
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
        let action_key = self
            .resolved_action()
            .map_or(Key::UninstallOther, action_key);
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
            let ready = matches!(&phase, Phase::Preview(report) if report.can_confirm());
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
                    for i in 0..report.manual_count() {
                        body = body.child(text_line(
                            ("uninstall-manual", i),
                            Role::Label,
                            manual_step_in(locale, report.manual_step(i)),
                        ));
                    }
                    if report.has_unknown_planned_action() {
                        body = body.child(text_line(
                            "uninstall-unknown-plan",
                            Role::Alert,
                            i18n::t_in(locale, Key::UninstallUnknownPlan),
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
                            if matches!(&this.uninstall.phase, Phase::Preview(report) if report.can_confirm())
                            {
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

    #[cfg(test)]
    pub(super) fn uninstall_applying(&self) -> bool {
        matches!(self.uninstall.phase, Phase::Applying)
    }

    pub(super) fn load_uninstall(
        &mut self,
        apply: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let confirmation = if apply {
            if self.has_unsaved_edits(cx) || super::other_window_drafts(cx) {
                window.refresh();
                return;
            }
            let Phase::Preview(report) = &self.uninstall.phase else {
                return;
            };
            if !report.can_confirm() {
                return;
            }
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
        let failed = |detail: Option<UninstallDetail>, detail_path: Option<&str>, message: &str| {
            let error = broscribe_core::Error::InvalidInput(message.into());
            serde_json::from_value::<Step>(serde_json::json!({
                "status": "failed",
                "action_id": UninstallAction::Recording,
                "action": "reworded prose",
                "code": error.code(),
                "detail_id": detail,
                "detail_path": detail_path,
                "detail": error.to_string(),
            }))
            .unwrap()
        };
        let audio = failed(
            Some(UninstallDetail::VerifyAudio),
            Some(path),
            "reworded prose",
        );
        let link = failed(
            Some(UninstallDetail::JournalLink),
            Some(path),
            "reworded prose",
        );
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
        let saved = failed(
            Some(UninstallDetail::SavedAudio),
            Some(path),
            "reworded prose",
        );
        let orphan = failed(
            Some(UninstallDetail::OrphanAudio),
            Some(path),
            "reworded prose",
        );
        let unsaved = failed(Some(UninstallDetail::Unsaved), None, "reworded prose");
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
            for (detail, key) in [
                (UninstallDetail::Active, Key::UninstallActive),
                (UninstallDetail::Job, Key::UninstallJob),
            ] {
                let step = failed(Some(detail), None, "reworded prose");
                assert!(step.text_in(locale).contains(i18n::t_in(locale, key)));
            }
        }
        let unknown = failed(None, None, "unrecognized failure /synthetic/private");
        for locale in Locale::ALL {
            assert!(!unknown.text_in(locale).contains("/synthetic"));
        }
    }

    #[test]
    fn every_uninstall_id_localizes_and_unknown_ids_deserialize_safely() {
        let path = "/synthetic/folder";
        for action in UninstallAction::ALL {
            let step: Step = serde_json::from_value(serde_json::json!({
                "status": "planned",
                "action_id": action,
                "action": "reworded prose",
            }))
            .unwrap();
            for locale in Locale::ALL {
                assert_eq!(step.text_in(locale), i18n::t_in(locale, action_key(action)));
            }
        }
        for detail in UninstallDetail::ALL {
            let step: Step = serde_json::from_value(serde_json::json!({
                "status": "failed",
                "action_id": UninstallAction::Recording,
                "action": "reworded prose",
                "detail_id": detail,
                "detail_path": detail.needs_path().then_some(path),
                "detail": detail.english(detail.needs_path().then_some(std::path::Path::new(path))),
            }))
            .unwrap();
            for locale in Locale::ALL {
                let text = step.text_in(locale);
                assert!(!text.is_empty());
                if detail.needs_path() {
                    assert!(text.contains(path), "{detail:?} in {locale:?}: {text}");
                } else {
                    assert!(
                        text.contains(i18n::t_in(locale, detail_key(detail))),
                        "{detail:?} in {locale:?}: {text}"
                    );
                }
            }
        }
        for manual in UninstallManualStep::ALL {
            for locale in Locale::ALL {
                assert_eq!(
                    manual_step_in(locale, Some(manual)),
                    i18n::t_in(locale, manual_step_key(manual))
                );
            }
        }
        // Forward compatibility: unknown future enum IDs fall back cleanly without failing parse.
        let future: Report = serde_json::from_value(serde_json::json!({
            "ready": true,
            "manual_steps": ["New manual step"],
            "manual_step_ids": ["future_manual_step"],
            "steps": [{
                "status": "failed",
                "action_id": "future_action",
                "action": "Future action",
                "detail_id": "future_detail",
                "detail": "/synthetic/private",
            }]
        }))
        .unwrap();
        for locale in Locale::ALL {
            let line = future.steps[0].text_in(locale);
            assert!(line.contains(i18n::t_in(locale, Key::UninstallOther)));
            assert!(!line.contains("/synthetic"));
            assert_eq!(
                manual_step_in(locale, future.manual_step(0)),
                i18n::t_in(locale, Key::UninstallManual)
            );
        }
        // Explicit JSON null on action_id or manual_step_ids must parse cleanly
        // without reviving legacy English matching, and must block Confirm when planned.
        let null_ids: Report = serde_json::from_value(serde_json::json!({
            "ready": true,
            "confirmation": "synthetic-null-token",
            "manual_steps": ["Review permissions"],
            "manual_step_ids": null,
            "steps": [{
                "status": "planned",
                "action_id": null,
                "action": "Remove library",
                "path": "/synthetic/library"
            }]
        }))
        .unwrap();
        assert_eq!(null_ids.steps[0].action_id, WireId::Unknown);
        assert_eq!(null_ids.steps[0].resolved_action(), None);
        assert!(null_ids.has_unknown_planned_action());
        assert!(!null_ids.can_confirm());
        assert_eq!(null_ids.manual_step(0), None);
        for locale in Locale::ALL {
            assert_eq!(
                manual_step_in(locale, null_ids.manual_step(0)),
                i18n::t_in(locale, Key::UninstallManual)
            );
        }
    }

    #[test]
    fn profile_failures_identify_the_check_without_showing_os_errors() {
        for action in [
            UninstallAction::DiscoverLogin,
            UninstallAction::DiscoverShortcuts,
            UninstallAction::InspectProfile,
            UninstallAction::CheckProfile,
        ] {
            let step: Step = serde_json::from_value(serde_json::json!({
                "status": "failed",
                "action_id": action,
                "action": action.english(),
                "detail": "/synthetic/private"
            }))
            .unwrap();
            for locale in Locale::ALL {
                let text = step.text_in(locale);
                assert!(text.contains(i18n::t_in(locale, action_key(action))));
                assert!(!text.contains("/synthetic"));
            }
        }
    }

    #[test]
    fn only_a_scheduled_uninstall_requires_quit() {
        for status in ["failed", "skipped", "done", "pending"] {
            let report: Report = serde_json::from_value(serde_json::json!({
                "ready": false,
                "manual_steps": [],
                "steps": [{
                    "status": status,
                    "action_id": UninstallAction::RemoveLibrary,
                    "action": "Remove library",
                    "path": "/synthetic/library",
                    "detail": "/synthetic/private-error"
                }]
            }))
            .unwrap();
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

    #[test]
    fn real_cli_uninstall_dry_run_emits_localized_ids_for_every_step() {
        use broscribe_cli::{AgentEnv, Deps, UpdateDeps, run, system_clock};
        use broscribe_models::{ExecutionContext, fakes::FakeModelProvider};
        use broscribe_platform::fakes::{
            FakeAgentInstanceProbe, FakeAutostart, FakeBrowserLauncher, FakeMicCapture, FakePaths,
            FakeProcessProbe, FakeProcessTreeControl, FakeSecretStore, FakeTrustStore,
        };
        use broscribe_platform::{DecoderChain, update::FakeUpdatePlatform};
        use broscribe_updates::FakeTransport;
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let data_dir = root.join("data");
        let install = root.join("install");
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::create_dir_all(&install).unwrap();
        let mut agents = AgentEnv::isolated(&root);
        agents.uninstall = Arc::new(broscribe_platform::uninstall::FakeDesktopUninstall {
            installation: Some(install.clone()),
            ..Default::default()
        });
        let deps = Deps {
            clock: system_clock(),
            paths: Box::new(FakePaths::new(&root)),
            updates: UpdateDeps::with_transport(
                Arc::new(FakeUpdatePlatform::new(install, "synthetic-test-target")),
                Arc::new(FakeTransport::default()),
            ),
            models: Box::new(FakeModelProvider::default()),
            decoder: DecoderChain::new(Vec::new()),
            process: Box::new(FakeProcessProbe::new(1)),
            mic: Box::new(FakeMicCapture::new(16_000)),
            secrets: Arc::new(FakeSecretStore::default()),
            browser: Arc::new(FakeBrowserLauncher::default()),
            agent_instance: Box::new(FakeAgentInstanceProbe::default()),
            autostart: Box::new(FakeAutostart::default()),
            agents,
            execution: ExecutionContext::new(
                Arc::new(FakeProcessTreeControl::default()),
                Arc::new(FakeTrustStore::default()),
            ),
            daemon_stop_wait: None,
        };
        let mut out = Vec::new();
        let mut err = Vec::new();
        let argv = [
            "broscribe",
            "--json",
            "uninstall",
            "--dry-run",
            "--from-settings",
        ]
        .into_iter()
        .map(OsString::from)
        .collect();
        let code = run(argv, &deps, &mut out, &mut err);
        assert_eq!(
            code,
            0,
            "stdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out),
            String::from_utf8_lossy(&err)
        );
        let report: Report = serde_json::from_slice(&out).unwrap();
        assert!(report.ready);
        assert!(!report.steps.is_empty());
        for step in &report.steps {
            assert!(
                matches!(step.action_id, WireId::Known(_)),
                "missing action_id on step"
            );
            for locale in Locale::ALL {
                let text = step.text_in(locale);
                assert!(
                    !text.contains(i18n::t_in(locale, Key::UninstallOther)),
                    "fell back to generic action in {locale:?}: {text}"
                );
            }
        }
    }
}
