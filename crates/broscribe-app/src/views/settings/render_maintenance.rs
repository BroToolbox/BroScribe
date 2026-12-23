//! Cards for the operations exposed by Settings.

use broscribe_core::activity::{
    ActivityAction, ActivityConfirmation, ActivityItem, ActivityState, ActivityVerb,
};
use gpui::ClipboardItem;

use crate::i18n::{fmt_in, t_in};
use crate::jobs::activity::ActivityFeed;
use crate::ui::kit::Checkbox;
use crate::views::activity::{
    ActionFeedback, DiscardReview, cleanup_dismiss_kind, cleanup_result_details,
    confirm_cleanup_dismissal, generated_title, generated_title_in, pending_removal_label_in,
    pending_removal_title_in, pending_removal_words_in,
};

use super::maintenance::{AgentStatusSnapshot, Operation, RepairScope, Request};
use super::render::settings_group;
use super::*;

impl SettingsView {
    pub(super) fn maintenance_button(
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
        let locale = i18n::locale(cx);
        let feedback = self
            .maintenance
            .feedback
            .get(&op)
            .map(|report| report.render_in(locale, op))
            .unwrap_or_default();
        let scroll = op == Operation::Retention && !feedback.is_empty();
        let lines = feedback
            .into_iter()
            .enumerate()
            .map(|(index, (kind, words))| {
                kit::status_line((op.id(), index), kind, words, cx)
                    .debug_selector(move || format!("{}-feedback-{index}", op.id()))
            });
        let stack = if scroll {
            kit::stack().child(
                kit::scroll_y("settings-retention-result")
                    .track_scroll(&self.retention_result_scroll)
                    .text_region(t_in(locale, Key::MaintenanceRetentionResult))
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
        let locale = i18n::locale(cx);
        let id = item.id.clone();
        let details = feed.cleanup_details(&id).unwrap_or_default().to_owned();
        let target_name = feed.cleanup_target_name(&id);
        let generated = generated_title(item);
        let localized = generated.map(|title| generated_title_in(title, locale));
        // Only the dismissal action includes the meeting title in its verb.
        // Session names also prefix the original message, so keep that input raw.
        let action_name = target_name.map(|name| localized.as_deref().unwrap_or(name));
        let meeting_name = item
            .meeting
            .as_ref()
            .map(|m| localized.as_deref().unwrap_or(&m.title));
        let title = pending_removal_title_in(item, target_name, locale);
        let label = pending_removal_label_in(item, locale);
        let action_for = |action: &str, name: &str| {
            fmt_in(
                locale,
                Key::MaintenanceCleanupFor,
                &[("action", action), ("name", name)],
            )
        };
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
                let target_name = if dismiss {
                    action_name.or(meeting_name)
                } else {
                    action_name
                };
                let (button_id, verb, confirmation) = if dismiss {
                    let target = feed.cleanup_target(&id)?;
                    let kind = cleanup_dismiss_kind(item);
                    (
                        "settings-cleanup-dismiss-foreign",
                        kind.label_in(locale),
                        Some((
                            kind,
                            target.clone(),
                            target_name.map(str::to_owned),
                            feed.cleanup_interruption_warning(&id),
                            details.clone(),
                        )),
                    )
                } else if item.confirmation == Some(ActivityConfirmation::Discard) {
                    (
                        "settings-cleanup-retry",
                        t_in(locale, Key::ActivityActionReviewDiscard),
                        None,
                    )
                } else {
                    (
                        "settings-cleanup-retry",
                        t_in(locale, Key::CommonTryAgain),
                        None,
                    )
                };
                let action_label =
                    target_name.map_or_else(|| verb.to_owned(), |name| action_for(verb, name));
                let button_text = if dismiss {
                    verb.to_owned()
                } else {
                    action_label.clone()
                };
                let button = kit::design_button(
                    (button_id, index),
                    button_text,
                    kit::ActionStyle {
                        variant: kit::ActionVariant::Outline,
                        size: kit::ActionSize::Small,
                        ..Default::default()
                    },
                    cx,
                    move |view, window, cx| {
                        if let Some((kind, target, name, warning, details)) = &confirmation {
                            let (entity, id, action) =
                                (cx.weak_entity(), id.clone(), action.clone());
                            confirm_cleanup_dismissal(
                                (target, name.as_deref(), generated),
                                *kind,
                                *warning,
                                details.clone(),
                                window,
                                cx,
                                move |window, cx| {
                                    let _ = entity.update(cx, |view, cx| {
                                        view.retry_pending_removal(&id, &action, None, window, cx)
                                    });
                                },
                            );
                        } else {
                            view.retry_pending_removal(&id, &action, None, window, cx);
                        }
                    },
                );
                Some(
                    kit::disable_action(button, !enabled, cx).accessibility_label(
                        target_name.map_or_else(
                            || format!("{action_label}, {title}"),
                            |_| format!("{action_label}, {label}"),
                        ),
                    ),
                )
            });
        let folder = feed.cleanup_folder(&id).map(std::path::Path::to_path_buf);
        let copy_details = details.clone();
        let copy_action = t_in(locale, Key::CommonCopyDetails);
        let copy = kit::text_action(
            ("settings-cleanup-copy", index),
            copy_action,
            cx,
            move |_, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(copy_details.clone())),
        )
        .accessibility_label(action_name.map_or_else(
            || format!("{copy_action}, {title}"),
            |name| format!("{}, {label}", action_for(copy_action, name)),
        ));
        let show_folder = folder.map(|folder| {
            crate::views::removal_result::show_folder(
                ("settings-cleanup-show-folder", index),
                folder,
                cx,
            )
        });
        kit::stack()
            .items_stretch()
            .child(
                kit::status_without_wait_clock(
                    ("settings-cleanup-item", index),
                    if item.state == ActivityState::Queued && item.confirmation.is_none() {
                        StatusKind::Pending
                    } else {
                        StatusKind::Attention
                    },
                    pending_removal_words_in(item, target_name, locale),
                    cx,
                )
                .debug_selector(move || format!("settings-cleanup-item-{index}")),
            )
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
                    Ok(value) => ActionFeedback::Cleanup(value),
                    Err(error) => ActionFeedback::Failed(
                        if dismissing {
                            Key::FeedbackSettingsDismissRemoval
                        } else {
                            Key::FeedbackSettingsRetryDeletion
                        },
                        error,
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
            .child(super::search::section_heading(
                "settings-agent-heading",
                t_in(locale, Key::SettingsAgentHeading),
                cx,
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

    pub(super) fn render_uncalibrated_me_content(&self, cx: &Context<Self>) -> Div {
        let locale = i18n::locale(cx);
        let config = self.state.read(cx).config();
        let enabled = config.allow_uncalibrated_me_suggestions();
        kit::stack()
            .w_full()
            .child(kit::field_row(
                "settings-me-suggestions-title",
                t_in(locale, Key::MaintenanceMeTitle),
                Some((
                    "settings-me-suggestions-help".into(),
                    t_in(locale, Key::MaintenanceMeHelp).into(),
                )),
                self.use_vertical_fields(cx),
                |label| {
                    Switch::new("settings-me-suggestions")
                        .small()
                        .accessibility_label(label)
                        .checked(enabled)
                        .disabled(self.saving.contains("uncalibrated-me"))
                        .on_change(cx.listener(|this, checked: &bool, _, cx| {
                            this.set_uncalibrated_me(*checked, cx)
                        }))
                },
                cx,
            ))
            .child(muted(
                "settings-me-suggestions-state",
                if enabled {
                    t_in(locale, Key::MaintenanceMeOn)
                } else {
                    t_in(locale, Key::MaintenanceMeOff)
                },
                cx,
            ))
            .children(self.setting_notice("uncalibrated-me", cx))
    }

    pub(super) fn render_recheck_content(&self, cx: &Context<Self>) -> Div {
        let locale = i18n::locale(cx);
        let operation = Operation::Recheck;
        self.maintenance_row_stacked(
            t_in(locale, Key::MaintenanceRecheck),
            t_in(locale, Key::MaintenanceRecheckHelp),
            operation,
            self.maintenance_button(
                operation,
                t_in(locale, Key::MaintenancePreviewChanges),
                kit::ActionVariant::Primary,
                self.maintenance
                    .is_busy(operation, cx)
                    .then_some(t_in(locale, Key::MaintenanceRecheckBusy)),
                cx,
                |this, window, cx| this.request_maintenance(Request::Recheck, window, cx),
            ),
            cx,
        )
    }

    fn maintenance_row_stacked(
        &self,
        title: &'static str,
        help: &'static str,
        op: Operation,
        button: Button,
        cx: &Context<Self>,
    ) -> Div {
        kit::stack()
            .w_full()
            .child(heading(format!("{}-heading", op.id()), title))
            .child(muted(format!("{}-help", op.id()), help, cx))
            .child(kit::focus_target(button.self_start()))
            .child(self.maintenance_feedback(op, cx))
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

    pub(super) fn maintenance_card(
        &self,
        title: &'static str,
        help: &'static str,
        op: Operation,
        button: Button,
        cx: &Context<Self>,
    ) -> Div {
        settings_group(cx).child(self.maintenance_row_stacked(title, help, op, button, cx))
    }

    fn maintenance_row(
        &self,
        title: &'static str,
        help: &'static str,
        op: Operation,
        button: Button,
        cx: &Context<Self>,
    ) -> Div {
        let stacked = self.use_vertical_fields(cx);
        let controls = if stacked {
            kit::stack().items_start().gap(kit::CONTROL_GAP)
        } else {
            row()
        };
        kit::stack()
            .items_stretch()
            .child(
                controls
                    .child(
                        kit::stack()
                            .gap(kit::SPACE_HALF)
                            .when_else(
                                stacked,
                                |el| el.w_full(),
                                |el| el.flex_1().min_w(gpui::rems(11.)),
                            )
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
                    .map(|_| self.maintenance_feedback(op, cx)),
            )
    }

    pub(super) fn render_help(&self, cx: &Context<Self>) -> [Div; 3] {
        use super::render::{settings_list_row, settings_row_list};
        use Operation::{Diagnostics, Doctor, LibraryCheck, Rebuild, Repair};
        use kit::ActionVariant::Outline;

        let locale = i18n::locale(cx);
        let library_idle = (!self.maintenance.library_busy(cx))
            .then_some(())
            .ok_or(t_in(locale, Key::MaintenanceLibraryBusy));
        let repair_disabled = library_idle.err().or_else(|| {
            self.maintenance
                .repair_scopes
                .is_empty()
                .then_some(t_in(locale, Key::MaintenanceRepairEmpty))
        });
        let feed = self.state.read(cx).activity().read(cx);
        let repair = kit::stack()
            .items_stretch()
            .child(crate::ui::subheading(
                "settings-repair-heading",
                t_in(locale, Key::MaintenanceRepair),
            ))
            .child(muted(
                "settings-repair-help",
                t_in(locale, Key::MaintenanceRepairHelp),
                cx,
            ))
            .child(
                div()
                    .id("settings-repair-scopes")
                    .spoken(Role::Group, t_in(locale, Key::MaintenanceRepairScopes))
                    .flex()
                    .flex_col()
                    .gap(kit::SPACE_2)
                    .children(RepairScope::ALL.map(|scope| {
                        kit::focus_target(
                            Checkbox::new(format!("settings-repair-scope-{}", scope.key()))
                                .label(scope.label_in(locale))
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
                    t_in(locale, Key::MaintenancePreviewRepair),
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
            .when_some(
                feed.pending_removals_problem_in(locale),
                |repair, problem| {
                    repair
                        .child(crate::ui::subheading(
                            "settings-cleanup-heading",
                            t_in(locale, Key::MaintenancePendingUnknown),
                        ))
                        .child(kit::status_line(
                            "settings-cleanup-unreadable",
                            StatusKind::Attention,
                            problem,
                            cx,
                        ))
                        .child(
                            kit::text_action(
                                "settings-cleanup-refresh",
                                t_in(locale, Key::CommonTryAgain),
                                cx,
                                |view, _, cx| {
                                    view.state
                                        .update(cx, |state, cx| state.refresh_activity(cx))
                                },
                            )
                            .accessibility_label(t_in(locale, Key::MaintenancePendingRetry)),
                        )
                },
            )
            .when(feed.pending_removals().next().is_some(), |repair| {
                repair.child(crate::ui::subheading(
                    "settings-cleanup-heading",
                    fmt_in(
                        locale,
                        Key::MaintenancePending,
                        &[(
                            "count",
                            &crate::ui::format::integer_in(locale, feed.pending_removals().count()),
                        )],
                    ),
                ))
            })
            .children(
                feed.pending_removals()
                    .enumerate()
                    .map(|(index, item)| self.pending_removal_row(item, index, feed, cx)),
            )
            .children(self.maintenance.cleanup_feedback.as_ref().map(|line| {
                let (kind, words) = line.render_in(locale);
                kit::status_without_wait_clock("settings-cleanup-result", kind, words, cx)
            }))
            .when_some(
                self.maintenance.cleanup_feedback_details.clone(),
                |repair, details| {
                    repair.child(kit::text_action(
                        "settings-cleanup-result-copy",
                        t_in(locale, Key::CommonCopyDetails),
                        cx,
                        move |_, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(details.clone()));
                        },
                    ))
                },
            );

        [
            settings_group(cx)
                .child(heading(
                    "settings-installation-group",
                    t_in(locale, Key::MaintenanceInstallation),
                ))
                .child(
                    self.maintenance_row(
                        t_in(locale, Key::MaintenanceDoctor),
                        t_in(locale, Key::MaintenanceDoctorHelp),
                        Doctor,
                        self.maintenance_button(
                            Doctor,
                            t_in(locale, Key::MaintenanceDoctorButton),
                            Outline,
                            self.maintenance
                                .is_busy(Doctor, cx)
                                .then_some(t_in(locale, Key::MaintenanceDoctorBusy)),
                            cx,
                            |this, _, cx| this.run_maintenance(Request::Doctor, cx),
                        ),
                        cx,
                    ),
                ),
            settings_group(cx)
                .child(heading(
                    "settings-library-diagnostics-group",
                    t_in(locale, Key::MaintenanceLibrary),
                ))
                .child(
                    settings_row_list(cx)
                        .child(settings_list_row(false, cx).child(self.maintenance_row(
                            t_in(locale, Key::MaintenanceCheck),
                            t_in(locale, Key::MaintenanceCheckHelp),
                            LibraryCheck,
                            self.maintenance_button(
                                LibraryCheck,
                                t_in(locale, Key::MaintenanceCheckButton),
                                Outline,
                                library_idle.err(),
                                cx,
                                |this, _, cx| this.run_maintenance(Request::LibraryCheck, cx),
                            ),
                            cx,
                        )))
                        .child(settings_list_row(true, cx).child(repair))
                        .child(settings_list_row(true, cx).child(self.maintenance_row(
                            t_in(locale, Key::MaintenanceRebuild),
                            t_in(locale, Key::MaintenanceRebuildHelp),
                            Rebuild,
                            self.maintenance_button(
                                Rebuild,
                                t_in(locale, Key::LibraryIndexRebuild),
                                Outline,
                                library_idle.err(),
                                cx,
                                |this, window, cx| {
                                    this.request_maintenance(Request::Rebuild, window, cx)
                                },
                            ),
                            cx,
                        ))),
                ),
            settings_group(cx)
                .child(super::search::section_heading(
                    "settings-support-heading",
                    t_in(locale, Key::MaintenanceSupport),
                    cx,
                ))
                .child(muted(
                    "settings-diagnostics-help",
                    t_in(locale, Key::MaintenanceDiagnosticsHelp),
                    cx,
                ))
                .child(
                    self.maintenance_button(
                        Diagnostics,
                        t_in(locale, Key::AboutCopyDiagnostics),
                        Outline,
                        self.maintenance
                            .is_busy(Diagnostics, cx)
                            .then_some(t_in(locale, Key::MaintenanceDiagnosticsBusy)),
                        cx,
                        |this, _, cx| this.run_maintenance(Request::Diagnostics, cx),
                    )
                    .self_start(),
                )
                .child(self.maintenance_feedback(Diagnostics, cx))
                .child(row().child(kit::text_action(
                    "settings-shortcuts",
                    t_in(locale, Key::ShortcutsDialogTitle),
                    cx,
                    |_, window, cx| {
                        window.dispatch_action(Box::new(crate::menu::KeyboardShortcuts), cx)
                    },
                ))),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn maintenance_about_actions_follow_locale_at_largest(cx: &mut gpui::TestAppContext) {
        use super::super::tests::{draw_twice, settings_root_window_with, synthetic_cli};

        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.appearance.reading_size = ReadingSize::Largest;
        let (_, view, visual) =
            settings_root_window_with(cx, dir.path(), config, synthetic_cli(dir.path()));
        kit::resize(visual, 880., 900.);
        kit::use_text_size(visual, ReadingSize::Largest);
        view.update_in(visual, |view, window, cx| {
            view.set_page(SettingsPage::About, window, cx);
        });
        for locale in [Locale::PtBr, Locale::FrFr, Locale::EnUs] {
            visual.update(|window, cx| {
                i18n::apply_locale(locale, cx);
                view.read(cx).page_scroll.scroll_to_top_of_item(4);
                window.refresh();
            });
            visual.run_until_parked();
            draw_twice(visual);
            visual.update(|window, cx| {
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                assert_eq!(
                    tree.read(tree.find("settings-repair-scopes")).1,
                    t_in(locale, Key::MaintenanceRepairScopes)
                );
                for (op, key) in [
                    (Operation::LibraryCheck, Key::MaintenanceCheckButton),
                    (Operation::Repair, Key::MaintenancePreviewRepair),
                    (Operation::Rebuild, Key::LibraryIndexRebuild),
                ] {
                    assert_eq!(tree.read(tree.find(op.id())), ("Button", t_in(locale, key)));
                }
            });
            let pane = visual.debug_bounds("settings-page-content").unwrap();
            for op in [
                Operation::LibraryCheck,
                Operation::Repair,
                Operation::Rebuild,
            ] {
                let button = visual.debug_bounds(op.id()).unwrap();
                assert!(
                    button.left() >= pane.left() && button.right() <= pane.right(),
                    "{op:?} outside pane at {locale:?}: {button:?}, {pane:?}"
                );
            }
        }
    }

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
