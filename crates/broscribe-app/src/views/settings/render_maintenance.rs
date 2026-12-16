//! Cards for the operations exposed by Settings.

use broscribe_core::activity::{
    ActivityAction, ActivityConfirmation, ActivityItem, ActivityState, ActivityVerb,
};
use gpui::ClipboardItem;

use crate::jobs::activity::ActivityFeed;
use crate::ui::kit::Checkbox;
use crate::views::activity::{
    DiscardReview, cleanup_dismiss_kind, cleanup_feedback, cleanup_result_details,
    confirm_cleanup_dismissal, pending_removal_title, pending_removal_words,
};

use super::maintenance::{AgentStatusSnapshot, Operation, RepairScope, Request};
use super::render::settings_group;
use super::*;

impl SettingsView {
    fn maintenance_button(
        &self,
        op: Operation,
        label: &'static str,
        variant: kit::ActionVariant,
        disabled: Option<&'static str>,
        cx: &Context<Self>,
        press: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) -> Button {
        kit::design_button(
            op.id(),
            label,
            kit::ActionStyle {
                variant,
                disabled_reason: disabled.map(Into::into),
                ..Default::default()
            },
            cx,
            press,
        )
        .debug_selector(move || op.id().into())
        .when_some(self.maintenance.focus(op), |button, focus| {
            button.track_focus(focus)
        })
    }

    fn maintenance_feedback(&self, op: Operation, cx: &Context<Self>) -> Div {
        let lines = self
            .maintenance
            .feedback
            .get(&op)
            .into_iter()
            .flatten()
            .enumerate()
            .map(|(index, (kind, words))| {
                kit::status_line((op.id(), index), *kind, words.clone(), cx)
                    .debug_selector(move || format!("{}-feedback-{index}", op.id()))
            });
        let stack = if op == Operation::Retention
            && self
                .maintenance
                .feedback
                .get(&op)
                .is_some_and(|items| !items.is_empty())
        {
            kit::stack().child(
                kit::scroll_y("settings-retention-result")
                    .track_scroll(&self.retention_result_scroll)
                    .text_region("Retention result")
                    .max_h(gpui::rems(11.))
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(kit::SPACE_2)
                    .debug_selector(|| "settings-retention-result".into())
                    .children(lines),
            )
        } else {
            kit::stack().children(lines)
        };
        stack.children(self.maintenance.retention_details.get(&op).map(|details| {
            let id = if op == Operation::Retention {
                "settings-retention-copy".into()
            } else {
                format!("{}-copy", op.id())
            };
            crate::views::removal_result::copy_details(id, details.clone(), cx)
        }))
    }

    fn pending_removal_row(
        &self,
        item: &ActivityItem,
        index: usize,
        feed: &ActivityFeed,
        cx: &Context<Self>,
    ) -> Div {
        let id = item.id.clone();
        let details = feed.cleanup_details(&id).unwrap_or_default().to_owned();
        let target_name = feed.cleanup_target_name(&id);
        let title = pending_removal_title(item, target_name);
        let actions = item
            .actions
            .iter()
            .filter(|action| {
                action.dismisses_foreign_cleanup()
                    || action.keeps_discard()
                    || (action.verb == ActivityVerb::Retry && action.command.is_some())
            })
            .cloned()
            .filter_map(|action| {
                let id = id.clone();
                let enabled =
                    feed.command_status(item).is_none() && !self.maintenance.library_busy(cx);
                let dismiss = action.dismisses_foreign_cleanup() || action.keeps_discard();
                let target_name = target_name.or_else(|| {
                    if dismiss {
                        item.meeting.as_ref().map(|meeting| meeting.title.as_str())
                    } else {
                        None
                    }
                });
                let (button_id, verb, confirmation) = if dismiss {
                    let target = feed.cleanup_target(&id)?;
                    let kind = cleanup_dismiss_kind(item);
                    (
                        "settings-cleanup-dismiss-foreign",
                        kind.label(),
                        Some((
                            kind,
                            target.clone(),
                            target_name.map(str::to_owned),
                            feed.cleanup_interruption_warning(&id),
                            details.clone(),
                        )),
                    )
                } else if item.confirmation == Some(ActivityConfirmation::Discard) {
                    ("settings-cleanup-retry", "Review discard", None)
                } else {
                    ("settings-cleanup-retry", "Try again", None)
                };
                let label = target_name
                    .map_or_else(|| verb.to_owned(), |name| format!("{verb} for {name}"));
                let button_text = if dismiss {
                    verb.to_owned()
                } else {
                    label.clone()
                };
                Some(
                    kit::button(
                        (button_id, index),
                        button_text,
                        enabled,
                        cx,
                        move |view, window, cx| {
                            if let Some((kind, target, name, warning, details)) = &confirmation {
                                let (entity, id, action) =
                                    (cx.weak_entity(), id.clone(), action.clone());
                                confirm_cleanup_dismissal(
                                    (target, name.as_deref()),
                                    *kind,
                                    *warning,
                                    details.clone(),
                                    window,
                                    cx,
                                    move |window, cx| {
                                        let _ = entity.update(cx, |view, cx| {
                                            view.retry_pending_removal(
                                                &id, &action, None, window, cx,
                                            )
                                        });
                                    },
                                );
                            } else {
                                view.retry_pending_removal(&id, &action, None, window, cx);
                            }
                        },
                    )
                    .small()
                    .outline()
                    .accessibility_label(target_name.map_or_else(
                        || format!("{label}, {title}"),
                        |_| format!("{label}, {}", item.label),
                    )),
                )
            });
        let folder = feed.cleanup_folder(&id).map(std::path::Path::to_path_buf);
        let copy_details = details.clone();
        let copy = kit::text_action(
            ("settings-cleanup-copy", index),
            "Copy details",
            cx,
            move |_, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(copy_details.clone())),
        )
        .accessibility_label(target_name.map_or_else(
            || format!("Copy details, {title}"),
            |name| format!("Copy details for {name}, {}", item.label),
        ));
        let show_folder = folder.map(|folder| {
            crate::views::removal_result::show_folder(
                ("settings-cleanup-show-folder", index),
                folder,
                cx,
            )
        });
        kit::stack()
            .child(kit::status_without_wait_clock(
                ("settings-cleanup-item", index),
                if item.state == ActivityState::Queued && item.confirmation.is_none() {
                    StatusKind::Pending
                } else {
                    StatusKind::Attention
                },
                pending_removal_words(item),
                cx,
            ))
            .child(
                row()
                    .children(actions.map(kit::focus_target))
                    .children(show_folder)
                    .child(copy),
            )
    }

    pub(super) fn retry_pending_removal(
        &mut self,
        id: &str,
        action: &ActivityAction,
        confirmed: Option<Vec<String>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let state = self.state.clone();
        let activity = state.read(cx).activity().clone();
        let Some(item) = activity
            .read(cx)
            .pending_removals()
            .find(|item| item.id == id && item.actions.contains(action))
            .cloned()
        else {
            return;
        };
        let Some(command) = &action.command else {
            return;
        };
        if self.maintenance.library_busy(cx)
            || !activity.update(cx, |feed, cx| feed.begin_command(&item, action, cx))
        {
            return;
        }
        self.maintenance.cleanup_feedback = None;
        self.maintenance.cleanup_feedback_details = None;
        let dismissing = action.dismisses_foreign_cleanup() || action.keeps_discard();
        if dismissing && let Some(focus) = self.maintenance.focus(Operation::Repair) {
            focus.focus(window, cx);
        }
        let command = confirmed.unwrap_or_else(|| command.clone());
        let action = action.clone();
        let task = state
            .read(cx)
            .run_cli(args(&command), ChildKind::Command, cx);
        cx.spawn_in(window, async move |view, cx| {
            let result = task.await;
            let discard = result.as_ref().ok().and_then(|value| {
                activity.read_with(cx, |feed, _| {
                    DiscardReview::from_retry(value, feed, &item.id, &command)
                })
            });
            let confirm = discard.is_some()
                || result.as_ref().is_ok_and(|value| {
                    state.update(cx, |state, cx| {
                        state.open_cleanup_retry_confirmation(value, cx)
                    })
                });
            activity.update(cx, |feed, cx| {
                feed.finish_command(&item.id, result.is_ok() && !confirm, cx)
            });
            if confirm {
                if let Some(review) = discard {
                    let _ = view.update_in(cx, |_, window, cx| {
                        let entity = cx.weak_entity();
                        review.open(window, cx, move |command, window, cx| {
                            let _ = entity.update(cx, |view, cx| {
                                view.retry_pending_removal(
                                    &item.id,
                                    &action,
                                    Some(command),
                                    window,
                                    cx,
                                );
                            });
                        });
                    });
                }
                return;
            }
            if result.is_ok() {
                state.update(cx, AppState::kick_jobs);
            }
            let _ = view.update(cx, |view, cx| {
                view.maintenance.cleanup_feedback_details =
                    result.as_ref().ok().and_then(cleanup_result_details);
                view.maintenance.cleanup_feedback = Some(match result {
                    Ok(value) => cleanup_feedback(&value),
                    Err(error) => (
                        StatusKind::Failed,
                        failure_text(
                            if dismissing {
                                "Couldn't dismiss the removal request."
                            } else {
                                "Couldn't try the deletion again."
                            },
                            &error.user_text(),
                            "",
                        ),
                    ),
                });
                cx.notify();
            });
        })
        .detach();
    }

    fn agent_maintenance_feedback(&self, op: Operation, cx: &Context<Self>) -> Div {
        let locale = crate::i18n::locale(cx);
        let lines = self
            .maintenance
            .agent_feedback
            .get(&op)
            .into_iter()
            .flatten()
            .enumerate()
            .map(|(index, line)| {
                let (kind, words) = line.render_in(locale);
                kit::status_line((op.id(), index), kind, words, cx)
                    .debug_selector(move || format!("{}-feedback-{index}", op.id()))
            });
        kit::stack().children(lines)
    }

    pub(super) fn render_agent_maintenance(&self, cx: &Context<Self>) -> impl IntoElement {
        use crate::i18n::{Key, t_in};
        use Operation::{AgentRestart, AgentStart, AgentStatus, AgentStop};
        use kit::ActionVariant::{Outline, Primary};
        let locale = crate::i18n::locale(cx);
        let status = &self.maintenance.agent;
        let recording = self
            .state
            .read(cx)
            .daemon()
            .is_some_and(|agent| agent.read(cx).panel.recording.is_some());
        let disabled = if self.maintenance.agent_busy(cx) {
            Some(t_in(locale, Key::SettingsAgentDisabledBusy))
        } else if recording {
            Some(t_in(locale, Key::SettingsAgentDisabledRecording))
        } else {
            None
        };
        let ready = matches!(status, Some(AgentStatusSnapshot::Ready(_)));
        let can_start = matches!(
            status,
            Some(AgentStatusSnapshot::Stopped | AgentStatusSnapshot::Unreachable)
        );
        settings_group(cx)
            .child(heading(
                "settings-agent-heading",
                t_in(locale, Key::SettingsAgentHeading),
            ))
            .child(muted(
                "settings-agent-help",
                t_in(locale, Key::SettingsAgentHelp),
                cx,
            ))
            .when_some(status.as_ref(), |el, status| {
                let (kind, words) = status.feedback_in(locale);
                el.child(kit::status_line(
                    "settings-agent-observation",
                    kind,
                    words,
                    cx,
                ))
            })
            .children(
                [AgentStatus, AgentStart, AgentRestart, AgentStop]
                    .into_iter()
                    .filter(|op| {
                        self.maintenance
                            .agent_feedback
                            .get(op)
                            .is_some_and(|lines| !lines.is_empty())
                    })
                    .map(|op| self.agent_maintenance_feedback(op, cx)),
            )
            .child(
                row()
                    .when(ready, |el| {
                        el.child(self.maintenance_button(
                            AgentRestart,
                            t_in(locale, Key::SettingsAgentRestart),
                            Primary,
                            disabled,
                            cx,
                            |this, window, cx| {
                                this.request_maintenance(Request::AgentRestart, window, cx)
                            },
                        ))
                        .child(self.maintenance_button(
                            AgentStop,
                            t_in(locale, Key::SettingsAgentStop),
                            Outline,
                            disabled,
                            cx,
                            |this, window, cx| {
                                this.request_maintenance(Request::AgentStop, window, cx)
                            },
                        ))
                    })
                    .when(can_start, |el| {
                        el.child(self.maintenance_button(
                            AgentStart,
                            t_in(locale, Key::SettingsAgentStart),
                            Primary,
                            disabled,
                            cx,
                            |this, _, cx| this.run_maintenance(Request::AgentStart, cx),
                        ))
                    })
                    .child(
                        self.maintenance_button(
                            AgentStatus,
                            t_in(locale, Key::SettingsAgentRefreshStatus),
                            if ready || can_start { Outline } else { Primary },
                            self.maintenance
                                .agent_busy(cx)
                                .then_some(t_in(locale, Key::SettingsAgentDisabledRefreshBusy)),
                            cx,
                            |this, _, cx| this.reload_agent_status(cx),
                        ),
                    ),
            )
    }

    pub(super) fn render_uncalibrated_me(&self, cx: &Context<Self>) -> impl IntoElement {
        let config = self.state.read(cx).config();
        let enabled = config.allow_uncalibrated_me_suggestions();
        settings_group(cx)
            .child(kit::field_row(
                "settings-me-suggestions-title",
                "Suggest Me before your voice is calibrated",
                Some(("settings-me-suggestions-help".into(),
                    "BroScribe can suggest Me while you record, even if the speaker model has no calibrated match for your voice. Suggestions may be less reliable and need your confirmation.".into())),
                self.use_vertical_fields(cx),
                |label| Switch::new("settings-me-suggestions").small()
                    .accessibility_label(label).checked(enabled).disabled(self.saving.contains("uncalibrated-me"))
                    .on_change(cx.listener(|this, checked: &bool, _, cx| this.set_uncalibrated_me(*checked, cx))),
                cx,
            ))
            .child(muted("settings-me-suggestions-state", if enabled { "Uncalibrated suggestions are on." } else { "Uncalibrated suggestions are off." }, cx))
            .children(self.setting_notice("uncalibrated-me", cx))
    }

    pub(super) fn render_recheck(&self, cx: &Context<Self>) -> impl IntoElement {
        self.maintenance_card(
            "Check unnamed voices again",
            "Check unnamed voices and automatic names in saved meetings using your current speaker naming settings. Suggestions go to Review.",
            Operation::Recheck,
            self.maintenance_button(
                Operation::Recheck, "Preview changes", kit::ActionVariant::Primary,
                self.maintenance.is_busy(Operation::Recheck, cx).then_some("A voice check is already running."),
                cx, |this, window, cx| this.request_maintenance(Request::Recheck, window, cx),
            ),
            cx,
        )
    }

    pub(super) fn render_bulk_summary(&self, cx: &Context<Self>) -> impl IntoElement {
        let operation = Operation::Summarise;
        let config = self.state.read(cx).config();
        let disabled = if self.maintenance.is_busy(operation, cx) {
            Some("Summaries are being generated.")
        } else if self.providers.read(cx).summary_rows(config).is_empty() {
            Some("Turn on an AI provider first.")
        } else {
            None
        };
        self.maintenance_card(
            "Meetings without a summary",
            "Preview eligible meetings that have no summary, then summarise them in one batch.",
            operation,
            self.maintenance_button(
                operation,
                "Preview summaries",
                kit::ActionVariant::Primary,
                disabled,
                cx,
                |this, window, cx| this.request_maintenance(Request::Summarise, window, cx),
            ),
            cx,
        )
    }

    pub(super) fn render_apply_retention(&self, cx: &Context<Self>) -> impl IntoElement {
        let locale = crate::i18n::locale(cx);
        let operation = Operation::Retention;
        let policy = self.state.read(cx).config().retention;
        let disabled = if self.maintenance.is_busy(operation, cx)
            || self.retention.status().is_some_and(|status| {
                matches!(status, RetentionStatus::Pending | RetentionStatus::Saving)
            }) {
            Some(crate::i18n::t_in(
                locale,
                crate::i18n::Key::SettingsStorageRetentionApplyBusy,
            ))
        } else {
            None
        };
        kit::stack()
            .id("settings-retention-operation")
            .w_full()
            .anchor_scroll(Some(self.retention_receipt_anchor.clone()))
            .child(muted(
                "settings-retention-apply-help",
                crate::i18n::t_in(locale, crate::i18n::Key::SettingsStorageRetentionApplyHelp),
                cx,
            ))
            .child(
                self.maintenance_button(
                    operation,
                    crate::i18n::t_in(
                        locale,
                        crate::i18n::Key::SettingsStorageRetentionApplyButton,
                    ),
                    kit::ActionVariant::Primary,
                    disabled,
                    cx,
                    move |this, window, cx| {
                        this.request_maintenance(Request::Retention(policy), window, cx)
                    },
                )
                .self_start(),
            )
            .child(
                self.maintenance_feedback(operation, cx)
                    .w_full()
                    .items_stretch(),
            )
    }

    fn maintenance_card(
        &self,
        title: &'static str,
        help: &'static str,
        op: Operation,
        button: Button,
        cx: &Context<Self>,
    ) -> Div {
        settings_group(cx)
            .child(heading(format!("{}-heading", op.id()), title))
            .child(muted(format!("{}-help", op.id()), help, cx))
            .child(kit::focus_target(button.self_start()))
            .child(self.maintenance_feedback(op, cx))
    }

    fn maintenance_row(
        &self,
        title: &'static str,
        help: &'static str,
        op: Operation,
        button: Button,
        cx: &Context<Self>,
    ) -> Div {
        kit::stack()
            .items_stretch()
            .child(
                row()
                    .child(
                        kit::stack()
                            .gap(kit::SPACE_HALF)
                            .flex_1()
                            .min_w(gpui::rems(11.))
                            .max_w_full()
                            .child(crate::ui::subheading(format!("{}-heading", op.id()), title))
                            .child(muted(format!("{}-help", op.id()), help, cx)),
                    )
                    .child(kit::focus_target(button.flex_none().max_w_full())),
            )
            .children(
                self.maintenance
                    .feedback
                    .get(&op)
                    .filter(|lines| !lines.is_empty())
                    .map(|_| self.maintenance_feedback(op, cx)),
            )
    }

    pub(super) fn render_help(&self, cx: &Context<Self>) -> [Div; 3] {
        use super::render::{settings_list_row, settings_row_list};
        use Operation::{Diagnostics, Doctor, LibraryCheck, Rebuild, Repair};
        use kit::ActionVariant::Outline;

        let library_idle = (!self.maintenance.library_busy(cx))
            .then_some(())
            .ok_or("Wait for the current library check or repair.");
        let repair_disabled = library_idle.err().or_else(|| {
            self.maintenance
                .repair_scopes
                .is_empty()
                .then_some("Choose at least one area to repair.")
        });
        let feed = self.state.read(cx).activity().read(cx);
        let repair = kit::stack()
            .items_stretch()
            .child(crate::ui::subheading(
                "settings-repair-heading",
                "Repair the library",
            ))
            .child(muted(
                "settings-repair-help",
                "Choose the areas to repair, then review what would change.",
                cx,
            ))
            .child(
                div()
                    .id("settings-repair-scopes")
                    .spoken(Role::Group, "Areas to repair")
                    .flex()
                    .flex_col()
                    .gap(kit::SPACE_2)
                    .children(RepairScope::ALL.map(|scope| {
                        kit::focus_target(
                            Checkbox::new(format!("settings-repair-scope-{}", scope.key()))
                                .label(scope.label())
                                .checked(self.maintenance.repair_scopes.contains(&scope))
                                .disabled(library_idle.is_err())
                                .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                                    if *checked {
                                        this.maintenance.repair_scopes.insert(scope);
                                    } else {
                                        this.maintenance.repair_scopes.remove(&scope);
                                    }
                                    cx.notify();
                                })),
                        )
                    })),
            )
            .child(kit::focus_target(
                self.maintenance_button(
                    Repair,
                    "Preview repair",
                    Outline,
                    repair_disabled,
                    cx,
                    |this, window, cx| {
                        let scopes = this
                            .maintenance
                            .repair_scopes
                            .iter()
                            .copied()
                            .collect::<Vec<_>>();
                        if !scopes.is_empty() {
                            this.request_maintenance(Request::Repair(scopes), window, cx);
                        }
                    },
                )
                .self_start(),
            ))
            .child(self.maintenance_feedback(Repair, cx))
            .when_some(feed.pending_removals_problem(), |repair, problem| {
                repair
                    .child(crate::ui::subheading(
                        "settings-cleanup-heading",
                        "Pending removals · Unknown",
                    ))
                    .child(kit::status_line(
                        "settings-cleanup-unreadable",
                        StatusKind::Attention,
                        problem.to_owned(),
                        cx,
                    ))
                    .child(
                        kit::text_action(
                            "settings-cleanup-refresh",
                            "Try again",
                            cx,
                            |view, _, cx| {
                                view.state
                                    .update(cx, |state, cx| state.refresh_activity(cx))
                            },
                        )
                        .accessibility_label("Try reading the pending removal list again"),
                    )
            })
            .when(feed.pending_removals().next().is_some(), |repair| {
                repair.child(crate::ui::subheading(
                    "settings-cleanup-heading",
                    format!("Pending removals · {}", feed.pending_removals().count()),
                ))
            })
            .children(
                feed.pending_removals()
                    .enumerate()
                    .map(|(index, item)| self.pending_removal_row(item, index, feed, cx)),
            )
            .children(
                self.maintenance
                    .cleanup_feedback
                    .as_ref()
                    .map(|(kind, words)| {
                        kit::status_without_wait_clock(
                            "settings-cleanup-result",
                            *kind,
                            words.clone(),
                            cx,
                        )
                    }),
            )
            .when_some(
                self.maintenance.cleanup_feedback_details.clone(),
                |repair, details| {
                    repair.child(kit::text_action(
                        "settings-cleanup-result-copy",
                        "Copy details",
                        cx,
                        move |_, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(details.clone()));
                        },
                    ))
                },
            );

        [
            settings_group(cx)
                .child(heading("settings-installation-group", "This installation"))
                .child(self.maintenance_row("Check this installation",
                    "Check settings, library, models, audio decoders and permissions.",
                    Doctor, self.maintenance_button(Doctor, "Check installation", Outline,
                        self.maintenance.is_busy(Doctor, cx).then_some("The installation check is running."),
                        cx, |this, _, cx| this.run_maintenance(Request::Doctor, cx)), cx)),
            settings_group(cx)
                .child(heading("settings-library-diagnostics-group", "The library"))
                .child(settings_row_list(cx)
                    .child(settings_list_row(false, cx).child(self.maintenance_row("Check the library",
                        "Look for unreadable entries, pending index changes, temporary files and unfinished deletions.",
                        LibraryCheck, self.maintenance_button(LibraryCheck, "Check library", Outline, library_idle.err(),
                            cx, |this, _, cx| this.run_maintenance(Request::LibraryCheck, cx)), cx)))
                    .child(settings_list_row(true, cx).child(repair))
                    .child(settings_list_row(true, cx).child(self.maintenance_row("Rebuild the search index",
                        "Read your saved meetings and people to rebuild search.",
                        Rebuild, self.maintenance_button(Rebuild, "Rebuild index", Outline, library_idle.err(),
                            cx, |this, window, cx| this.request_maintenance(Request::Rebuild, window, cx)), cx)))),
            settings_group(cx)
                .child(heading("settings-support-heading", "Support"))
                .child(muted("settings-diagnostics-help",
                    "Copy a redacted report for support. It contains counts and versions and omits meeting text, names and file paths.", cx))
                .child(self.maintenance_button(Diagnostics, "Copy diagnostics", Outline,
                    self.maintenance.is_busy(Diagnostics, cx).then_some("Diagnostics are being collected."),
                    cx, |this, _, cx| this.run_maintenance(Request::Diagnostics, cx)).self_start())
                .child(self.maintenance_feedback(Diagnostics, cx))
                .child(row()
                    .child(kit::text_action("settings-shortcuts", "Keyboard shortcuts", cx,
                        |_, window, cx| window.dispatch_action(Box::new(crate::menu::KeyboardShortcuts), cx)))
                    .child(kit::text_action("settings-diagnostics", "Open diagnostics", cx,
                        |_, window, cx| window.dispatch_action(Box::new(crate::menu::ShowDiagnostics), cx)))
                    .child(kit::text_action("settings-about", "About BroScribe", cx,
                        |_, window, cx| window.dispatch_action(Box::new(crate::menu::ShowAbout), cx)))
                    .child(kit::text_action("settings-licences", "Third-party licences", cx,
                        |_, window, cx| window.dispatch_action(Box::new(crate::menu::ShowLicences), cx)))),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn unreachable_agent_offers_start_and_refresh(cx: &mut gpui::TestAppContext) {
        use super::super::tests::{TestCli, settings_root_window_with};

        let dir = tempfile::tempdir().unwrap();
        let start = dir.path().join("start.log");
        let start_log = start.clone();
        let cli = TestCli::fake(move |req, _| {
            if req.full_joined().contains("daemon start") {
                std::fs::write(&start_log, b"")
                    .map_err(|e| crate::jobs::CliError::new("io", e.to_string()))?;
            }
            Ok(serde_json::json!({"observation": "unreachable"}))
        });
        let (_, view, visual) = settings_root_window_with(cx, dir.path(), Config::default(), cli);
        visual.simulate_resize(gpui::size(px(960.), px(1300.)));
        visual.update(|window, cx| {
            view.update(cx, |view, cx| {
                view.set_page(SettingsPage::General, window, cx);
                view.reload_agent_status(cx);
            });
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find(Operation::AgentStart.id())),
                ("Button", "Start agent")
            );
            assert_eq!(
                tree.read(tree.find(Operation::AgentStatus.id())),
                ("Button", "Refresh status")
            );
            assert_eq!(
                tree.read(tree.find("settings-agent-observation")).1,
                "BroScribe Agent could not be reached."
            );
        });
        kit::dialog_gate::click(visual, Operation::AgentStart.id(), Role::Button);
        assert!(start.is_file());
    }
}
