//! Dispatch only actions the current row authorizes, through existing owners.

use std::ffi::OsString;

use broscribe_core::MeetingId;
use broscribe_core::activity::{
    ActivityAction, ActivityItem, ActivityKind, ActivityVerb, SCHEDULED_STORAGE_ROW,
    UNREADABLE_CLEANUP_LIST_ROW, UNREADABLE_QUEUE_ROW,
};
use broscribe_core::cleanup::Target;
use gpui::component::WindowExt as _;
use gpui::{App, Context, Window};

use broscribe_core::queue::{JobId, JobState, Queue};
use broscribe_platform_native::NativePlatform;
use chrono::{DateTime, FixedOffset};

use crate::jobs::{ChildKind, CliError, core_user_text, failure_text};
use crate::state::{AppEvent, Route, SettingsPage};
use crate::ui::kit;
use crate::views::setup::ModelDownloads;

use super::{ActivityToolbar, model};

const DIALOG_BLOCKED_RETRY: &str = "Close the open dialog, then try again.";

fn on_activity_page(view: &ActivityToolbar, cx: &App) -> bool {
    matches!(view.state.read(cx).route(), Route::Activity)
}

fn same_activity_visit(view: &ActivityToolbar, visit: u64, cx: &App) -> bool {
    on_activity_page(view, cx) && view.state.read(cx).route_visit() == visit
}

fn same_activity_surface(
    view: &ActivityToolbar,
    opened_from_page: bool,
    visit: u64,
    cx: &App,
) -> bool {
    if opened_from_page {
        same_activity_visit(view, visit, cx)
    } else {
        !on_activity_page(view, cx)
    }
}

fn dialog_is_open(window: &mut Window, cx: &mut App) -> bool {
    window.root::<gpui::component::Root>().flatten().is_some() && window.has_active_dialog(cx)
}

fn dismiss_popover_if_open(
    view: &ActivityToolbar,
    opened_from_page: bool,
    window: &mut Window,
    cx: &mut Context<ActivityToolbar>,
) {
    if !opened_from_page && view.popover.is_open(cx) {
        view.popover.dismiss(window, cx);
    }
}

fn focus_after_action(
    view: &ActivityToolbar,
    opened_from_page: bool,
    visit: u64,
    window: &mut Window,
    cx: &mut App,
) {
    if dialog_is_open(window, cx) {
        return;
    }
    if opened_from_page {
        if same_activity_visit(view, visit, cx) {
            view.page_focus.focus(window, cx);
        }
    } else if !on_activity_page(view, cx) && view.popover.is_open(cx) {
        view.close_focus.focus(window, cx);
    }
}

fn reopen_or_focus_after_confirm(
    view: &ActivityToolbar,
    opened_from_page: bool,
    visit: u64,
    window: &mut Window,
    cx: &mut Context<ActivityToolbar>,
) {
    if dialog_is_open(window, cx) {
        return;
    }
    if opened_from_page {
        if same_activity_visit(view, visit, cx) {
            view.page_focus.focus(window, cx);
        }
    } else if !on_activity_page(view, cx) {
        if !view.popover.is_open(cx) {
            view.popover.toggle(window, cx);
        }
        view.close_focus.focus(window, cx);
    }
}

#[derive(Clone)]
pub(super) enum Operation {
    Item(ActivityAction),
    ShowImport,
    OpenModels,
    OpenMeeting(MeetingId),
    /// Open the library folder (older-recordings notice) or reveal a retained folder.
    ShowFolder,
    /// A pending removal's items with their paths, to the clipboard.
    CopyDetails,
    Dismiss(String),
}

pub(super) fn activate(
    view: &mut ActivityToolbar,
    job_id: &str,
    operation: &Operation,
    window: &mut Window,
    cx: &mut Context<ActivityToolbar>,
) {
    let Some(row) = model::rows(view, cx)
        .into_iter()
        .find(|row| row.item.id == job_id)
    else {
        return;
    };
    let item = &row.item;
    if matches!(operation, Operation::Item(action) if action.command.is_some() && action.verb != ActivityVerb::Open)
        && view
            .state
            .read(cx)
            .activity()
            .read(cx)
            .command_status(item)
            .is_some()
    {
        return;
    }
    view.feedback = None;
    view.feedback_details = None;
    view.keep_open_for_removal = false;
    match operation {
        Operation::Item(action) if item.actions.contains(action) => {
            activate_item(view, item, action, window, cx);
        }
        Operation::ShowImport if row.show_import => {
            dismiss_popover_if_open(view, on_activity_page(view, cx), window, cx);
            let target = window.window_handle().window_id();
            view.state.update(cx, |state, cx| {
                state.navigate(Route::Meetings, cx);
                cx.emit(AppEvent::FocusImports(target));
            });
        }
        Operation::OpenModels if row.can_open_models() => open_models(view, window, cx),
        Operation::OpenMeeting(id) if item.related_meetings.contains(id) => {
            open_meeting(view, id, window, cx)
        }
        Operation::ShowFolder => {
            let folder = view
                .state
                .read(cx)
                .activity()
                .read(cx)
                .cleanup_folder(job_id)
                .map(std::path::Path::to_path_buf);
            if let Some(folder) = folder {
                if job_id == broscribe_core::ledger::older::ROW {
                    crate::views::export::open_folder(&folder, cx);
                } else {
                    crate::views::export::reveal_file(&folder, cx);
                }
            }
        }
        Operation::CopyDetails => {
            let details = {
                let feed = view.state.read(cx).activity().read(cx);
                feed.cleanup_details(job_id)
                    .or_else(|| {
                        feed.job_failure_details(job_id)
                            .map(|details| details.text.as_str())
                    })
                    .map(str::to_owned)
            };
            if let Some(details) = details {
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(details));
            }
        }
        Operation::Dismiss(attempt) if row.dismissible() && *attempt == row.failure_attempt() => {
            view.state.update(cx, |state, cx| {
                state.dismiss_job_failure(job_id.to_owned(), attempt.clone(), cx)
            });
            // If a live transient failure event arrived before the queue
            // snapshot loaded, best-effort persist its dismissal on disk too
            // without blocking or erroring on non-dismissible/other-profile rows.
            if !row.from_queue
                && attempt.starts_with("queue:")
                && let Ok(parsed_id) = JobId::parse(job_id)
            {
                let state = view.state.clone();
                let library = state.read(cx).library().clone();
                let expected = attempt.clone();
                let write = cx.background_executor().spawn(async move {
                    if let Ok(Some(queue)) = Queue::open_existing(library.root()) {
                        let _ = library.write(|tx| {
                            queue.dismiss_failed(
                                tx,
                                &parsed_id,
                                Some(&expected),
                                &*NativePlatform::process_probe(),
                            )
                        });
                    }
                });
                cx.spawn(async move |_, cx| {
                    write.await;
                    state.update(cx, |state, cx| state.refresh_activity(cx));
                })
                .detach();
            }
            // If other rows survive, return to a stable point in the dialog or page.
            // If this was the last one in the popover, hide() restores shell focus.
            let visit = view.state.read(cx).route_visit();
            focus_after_action(view, on_activity_page(view, cx), visit, window, cx);
        }
        _ => {}
    }
    cx.notify();
}

fn activate_item(
    view: &mut ActivityToolbar,
    item: &ActivityItem,
    action: &ActivityAction,
    window: &mut Window,
    cx: &mut Context<ActivityToolbar>,
) {
    if action.verb == ActivityVerb::Open {
        if let Some(meeting) = &item.meeting {
            open_meeting(view, &meeting.id, window, cx);
        }
    } else if action.verb == ActivityVerb::Dismiss {
        if let Ok(parsed_id) = JobId::parse(&item.id) {
            let attempt = action
                .command
                .as_deref()
                .and_then(|args| {
                    args.windows(2)
                        .find_map(|pair| (pair[0] == "--attempt").then(|| pair[1].clone()))
                })
                .or_else(|| item.failure_attempt.clone());
            dismiss_queue_job(view, item, action, parsed_id, attempt, window, cx);
        } else {
            let attempt = model::failure_attempt(item);
            let opened_from_page = on_activity_page(view, cx);
            let visit = view.state.read(cx).route_visit();
            view.state.update(cx, |state, cx| {
                state.dismiss_job_failure(item.id.clone(), attempt, cx)
            });
            focus_after_action(view, opened_from_page, visit, window, cx);
        }
    } else if action.verb == ActivityVerb::Discard {
        let (name, frozen) = {
            let feed = view.state.read(cx).activity().read(cx);
            let details = feed.job_failure_details(&item.id);
            let name = details
                .and_then(|d| d.discard_name.clone())
                .or_else(|| item.meeting.as_ref().map(|m| m.title.clone()))
                .or_else(|| item.target.clone());
            let frozen = details.and_then(|d| d.frozen_journal_folder.clone());
            (name, frozen)
        };
        let opened_from_page = on_activity_page(view, cx);
        let visit = view.state.read(cx).route_visit();
        let entity = cx.weak_entity();
        let cancel_entity = entity.clone();
        let cancel_request = (item.id.clone(), action.clone());
        let (item, action) = (item.clone(), action.clone());
        if dialog_is_open(window, cx) {
            view.feedback = Some((kit::StatusKind::Attention, DIALOG_BLOCKED_RETRY.into()));
            cx.notify();
            return;
        }
        dismiss_popover_if_open(view, opened_from_page, window, cx);
        if !confirm_recording_discard(
            name.as_deref(),
            frozen.as_deref(),
            window,
            cx,
            restore_cleanup_action(
                cancel_entity,
                cancel_request.0,
                cancel_request.1,
                opened_from_page,
                visit,
            ),
            move |window: &mut Window, cx: &mut App| {
                let (entity, item, action) = (entity.clone(), item.clone(), action.clone());
                window.defer(cx, move |window, cx| {
                    let _ = entity.update(cx, |view, cx| {
                        let still_available = {
                            let rows = model::rows(view, cx);
                            let feed = view.state.read(cx).activity().read(cx);
                            rows.iter().any(|row| {
                                row.item.id == item.id
                                    && row.item.failure_attempt == item.failure_attempt
                                    && row.item.actions.contains(&action)
                                    && feed.command_status(&row.item).is_none()
                            })
                        };
                        if !still_available {
                            view.feedback = Some((
                                kit::StatusKind::Failed,
                                "This recording changed while the confirmation was open.".into(),
                            ));
                            view.keep_open_for_removal = true;
                            view.state
                                .update(cx, |state, cx| state.refresh_activity(cx));
                            reopen_or_focus_after_confirm(
                                view,
                                opened_from_page,
                                visit,
                                window,
                                cx,
                            );
                            cx.notify();
                            return;
                        }
                        if let Some(command) = &action.command {
                            let mut confirmed_command = command.clone();
                            if !confirmed_command.iter().any(|arg| arg == "--yes") {
                                confirmed_command.push("--yes".into());
                            }
                            if run_cli(view, &item, &action, &confirmed_command, window, cx) {
                                reopen_or_focus_after_confirm(
                                    view,
                                    opened_from_page,
                                    visit,
                                    window,
                                    cx,
                                );
                            }
                        }
                    });
                });
            },
        ) {
            view.feedback = Some((kit::StatusKind::Attention, DIALOG_BLOCKED_RETRY.into()));
            cx.notify();
        }
    } else if action.dismisses_foreign_cleanup() || action.keeps_discard() {
        let feed = view.state.read(cx).activity().read(cx);
        let Some(target) = feed.cleanup_target(&item.id) else {
            return;
        };
        let target = target.clone();
        let warning = feed.cleanup_interruption_warning(&item.id);
        let details = feed
            .cleanup_details(&item.id)
            .unwrap_or_default()
            .to_owned();
        let name = feed
            .cleanup_target_name(&item.id)
            .or_else(|| item.meeting.as_ref().map(|meeting| meeting.title.as_str()))
            .map(str::to_owned);
        let kind = super::cleanup_dismiss_kind(item);
        let opened_from_page = on_activity_page(view, cx);
        let visit = view.state.read(cx).route_visit();
        let entity = cx.weak_entity();
        let cancel_entity = entity.clone();
        let cancel_request = (item.id.clone(), action.clone());
        let (item, action) = (item.clone(), action.clone());
        if dialog_is_open(window, cx) {
            view.feedback = Some((kit::StatusKind::Attention, DIALOG_BLOCKED_RETRY.into()));
            cx.notify();
            return;
        }
        dismiss_popover_if_open(view, opened_from_page, window, cx);
        if !confirm_cleanup_dismissal_with_actions(
            (&target, name.as_deref()),
            kind,
            warning,
            details,
            window,
            cx,
            (
                restore_cleanup_action(
                    cancel_entity,
                    cancel_request.0,
                    cancel_request.1,
                    opened_from_page,
                    visit,
                ),
                move |window: &mut Window, cx: &mut App| {
                    let (entity, item, action) = (entity.clone(), item.clone(), action.clone());
                    // Reopen Activity (or focus page) after the dialog closes so feedback remains visible.
                    window.defer(cx, move |window, cx| {
                        let _ = entity.update(cx, |view, cx| {
                            if let Some(command) = &action.command
                                && run_cli(view, &item, &action, command, window, cx)
                            {
                                reopen_or_focus_after_confirm(
                                    view,
                                    opened_from_page,
                                    visit,
                                    window,
                                    cx,
                                );
                            }
                        });
                    });
                },
            ),
        ) {
            view.feedback = Some((kit::StatusKind::Attention, DIALOG_BLOCKED_RETRY.into()));
            cx.notify();
        }
    } else if let Some(command) = &action.command {
        let opened_from_page = on_activity_page(view, cx);
        let visit = view.state.read(cx).route_visit();
        if run_cli(view, item, action, command, window, cx) {
            focus_after_action(view, opened_from_page, visit, window, cx);
        }
    } else if matches!(
        item.id.as_str(),
        UNREADABLE_CLEANUP_LIST_ROW | UNREADABLE_QUEUE_ROW
    ) && action.verb == ActivityVerb::Retry
    {
        let opened_from_page = on_activity_page(view, cx);
        let visit = view.state.read(cx).route_visit();
        view.state
            .update(cx, |state, cx| state.refresh_activity(cx));
        focus_after_action(view, opened_from_page, visit, window, cx);
    } else if item.kind == ActivityKind::Import {
        let import_run_id = item
            .id
            .strip_prefix("import-sheet:")
            .and_then(|id| id.parse().ok())
            .or_else(|| {
                let path = item.import_path.as_ref()?;
                view.imports
                    .read(cx)
                    .summary_runs()
                    .filter(|run| &run.path == path)
                    .map(|run| run.id)
                    .max()
            });
        if let Some(id) = import_run_id {
            let opened_from_page = on_activity_page(view, cx);
            let visit = view.state.read(cx).route_visit();
            if action.verb == ActivityVerb::Cancel {
                view.imports
                    .update(cx, |imports, cx| imports.cancel_waiting(Some(id), cx));
                focus_after_action(view, opened_from_page, visit, window, cx);
            } else if action.verb == ActivityVerb::Retry
                && view
                    .state
                    .update(cx, |state, cx| state.retry_import(id, &view.imports, cx))
            {
                focus_after_action(view, opened_from_page, visit, window, cx);
            }
        }
    } else if item.kind == ActivityKind::ModelDownload {
        let opened_from_page = on_activity_page(view, cx);
        let visit = view.state.read(cx).route_visit();
        if item.id.starts_with("setup-model-download:") && action.verb == ActivityVerb::Cancel {
            let downloads = view.state.read(cx).model_downloads().clone();
            downloads.update(cx, ModelDownloads::cancel);
            focus_after_action(view, opened_from_page, visit, window, cx);
        } else {
            let command = view
                .state
                .read(cx)
                .activity()
                .read(cx)
                .download_action(&item.id, action.verb);
            if command.is_some_and(|run| run(cx)) {
                focus_after_action(view, opened_from_page, visit, window, cx);
            } else if action.verb == ActivityVerb::Retry {
                open_models(view, window, cx);
            }
        }
    }
}

fn restore_cleanup_action(
    entity: gpui::WeakEntity<ActivityToolbar>,
    id: String,
    action: ActivityAction,
    opened_from_page: bool,
    visit: u64,
) -> impl Fn(&mut Window, &mut App) + Clone {
    move |window, cx| {
        let (entity, id, action) = (entity.clone(), id.clone(), action.clone());
        window.defer(cx, move |window, cx| {
            let _ = entity.update(cx, |view, cx| {
                if dialog_is_open(window, cx) {
                    return;
                }
                if opened_from_page && !same_activity_visit(view, visit, cx) {
                    return;
                }
                let rows = model::rows(view, cx);
                if !opened_from_page && (rows.is_empty() || on_activity_page(view, cx)) {
                    return;
                }
                let feed = view.state.read(cx).activity().read(cx);
                let still_available = rows.iter().any(|row| {
                    row.item.id == id
                        && row.item.actions.contains(&action)
                        && feed.command_status(&row.item).is_none()
                });
                let handles = if action.verb == ActivityVerb::Retry {
                    &view.discard_review_focus
                } else {
                    &view.dismissal_focus
                };
                let fallback = if opened_from_page {
                    &view.page_focus
                } else {
                    &view.close_focus
                };
                let focus = handles
                    .get(&id)
                    .filter(|_| still_available)
                    .unwrap_or(fallback)
                    .clone();
                if !opened_from_page && !view.popover.is_open(cx) {
                    view.popover.toggle(window, cx);
                }
                focus.focus(window, cx);
            });
        });
    }
}

fn open_meeting(
    view: &mut ActivityToolbar,
    id: &MeetingId,
    window: &mut Window,
    cx: &mut Context<ActivityToolbar>,
) {
    dismiss_popover_if_open(view, on_activity_page(view, cx), window, cx);
    view.state
        .update(cx, |state, cx| state.open_meeting(id.clone(), cx));
}

fn open_models(view: &ActivityToolbar, window: &mut Window, cx: &mut App) {
    if !on_activity_page(view, cx) && view.popover.is_open(cx) {
        view.popover.dismiss(window, cx);
    }
    view.state.update(cx, |_, cx| {
        cx.emit(AppEvent::OpenSettings(Some(SettingsPage::Transcription)));
    });
}

fn run_cli(
    view: &mut ActivityToolbar,
    item: &ActivityItem,
    action: &ActivityAction,
    command: &[String],
    window: &Window,
    cx: &mut Context<ActivityToolbar>,
) -> bool {
    let opened_from_page = on_activity_page(view, cx);
    let state = view.state.clone();
    let app = state.read(cx);
    let visit = app.route_visit();
    let cli = app.cli().clone();
    let library = app.library().clone();
    let feed = app.activity().clone();
    if !feed.update(cx, |feed, cx| feed.begin_command(item, action, cx)) {
        return false;
    }
    let verb = action.verb;
    let removal_request = item.id.starts_with(model::CLEANUP_ROW);
    let older_notice = item.id == broscribe_core::ledger::older::ROW;
    let discarding_recording = verb == ActivityVerb::Discard;
    let dismissing_removal = removal_request && verb == ActivityVerb::Cancel;
    let dismissing_receipt =
        (item.id == SCHEDULED_STORAGE_ROW || older_notice) && verb == ActivityVerb::Cancel;
    // Keep feedback visible when the last row disappears.
    view.keep_open_for_removal = removal_request || dismissing_receipt || discarding_recording;
    let args: Vec<OsString> = command.iter().map(OsString::from).collect();
    let instructions = command.iter().any(|arg| arg == "--instructions-stdin");
    let job_id = item.id.clone();
    let target = job_id.clone();
    let started_at = item.started_at;
    let (item, action, command) = (item.clone(), action.clone(), command.to_vec());
    let request = cli.spawn(cx.background_executor(), {
        let runner = cli.clone();
        async move {
            if instructions {
                // The command contract only carries a stdin flag. Re-read
                // the same attempt's instructions from its private record.
                let stdin = saved_instructions(&library, &target, started_at)?;
                runner.run_blocking_stdin(&args, ChildKind::Command, stdin)
            } else {
                runner.run_blocking(&args, ChildKind::Command)
            }
        }
    });
    cx.spawn_in(window, async move |view, cx| {
        let result = request.await;
        let discard = result.as_ref().ok().and_then(|value| {
            feed.read_with(cx, |feed, _| {
                DiscardReview::from_retry(value, feed, &job_id, &command)
            })
        });
        let allow_confirm_prompt = view
            .read_with(cx, |view, cx| {
                same_activity_surface(view, opened_from_page, visit, cx)
            })
            .unwrap_or(false);
        let confirm = if allow_confirm_prompt {
            discard.is_some()
                || result.as_ref().is_ok_and(|value| {
                    state.update(cx, |state, cx| {
                        state.open_cleanup_retry_confirmation_for_visit(
                            value,
                            opened_from_page.then_some(visit),
                            cx,
                        )
                    })
                })
        } else {
            false
        };
        let suppressed_confirm = !allow_confirm_prompt
            && (discard.is_some()
                || result
                    .as_ref()
                    .is_ok_and(crate::state::AppState::is_cleanup_retry_confirmation));
        feed.update(cx, |feed, cx| {
            feed.finish_command(
                &job_id,
                result.is_ok() && !confirm && !suppressed_confirm,
                cx,
            )
        });
        if suppressed_confirm {
            state.update(cx, |state, cx| state.refresh_activity(cx));
            return;
        }
        if result.is_ok() && !confirm {
            state.update(cx, |state, cx| {
                if dismissing_receipt {
                    state.refresh_activity(cx);
                } else {
                    state.kick_jobs(cx);
                }
            });
        }
        let _ = view.update_in(cx, |view, window, cx| {
            if confirm {
                if let Some(review) = discard {
                    if dialog_is_open(window, cx) {
                        if same_activity_surface(view, opened_from_page, visit, cx) {
                            view.feedback =
                                Some((kit::StatusKind::Attention, DIALOG_BLOCKED_RETRY.into()));
                            cx.notify();
                        }
                        return;
                    }
                    dismiss_popover_if_open(view, opened_from_page, window, cx);
                    let entity = cx.weak_entity();
                    let shown = review.open_with_cancel(
                        window,
                        cx,
                        restore_cleanup_action(
                            entity.clone(),
                            job_id,
                            action.clone(),
                            opened_from_page,
                            visit,
                        ),
                        move |command, window, cx| {
                            let _ = entity.update(cx, |view, cx| {
                                if run_cli(view, &item, &action, &command, window, cx) {
                                    reopen_or_focus_after_confirm(
                                        view,
                                        opened_from_page,
                                        visit,
                                        window,
                                        cx,
                                    );
                                }
                            });
                        },
                    );
                    if !shown && same_activity_surface(view, opened_from_page, visit, cx) {
                        view.feedback =
                            Some((kit::StatusKind::Attention, DIALOG_BLOCKED_RETRY.into()));
                        cx.notify();
                    }
                } else {
                    dismiss_popover_if_open(view, opened_from_page, window, cx);
                }
                return;
            }
            if !same_activity_surface(view, opened_from_page, visit, cx) {
                return;
            }
            view.feedback_details = result.as_ref().ok().and_then(cleanup_result_details);
            view.feedback = Some(match result {
                // A pending removal's Try again ran the operation itself:
                // say how it ended, from its result.
                Ok(value) if removal_request || dismissing_receipt => cleanup_feedback(&value),
                Ok(value) if discarding_recording => discard_recording_feedback(&value),
                Ok(_) if verb == ActivityVerb::Retry => {
                    (kit::StatusKind::Done, "Retry requested.".into())
                }
                Ok(_) => (kit::StatusKind::Done, "Cancellation requested.".into()),
                Err(error) => {
                    let what = if older_notice {
                        "Couldn't dismiss the older recordings notice."
                    } else if dismissing_receipt {
                        "Couldn't dismiss the Storage rule receipt."
                    } else if dismissing_removal {
                        "Couldn't dismiss the removal request."
                    } else if discarding_recording {
                        "Couldn't discard the recording."
                    } else if verb == ActivityVerb::Retry {
                        "Couldn't try the background job again."
                    } else {
                        "Couldn't cancel the background job."
                    };
                    (
                        kit::StatusKind::Failed,
                        crate::jobs::failure_text(what, &error.user_text(), ""),
                    )
                }
            });
            cx.notify();
        });
    })
    .detach();
    true
}

fn dismiss_queue_job(
    view: &mut ActivityToolbar,
    item: &ActivityItem,
    action: &ActivityAction,
    parsed_id: JobId,
    expected_attempt: Option<String>,
    window: &Window,
    cx: &mut Context<ActivityToolbar>,
) {
    let state = view.state.clone();
    let app = state.read(cx);
    let visit = app.route_visit();
    let library = app.library().clone();
    let feed = app.activity().clone();
    if !feed.update(cx, |feed, cx| feed.begin_command(item, action, cx)) {
        return;
    }
    let job_id = item.id.clone();
    let fallback_attempt = expected_attempt
        .clone()
        .unwrap_or_else(|| model::failure_attempt(item));
    let keeps_unsaved_recording = item.actions.iter().any(|a| {
        matches!(a.verb, ActivityVerb::Discard) || a.command.as_deref().is_some_and(|args| {
            matches!(args, [record, retry, ..] if record == "record" && retry == "retry")
        })
    });
    if keeps_unsaved_recording {
        view.keep_open_for_removal = true;
    }
    let opened_from_page = on_activity_page(view, cx);
    let write = cx.background_executor().spawn(async move {
        let Some(queue) = Queue::open_existing(library.root())? else {
            return Err(broscribe_core::Error::NotFound("job".into()));
        };
        library.write(|tx| {
            queue.dismiss_failed(
                tx,
                &parsed_id,
                expected_attempt.as_deref(),
                &*NativePlatform::process_probe(),
            )
        })
    });
    cx.spawn_in(window, async move |view, cx| {
        let result = write.await;
        let dismissed = matches!(&result, Ok(_) | Err(broscribe_core::Error::NotFound(_)));
        let kept_recording_notice = result.is_ok() && keeps_unsaved_recording;
        feed.update(cx, |feed, cx| feed.finish_command(&job_id, dismissed, cx));
        let _ = view.update_in(cx, |view, window, cx| {
            if !same_activity_surface(view, opened_from_page, visit, cx) {
                return;
            }
            match &result {
                Ok(_) => {
                    if kept_recording_notice {
                        view.keep_open_for_removal = true;
                        view.feedback = Some((
                            kit::StatusKind::Done,
                            "Dismissed from Activity. The recording is still kept.".into(),
                        ));
                    }
                    focus_after_action(view, opened_from_page, visit, window, cx);
                }
                Err(broscribe_core::Error::NotFound(_)) => {
                    view.keep_open_for_removal = false;
                    focus_after_action(view, opened_from_page, visit, window, cx);
                }
                Err(error) => {
                    view.keep_open_for_removal = true;
                    view.feedback = Some((
                        kit::StatusKind::Failed,
                        failure_text(
                            "Couldn't dismiss the failed job.",
                            &core_user_text(error),
                            "",
                        ),
                    ));
                }
            }
            cx.notify();
        });
        if dismissed {
            state.update(cx, |state, cx| {
                state.dismiss_job_failure(job_id.clone(), fallback_attempt.clone(), cx);
                state.refresh_activity(cx);
            });
        } else {
            state.update(cx, |state, cx| state.refresh_activity(cx));
        }
    })
    .detach();
}

fn discard_recording_feedback(value: &serde_json::Value) -> (kit::StatusKind, String) {
    match value["status"].as_str() {
        Some("already_saved") => (
            kit::StatusKind::Done,
            "This recording was already saved as a meeting.".into(),
        ),
        Some("left_in_place") => (
            kit::StatusKind::Done,
            value["message"]
                .as_str()
                .unwrap_or(broscribe_core::cleanup::LEGACY_AUDIO_LEFT_MESSAGE)
                .into(),
        ),
        _ if value["cleanup"] == "pending" => (
            kit::StatusKind::Done,
            "Recording discarded. Its files are being removed in the background.".into(),
        ),
        _ => (kit::StatusKind::Done, "Recording discarded.".into()),
    }
}

fn confirm_recording_discard(
    name: Option<&str>,
    frozen: Option<&std::path::Path>,
    window: &mut Window,
    cx: &mut App,
    cancelled: impl Fn(&mut Window, &mut App) + Clone + 'static,
    confirmed: impl Fn(&mut Window, &mut App) + Clone + 'static,
) -> bool {
    if dialog_is_open(window, cx) {
        return false;
    }
    let title = name
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map_or_else(
            || "Discard this recording?".into(),
            |name| format!("Discard “{name}”?"),
        );
    let opener = window.focused(cx).unwrap_or_else(|| cx.focus_handle());
    let mut spec = kit::ConfirmSpec::new(
        kit::confirm_line("activity-discard-title", title),
        "activity-discard-body",
        "activity-discard-footer",
        "activity-discard-cancel",
        kit::confirm_line("activity-discard-confirm", DISCARD_RECORDING),
    );
    spec.warning = Some(kit::confirm_line(
        "activity-discard-warning",
        "This cannot be undone.",
    ));
    crate::views::panel::populate_discard_items(
        &mut spec,
        frozen,
        "activity-discard-audio",
        "activity-discard-transcript",
        "activity-discard-samples",
        "activity-discard-people",
        "activity-discard-frozen-audio",
    );
    kit::confirm_dialog(
        opener,
        window,
        cx,
        move |_| Some(spec.clone()),
        move |window, cx| {
            cancelled(window, cx);
            true
        },
        move |window, cx| {
            confirmed(window, cx);
            true
        },
    );
    true
}

const DISCARD_RECORDING: &str = "Discard recording";

pub(crate) struct DiscardReview {
    target: Target,
    title: Option<String>,
    details: String,
    command: Vec<String>,
}

impl DiscardReview {
    pub(crate) fn from_retry(
        value: &serde_json::Value,
        feed: &crate::jobs::activity::ActivityFeed,
        id: &str,
        command: &[String],
    ) -> Option<Self> {
        let target = feed.cleanup_target(id)?;
        if !matches!(target, Target::Session(_)) || target.key() != value["target"].as_str()? {
            return None;
        }
        let preview = &value["discard_preview"];
        let details = preview["files"]
            .as_array()?
            .iter()
            .map(serde_json::Value::as_str)
            .collect::<Option<Vec<_>>>()?
            .join("\n");
        let mut command = command.to_vec();
        command.extend([
            "--confirm-discard".into(),
            preview["token"].as_str()?.into(),
        ]);
        Some(Self {
            target: target.clone(),
            title: feed.cleanup_target_name(id).map(str::to_owned),
            details,
            command,
        })
    }

    pub(crate) fn open(
        self,
        window: &mut Window,
        cx: &mut App,
        confirmed: impl Fn(Vec<String>, &mut Window, &mut App) + Clone + 'static,
    ) {
        let _ = self.open_with_cancel(window, cx, |_, _| {}, confirmed);
    }

    fn open_with_cancel(
        self,
        window: &mut Window,
        cx: &mut App,
        cancelled: impl Fn(&mut Window, &mut App) + Clone + 'static,
        confirmed: impl Fn(Vec<String>, &mut Window, &mut App) + Clone + 'static,
    ) -> bool {
        let command = self.command;
        confirm_cleanup_dismissal_with_actions(
            (&self.target, self.title.as_deref()),
            CleanupDismissKind::DiscardRecording,
            None,
            self.details,
            window,
            cx,
            (cancelled, move |window: &mut Window, cx: &mut App| {
                let (confirmed, command) = (confirmed.clone(), command.clone());
                window.defer(cx, move |window, cx| confirmed(command, window, cx));
            }),
        )
    }
}

pub(crate) const DISMISS_FOREIGN: &str = "Dismiss request from another profile";
pub(crate) const DISMISS_LEGACY: &str = "Dismiss older request";
pub(crate) const KEEP_RECORDING: &str = "Keep recording";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CleanupDismissKind {
    DiscardRecording,
    KeepRecording,
    Foreign,
    Legacy,
}

impl CleanupDismissKind {
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::DiscardRecording => DISCARD_RECORDING,
            Self::KeepRecording => KEEP_RECORDING,
            Self::Foreign => DISMISS_FOREIGN,
            Self::Legacy => DISMISS_LEGACY,
        }
    }
}

pub(crate) fn dismissal_title(target: &Target, name: Option<&str>) -> String {
    let operation = match target {
        Target::Meeting(_) => "meeting deletion",
        Target::Recording(_) => "recording deletion",
        Target::Session(_) => "recording discard",
        Target::Person(_) => "person removal",
        Target::Voice(_) => "voice removal",
        Target::Readings(_) => "kept voice readings removal",
        Target::PlaybackCache => "playback cache cleanup",
    };
    match name.filter(|name| !name.trim().is_empty()) {
        Some(name) => format!("Dismiss the {operation} request for “{name}”?"),
        None => format!("Dismiss the {operation} request?"),
    }
}

pub(crate) fn confirm_cleanup_dismissal(
    request: (&Target, Option<&str>),
    kind: CleanupDismissKind,
    warning: Option<&'static str>,
    details: String,
    window: &mut Window,
    cx: &mut App,
    confirmed: impl Fn(&mut Window, &mut App) + Clone + 'static,
) {
    let _ = confirm_cleanup_dismissal_with_actions(
        request,
        kind,
        warning,
        details,
        window,
        cx,
        (|_: &mut Window, _: &mut App| {}, confirmed),
    );
}

fn confirm_cleanup_dismissal_with_actions(
    request: (&Target, Option<&str>),
    kind: CleanupDismissKind,
    warning: Option<&'static str>,
    details: String,
    window: &mut Window,
    cx: &mut App,
    (cancelled, confirmed): (
        impl Fn(&mut Window, &mut App) + Clone + 'static,
        impl Fn(&mut Window, &mut App) + Clone + 'static,
    ),
) -> bool {
    if dialog_is_open(window, cx) {
        return false;
    }
    let (target, name) = request;
    let label = kind.label();
    let discarding = matches!(kind, CleanupDismissKind::DiscardRecording);
    let keeping = matches!(kind, CleanupDismissKind::KeepRecording);
    let title = if discarding {
        name.map_or_else(
            || "Discard this recording?".into(),
            |name| format!("Discard “{name}”?"),
        )
    } else if keeping {
        name.map_or_else(
            || "Keep this recording?".into(),
            |name| format!("Keep “{name}”?"),
        )
    } else {
        dismissal_title(target, name)
    };
    let opener = window.focused(cx).unwrap_or_else(|| cx.focus_handle());
    let mut spec = kit::ConfirmSpec::new(
        kit::confirm_line("cleanup-dismiss-title", title),
        "cleanup-dismiss-body",
        "cleanup-dismiss-footer",
        "cleanup-dismiss-cancel",
        kit::confirm_line("cleanup-dismiss-confirm", label),
    );
    spec.warning = warning.map(|words| kit::confirm_line("cleanup-request-interrupted", words));
    if discarding {
        spec.goes
            .extend(details.lines().take(5).enumerate().map(|(index, path)| {
                kit::confirm_line(format!("cleanup-discard-file-{index}"), path.to_owned())
            }));
        if details.lines().nth(5).is_some() {
            spec.goes.push(kit::confirm_line(
                "cleanup-discard-more",
                "Use Copy details for the full file list.",
            ));
        }
    } else {
        spec.caveat = Some(kit::confirm_line(
            "cleanup-dismiss-explanation",
            "Nothing will be deleted.",
        ));
        spec.irreversible = false;
        spec.primary_action = true;
        let consequence = if keeping {
            Some("BroScribe can transcribe and save this recording as a meeting.")
        } else if warning.is_none() && matches!(target, Target::Session(_)) {
            Some(
                "The recording will be kept so BroScribe can transcribe it and save it as a meeting.",
            )
        } else {
            target.dismissal_consequence(warning.is_some())
        };
        if let Some(consequence) = consequence {
            spec.changes
                .push(kit::confirm_line("cleanup-dismiss-keeps", consequence));
        }
    }
    if !details.is_empty() {
        spec.copy_details = Some(details.into());
    }
    kit::confirm_dialog(
        opener,
        window,
        cx,
        move |_| Some(spec.clone()),
        move |window, cx| {
            cancelled(window, cx);
            true
        },
        move |window, cx| {
            confirmed(window, cx);
            true
        },
    );
    true
}

pub(crate) fn dismissal_details(value: &serde_json::Value) -> Option<String> {
    value["details"].as_str().map(str::to_owned)
}

pub(crate) fn cleanup_result_details(value: &serde_json::Value) -> Option<String> {
    dismissal_details(value).or_else(|| {
        crate::views::removal_result::LeftInPlace::read(value).map(|result| result.details)
    })
}

pub(crate) fn cleanup_feedback(value: &serde_json::Value) -> (kit::StatusKind, String) {
    if let Some(pending) = value.get("pending")
        && let Ok(entry) =
            serde_json::from_value::<broscribe_core::cleanup::PendingEntry>(pending.clone())
    {
        let kind = if entry.wait_message().is_some() {
            kit::StatusKind::Pending
        } else {
            kit::StatusKind::Failed
        };
        return (kind, entry.message());
    }
    match value["state"].as_str() {
        Some("dismissed") if value["target"] == SCHEDULED_STORAGE_ROW => (
            kit::StatusKind::Done,
            "Storage rule receipt dismissed.".into(),
        ),
        Some("dismissed") if value["target"] == broscribe_core::ledger::older::ROW => (
            kit::StatusKind::Done,
            "Older recordings notice dismissed.".into(),
        ),
        Some("dismissed") => {
            let consequence = value["consequence"]
                .as_str()
                .unwrap_or("Nothing was removed.");
            let storage = if value["storage_rule"] == true {
                " Your Storage rule may create another request for this recording."
            } else {
                ""
            };
            (
                kit::StatusKind::Done,
                format!("Removal request dismissed. {consequence}{storage}"),
            )
        }
        Some("deleted") => (
            kit::StatusKind::Done,
            crate::views::removal_result::LeftInPlace::read(value).map_or_else(
                || value["message"].as_str().unwrap_or("Deleted.").into(),
                |result| {
                    let lead = value["message"].as_str().unwrap_or("Removal complete.");
                    format!("{lead} {}", result.words)
                },
            ),
        ),
        Some("kept") => (
            kit::StatusKind::Done,
            crate::views::removal_result::LeftInPlace::read(value).map_or_else(
                || value["message"].as_str().unwrap_or("Kept.").into(),
                |result| result.words,
            ),
        ),
        Some("gone") if value["target"] == "playback-cache" => (
            kit::StatusKind::Done,
            "The playback cache folder can now be checked.".into(),
        ),
        Some("gone") => (
            kit::StatusKind::Done,
            "Already gone from the library.".into(),
        ),
        Some("in_use" | "pending") if value["waiting"].is_string() => (
            kit::StatusKind::Pending,
            value["waiting"].as_str().unwrap_or_default().into(),
        ),
        Some("in_use") if value["message"].is_string() => (
            kit::StatusKind::Failed,
            value["message"].as_str().unwrap_or_default().into(),
        ),
        _ => (
            kit::StatusKind::Failed,
            "It still needs attention. Check Copy details for the next step.".into(),
        ),
    }
}

fn saved_instructions(
    library: &broscribe_core::Library,
    id: &str,
    started_at: DateTime<FixedOffset>,
) -> Result<Vec<u8>, CliError> {
    let read = || {
        let queue = Queue::open_existing(library.root()).ok()??;
        let id = JobId::parse(id).ok()?;
        let job = queue.get(&id).ok()?;
        // Generation job IDs are reused. A newer request's instructions
        // must never be sent with the older row's provider and model.
        if job.started_at.unwrap_or(job.created_at) != started_at
            || matches!(job.state, JobState::Queued | JobState::Done)
        {
            return None;
        }
        job.input["instructions"]
            .as_str()
            .map(|text| text.as_bytes().to_vec())
    };
    read().ok_or_else(|| {
        CliError::answered(
            "not_found",
            "The original generation instructions are unavailable.",
        )
    })
}

#[cfg(test)]
mod tests {
    use broscribe_core::{Library, queue::ENRICH_KIND};
    use broscribe_platform_native::NativePlatform;
    use serde_json::json;

    use super::*;

    #[test]
    fn r27_pending_cleanup_feedback_preserves_the_remedy_and_interrupted_warning() {
        use broscribe_core::cleanup::{Doubt, Target};

        for (reason, advice, untouched) in [
            (
                Doubt::RestoreProfile,
                "Restore access to the person profile, then choose Try again.",
                true,
            ),
            (
                Doubt::NotUpdated,
                "Restore access to the listed records, then choose Try again.",
                false,
            ),
        ] {
            let (kind, words) = cleanup_feedback(&json!({"state": "pending", "pending": {
                "target": Target::PlaybackCache,
                "items": [{"path": "/synthetic", "reason": reason}],
                "advice": advice, "at": broscribe_core::schema::now(), "untouched": untouched,
            }}));
            assert_eq!(kind, kit::StatusKind::Failed);
            assert!(words.contains(advice), "{words}");
            assert_eq!(
                words.contains("Some items may already have been removed."),
                !untouched
            );
        }
    }

    #[test]
    fn r25_dismissed_cleanup_confirms_that_nothing_was_removed() {
        assert_eq!(
            cleanup_feedback(&json!({"state": "dismissed"})),
            (
                kit::StatusKind::Done,
                "Removal request dismissed. Nothing was removed.".into(),
            )
        );
    }

    #[test]
    fn r31_dismissed_storage_request_says_the_rule_may_create_another() {
        assert_eq!(
            cleanup_feedback(&json!({"state": "dismissed", "storage_rule": true})),
            (
                kit::StatusKind::Done,
                "Removal request dismissed. Nothing was removed. Your Storage rule may create another request for this recording.".into(),
            )
        );
    }

    #[test]
    fn playback_cache_retry_reports_that_the_folder_can_be_checked() {
        let value = json!({ "target": "playback-cache", "state": "gone" });
        assert_eq!(
            cleanup_feedback(&value),
            (
                kit::StatusKind::Done,
                "The playback cache folder can now be checked.".into(),
            )
        );
    }

    #[test]
    fn activity_retry_reads_original_instructions_and_refuses_a_replaced_request() {
        let temp = tempfile::tempdir().unwrap();
        let library = Library::open(temp.path()).unwrap();
        let queue = Queue::open(library.root()).unwrap();
        let key = "synthetic-meeting";
        let id = library
            .write(|tx| {
                let id =
                    queue.enqueue(tx, ENRICH_KIND, key, json!({"instructions": "original"}))?;
                queue.keep_file(
                    tx,
                    &id,
                    queue.job_dir(&id).join("synthetic"),
                    "failed".into(),
                    &*NativePlatform::process_probe(),
                )?;
                Ok(id)
            })
            .unwrap();
        let original = queue.get(&id).unwrap();
        assert_eq!(
            saved_instructions(&library, id.as_str(), original.created_at).unwrap(),
            b"original"
        );
        let replacement = library
            .write(|tx| {
                queue.restart_finished(tx, ENRICH_KIND, key, json!({"instructions": "replacement"}))
            })
            .unwrap();
        assert_eq!(replacement, id);
        assert!(saved_instructions(&library, id.as_str(), original.created_at).is_err());
    }
}
