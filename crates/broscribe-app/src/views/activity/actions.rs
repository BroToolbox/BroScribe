//! Dispatch only actions the current row authorizes, through existing owners.

use std::ffi::OsString;

use broscribe_core::MeetingId;
use broscribe_core::activity::{
    ActivityAction, ActivityItem, ActivityKind, ActivityVerb, GeneratedTitle,
    SCHEDULED_STORAGE_ROW, UNREADABLE_CLEANUP_LIST_ROW, UNREADABLE_QUEUE_ROW,
};
use broscribe_core::cleanup::Target;
use gpui::component::WindowExt as _;
use gpui::{App, Context, Window};

use broscribe_core::queue::{JobId, JobState, Queue};
use broscribe_platform_native::NativePlatform;
use chrono::{DateTime, FixedOffset};

use crate::i18n::{self, Key, Locale};
use crate::jobs::{ChildKind, CliError, core_user_text_in, failure_text};
use crate::state::{AppEvent, Route, SettingsPage};
use crate::ui::kit;
use crate::views::setup::ModelDownloads;

use super::{ActivityController, CopiedTarget, model};

/// Keep the result of a command for this visit. A language change only
/// redraws its feedback, never replays the command or updates Copy details.
pub(crate) enum ActionFeedback {
    Label(kit::StatusKind, Key),
    Cleanup(serde_json::Value),
    DiscardNote(String),
    Failed(Key, CliError),
    DismissFailed(Box<broscribe_core::Error>),
}

impl ActionFeedback {
    pub(crate) fn render_in(&self, locale: Locale) -> (kit::StatusKind, String) {
        match self {
            Self::Label(kind, key) => (*kind, i18n::t_in(locale, *key).into()),
            Self::Cleanup(value) => cleanup_feedback_in(value, locale),
            Self::DiscardNote(note) => (kit::StatusKind::Done, note.clone()),
            Self::Failed(key, error) => (
                kit::StatusKind::Failed,
                failure_text(i18n::t_in(locale, *key), &error.user_text_in(locale), ""),
            ),
            Self::DismissFailed(error) => (
                kit::StatusKind::Failed,
                failure_text(
                    i18n::t_in(locale, Key::ActivityFeedbackDismissFailed),
                    &core_user_text_in(locale, error),
                    "",
                ),
            ),
        }
    }
}

fn on_activity_page(view: &ActivityController, cx: &App) -> bool {
    matches!(view.state.read(cx).route(), Route::Activity)
}

fn same_activity_visit(view: &ActivityController, visit: u64, cx: &App) -> bool {
    on_activity_page(view, cx) && view.state.read(cx).route_visit() == visit
}

fn dialog_is_open(window: &mut Window, cx: &mut App) -> bool {
    window.root::<gpui::component::Root>().flatten().is_some() && window.has_active_dialog(cx)
}

fn focus_after_action(view: &ActivityController, visit: u64, window: &mut Window, cx: &mut App) {
    if !dialog_is_open(window, cx) && same_activity_visit(view, visit, cx) {
        view.page_focus.focus(window, cx);
    }
}

#[derive(Clone)]
pub(super) enum Operation {
    Item(ActivityAction),
    OpenRecordingControls,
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
    view: &mut ActivityController,
    job_id: &str,
    operation: &Operation,
    window: &mut Window,
    cx: &mut Context<ActivityController>,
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
    view.set_feedback_details(None);
    match operation {
        Operation::Item(action)
            if item.actions.contains(action)
                && !(action.verb == ActivityVerb::Dismiss
                    && row.daemon_managed_non_dismissible()) =>
        {
            activate_item(view, item, action, window, cx);
        }
        Operation::OpenRecordingControls if job_id.starts_with("daemon-recording:") => {
            view.state.update(cx, |_, cx| {
                cx.emit(AppEvent::OpenRecordingControls);
            });
        }
        Operation::ShowImport if row.show_import => {
            let target = window.window_handle().window_id();
            view.state.update(cx, |state, cx| {
                state.navigate(Route::Meetings, cx);
                cx.emit(AppEvent::FocusImports(target));
            });
        }
        Operation::OpenModels if row.can_open_models() => open_models(view, cx),
        Operation::OpenMeeting(id) if item.related_meetings.contains(id) => {
            open_meeting(view, id, cx)
        }
        Operation::ShowFolder => {
            let folder = {
                let feed = view.state.read(cx).activity().read(cx);
                model::reveal_folder_path(feed, item)
            };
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
                view.mark_copied(CopiedTarget::Row(job_id.to_owned()), cx);
            }
        }
        Operation::Dismiss(attempt)
            if !row.daemon_managed_non_dismissible()
                && row.dismissible()
                && *attempt == row.failure_attempt() =>
        {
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
            // Return focus to a stable point on the Activity page when still here.
            let visit = view.state.read(cx).route_visit();
            focus_after_action(view, visit, window, cx);
        }
        _ => {}
    }
    cx.notify();
}

fn activate_item(
    view: &mut ActivityController,
    item: &ActivityItem,
    action: &ActivityAction,
    window: &mut Window,
    cx: &mut Context<ActivityController>,
) {
    if action.verb == ActivityVerb::Open {
        if let Some(meeting) = &item.meeting {
            open_meeting(view, &meeting.id, cx);
        }
    } else if action.verb == ActivityVerb::Dismiss {
        if item
            .copy_meta
            .as_ref()
            .is_some_and(|meta| meta.daemon_managed_non_dismissible)
        {
            return;
        }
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
            let visit = view.state.read(cx).route_visit();
            view.state.update(cx, |state, cx| {
                state.dismiss_job_failure(item.id.clone(), attempt, cx)
            });
            focus_after_action(view, visit, window, cx);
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
            let name = model::generated_title(item)
                .map(model::SemanticText::Generated)
                .or_else(|| {
                    name.as_deref()
                        .map(str::trim)
                        .filter(|name| !name.is_empty())
                        .map(|name| model::SemanticText::Raw(name.to_owned()))
                });
            (name, frozen)
        };
        let visit = view.state.read(cx).route_visit();
        let entity = cx.weak_entity();
        let cancel_entity = entity.clone();
        let cancel_request = (item.id.clone(), action.clone());
        let (item, action) = (item.clone(), action.clone());
        if !confirm_recording_discard(
            name,
            frozen.as_deref(),
            window,
            cx,
            restore_cleanup_action(cancel_entity, cancel_request.0, cancel_request.1, visit),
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
                            if same_activity_visit(view, visit, cx) {
                                view.feedback = Some(ActionFeedback::Label(
                                    kit::StatusKind::Failed,
                                    Key::ActivityFeedbackRecordingChanged,
                                ));
                            }
                            view.state
                                .update(cx, |state, cx| state.refresh_activity(cx));
                            focus_after_action(view, visit, window, cx);
                            cx.notify();
                            return;
                        }
                        if let Some(command) = &action.command {
                            let mut confirmed_command = command.clone();
                            if !confirmed_command.iter().any(|arg| arg == "--yes") {
                                confirmed_command.push("--yes".into());
                            }
                            if run_cli(view, &item, &action, &confirmed_command, window, cx) {
                                focus_after_action(view, visit, window, cx);
                            }
                        }
                    });
                });
            },
        ) {
            view.feedback = Some(ActionFeedback::Label(
                kit::StatusKind::Attention,
                Key::ActivityFeedbackDialogBlocked,
            ));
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
        let visit = view.state.read(cx).route_visit();
        let entity = cx.weak_entity();
        let cancel_entity = entity.clone();
        let cancel_request = (item.id.clone(), action.clone());
        let (item, action) = (item.clone(), action.clone());
        if !confirm_cleanup_dismissal_with_actions(
            (&target, name.as_deref(), model::generated_title(&item)),
            kind,
            warning,
            details,
            window,
            cx,
            (
                restore_cleanup_action(cancel_entity, cancel_request.0, cancel_request.1, visit),
                move |window: &mut Window, cx: &mut App| {
                    let (entity, item, action) = (entity.clone(), item.clone(), action.clone());
                    // Focus page after the dialog closes so feedback remains visible.
                    window.defer(cx, move |window, cx| {
                        let _ = entity.update(cx, |view, cx| {
                            if let Some(command) = &action.command
                                && run_cli(view, &item, &action, command, window, cx)
                            {
                                focus_after_action(view, visit, window, cx);
                            }
                        });
                    });
                },
            ),
        ) {
            view.feedback = Some(ActionFeedback::Label(
                kit::StatusKind::Attention,
                Key::ActivityFeedbackDialogBlocked,
            ));
            cx.notify();
        }
    } else if let Some(command) = &action.command {
        let visit = view.state.read(cx).route_visit();
        if run_cli(view, item, action, command, window, cx) {
            focus_after_action(view, visit, window, cx);
        }
    } else if matches!(
        item.id.as_str(),
        UNREADABLE_CLEANUP_LIST_ROW | UNREADABLE_QUEUE_ROW
    ) && action.verb == ActivityVerb::Retry
    {
        let visit = view.state.read(cx).route_visit();
        view.state
            .update(cx, |state, cx| state.refresh_activity(cx));
        focus_after_action(view, visit, window, cx);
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
            let visit = view.state.read(cx).route_visit();
            if action.verb == ActivityVerb::Cancel {
                view.imports
                    .update(cx, |imports, cx| imports.cancel_waiting(Some(id), cx));
                focus_after_action(view, visit, window, cx);
            } else if action.verb == ActivityVerb::Retry
                && view
                    .state
                    .update(cx, |state, cx| state.retry_import(id, &view.imports, cx))
            {
                focus_after_action(view, visit, window, cx);
            }
        }
    } else if item.kind == ActivityKind::ModelDownload {
        let visit = view.state.read(cx).route_visit();
        let is_setup_download = item.id.starts_with("setup-model-download:");
        let is_linux_ocr_download = item.id.starts_with("setup-linux-ocr-download:");
        if (is_setup_download || is_linux_ocr_download) && action.verb == ActivityVerb::Cancel {
            let downloads = view.state.read(cx).model_downloads().clone();
            downloads.update(cx, ModelDownloads::cancel);
            focus_after_action(view, visit, window, cx);
        } else {
            let command = view
                .state
                .read(cx)
                .activity()
                .read(cx)
                .download_action(&item.id, action.verb);
            if command.is_some_and(|run| run(cx)) {
                focus_after_action(view, visit, window, cx);
            } else if action.verb == ActivityVerb::Retry {
                if is_linux_ocr_download {
                    let state = view.state.clone();
                    let downloads = state.read(cx).model_downloads().clone();
                    let started = downloads.update(cx, |downloads, cx| {
                        downloads.retry_linux_ocr(state.clone(), cx)
                    });
                    if started {
                        focus_after_action(view, visit, window, cx);
                    } else {
                        view.state.update(cx, |_, cx| {
                            cx.emit(AppEvent::OpenSettings(Some(SettingsPage::Recording)));
                        });
                    }
                } else {
                    open_models(view, cx);
                }
            }
        }
    }
}

fn restore_cleanup_action(
    entity: gpui::WeakEntity<ActivityController>,
    id: String,
    action: ActivityAction,
    visit: u64,
) -> impl Fn(&mut Window, &mut App) + Clone {
    move |window, cx| {
        let (entity, id, action) = (entity.clone(), id.clone(), action.clone());
        window.defer(cx, move |window, cx| {
            let _ = entity.update(cx, |view, cx| {
                if dialog_is_open(window, cx) || !same_activity_visit(view, visit, cx) {
                    return;
                }
                let rows = model::rows(view, cx);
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
                let focus = handles
                    .get(&id)
                    .filter(|_| still_available)
                    .unwrap_or(&view.page_focus)
                    .clone();
                focus.focus(window, cx);
            });
        });
    }
}

fn open_meeting(
    view: &mut ActivityController,
    id: &MeetingId,
    cx: &mut Context<ActivityController>,
) {
    view.state
        .update(cx, |state, cx| state.open_meeting(id.clone(), cx));
}

fn open_models(view: &ActivityController, cx: &mut App) {
    view.state.update(cx, |_, cx| {
        cx.emit(AppEvent::OpenSettings(Some(SettingsPage::SpeechModels)));
    });
}

fn run_cli(
    view: &mut ActivityController,
    item: &ActivityItem,
    action: &ActivityAction,
    command: &[String],
    window: &Window,
    cx: &mut Context<ActivityController>,
) -> bool {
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
    let args: Vec<OsString> = command.iter().map(OsString::from).collect();
    // A template ID after the option terminator can itself look like a flag.
    let instructions = command
        .iter()
        .take_while(|arg| arg.as_str() != "--")
        .any(|arg| arg == "--instructions-stdin");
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
            .read_with(cx, |view, cx| same_activity_visit(view, visit, cx))
            .unwrap_or(false);
        let confirm = if allow_confirm_prompt {
            discard.is_some()
                || result.as_ref().is_ok_and(|value| {
                    state.update(cx, |state, cx| {
                        state.open_cleanup_retry_confirmation_for_visit(value, Some(visit), cx)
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
                    let entity = cx.weak_entity();
                    let shown = review.open_with_cancel(
                        window,
                        cx,
                        restore_cleanup_action(entity.clone(), job_id, action.clone(), visit),
                        move |command, window, cx| {
                            let _ = entity.update(cx, |view, cx| {
                                if run_cli(view, &item, &action, &command, window, cx) {
                                    focus_after_action(view, visit, window, cx);
                                }
                            });
                        },
                    );
                    if !shown && same_activity_visit(view, visit, cx) {
                        view.feedback = Some(ActionFeedback::Label(
                            kit::StatusKind::Attention,
                            Key::ActivityFeedbackDialogBlocked,
                        ));
                        cx.notify();
                    }
                }
                return;
            }
            if !same_activity_visit(view, visit, cx) {
                return;
            }
            view.set_feedback_details(result.as_ref().ok().and_then(cleanup_result_details));
            view.feedback = Some(match result {
                // A pending removal's Try again ran the operation itself:
                // say how it ended, from its result.
                Ok(value) if removal_request || dismissing_receipt => {
                    ActionFeedback::Cleanup(value)
                }
                Ok(value) if discarding_recording => discard_recording_feedback(&value),
                Ok(_) => ActionFeedback::Label(
                    kit::StatusKind::Done,
                    if verb == ActivityVerb::Retry {
                        Key::ActivityFeedbackRetryRequested
                    } else {
                        Key::ActivityFeedbackCancelRequested
                    },
                ),
                Err(error)
                    if verb == ActivityVerb::Retry
                        && (error.provider_approval_changed()
                            || (matches!(
                                item.kind,
                                ActivityKind::Summary | ActivityKind::Translation
                            ) && error.code == broscribe_core::confirmation::CHANGED_CODE)) =>
                {
                    ActionFeedback::Label(
                        kit::StatusKind::Failed,
                        Key::FeedbackCauseProviderChanged,
                    )
                }
                Err(error) => {
                    let what = if older_notice {
                        Key::ActivityFeedbackDismissOlderFailed
                    } else if dismissing_receipt {
                        Key::ActivityFeedbackDismissReceiptFailed
                    } else if dismissing_removal {
                        Key::ActivityFeedbackDismissRemovalFailed
                    } else if discarding_recording {
                        Key::ActivityFeedbackDiscardFailed
                    } else if verb == ActivityVerb::Retry {
                        Key::ActivityFeedbackRetryFailed
                    } else {
                        Key::ActivityFeedbackCancelFailed
                    };
                    ActionFeedback::Failed(what, error)
                }
            });
            cx.notify();
        });
    })
    .detach();
    true
}

fn dismiss_queue_job(
    view: &mut ActivityController,
    item: &ActivityItem,
    action: &ActivityAction,
    parsed_id: JobId,
    expected_attempt: Option<String>,
    window: &Window,
    cx: &mut Context<ActivityController>,
) {
    let state = view.state.clone();
    let app = state.read(cx);
    let visit = app.route_visit();
    let library = app.library().clone();
    let library_root = library.root().to_path_buf();
    let feed = app.activity().clone();
    let job_id = item.id.clone();
    let fallback_attempt = expected_attempt
        .clone()
        .unwrap_or_else(|| model::failure_attempt(item));
    if !feed.update(cx, |feed, cx| {
        feed.begin_command_with_dismiss_attempt(item, action, Some(fallback_attempt.clone()), cx)
    }) {
        return;
    }
    let keeps_unsaved_recording = item.actions.iter().any(|a| {
        matches!(a.verb, ActivityVerb::Discard) || a.command.as_deref().is_some_and(|args| {
            matches!(args, [record, retry, ..] if record == "record" && retry == "retry")
        })
    });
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
        // Record dismissal BEFORE finishing the command receipt to avoid a
        // 1-cycle flicker, fenced on the same open library root.
        let same_library = state.read_with(cx, |state, _| {
            state.library().root() == library_root.as_path()
        });
        if same_library && dismissed {
            state.update(cx, |state, cx| {
                state.dismiss_job_failure(job_id.clone(), fallback_attempt.clone(), cx);
            });
        }
        feed.update(cx, |feed, cx| feed.finish_command(&job_id, dismissed, cx));
        let _ = view.update_in(cx, |view, window, cx| {
            if !same_activity_visit(view, visit, cx) {
                return;
            }
            match result {
                Ok(_) => {
                    if kept_recording_notice {
                        view.feedback = Some(ActionFeedback::Label(
                            kit::StatusKind::Done,
                            Key::ActivityFeedbackDismissedKept,
                        ));
                    }
                    focus_after_action(view, visit, window, cx);
                }
                Err(broscribe_core::Error::NotFound(_)) => {
                    focus_after_action(view, visit, window, cx);
                }
                Err(error) => {
                    view.feedback = Some(ActionFeedback::DismissFailed(Box::new(error)));
                }
            }
            cx.notify();
        });
        if same_library {
            state.update(cx, |state, cx| state.refresh_activity(cx));
        }
    })
    .detach();
}

enum DiscardOutcome<'a> {
    AlreadySaved,
    LeftInPlace(Option<&'a str>),
    PendingCleanup,
    Discarded,
}

impl<'a> DiscardOutcome<'a> {
    fn from_value(value: &'a serde_json::Value) -> Self {
        match value["status"].as_str() {
            Some("already_saved") => Self::AlreadySaved,
            Some("left_in_place") => Self::LeftInPlace(value["message"].as_str()),
            _ if value["cleanup"] == "pending" => Self::PendingCleanup,
            _ => Self::Discarded,
        }
    }
}

const ACTIVITY_DISCARD_IDS: crate::views::panel::DiscardItemIds =
    crate::views::panel::DiscardItemIds {
        audio: "activity-discard-audio",
        transcript: "activity-discard-transcript",
        samples: "activity-discard-samples",
        people: "activity-discard-people",
        frozen: "activity-discard-frozen-audio",
    };

fn discard_recording_feedback(value: &serde_json::Value) -> ActionFeedback {
    let key = match DiscardOutcome::from_value(value) {
        DiscardOutcome::AlreadySaved => Key::ActivityFeedbackAlreadySaved,
        DiscardOutcome::LeftInPlace(
            None | Some(broscribe_core::cleanup::LEGACY_AUDIO_LEFT_MESSAGE),
        ) => Key::ActivityFeedbackLegacyLeftInPlace,
        DiscardOutcome::LeftInPlace(Some(message)) => {
            return ActionFeedback::DiscardNote(message.into());
        }
        DiscardOutcome::PendingCleanup => Key::ActivityFeedbackDiscardedPending,
        DiscardOutcome::Discarded => Key::ActivityFeedbackDiscarded,
    };
    ActionFeedback::Label(kit::StatusKind::Done, key)
}

fn confirm_recording_discard(
    name: Option<model::SemanticText>,
    frozen: Option<&std::path::Path>,
    window: &mut Window,
    cx: &mut App,
    cancelled: impl Fn(&mut Window, &mut App) + Clone + 'static,
    confirmed: impl Fn(&mut Window, &mut App) + Clone + 'static,
) -> bool {
    if dialog_is_open(window, cx) {
        return false;
    }
    let frozen = frozen.map(std::path::Path::to_path_buf);
    let opener = window.focused(cx).unwrap_or_else(|| cx.focus_handle());
    kit::confirm_dialog(
        opener,
        window,
        cx,
        move |cx| {
            let locale = i18n::locale(cx);
            let title = name.as_ref().map_or_else(
                || i18n::t_in(locale, Key::ActivityDiscardTitlePlain).to_owned(),
                |name| {
                    i18n::fmt_in(
                        locale,
                        Key::ActivityDiscardTitleNamed,
                        &[("name", &name.resolve(locale))],
                    )
                },
            );
            let mut spec = kit::ConfirmSpec::new(
                kit::confirm_line("activity-discard-title", title),
                "activity-discard-body",
                "activity-discard-footer",
                "activity-discard-cancel",
                kit::confirm_line(
                    "activity-discard-confirm",
                    i18n::t_in(locale, Key::ActivityDiscardConfirm),
                ),
            );
            spec.warning = Some(kit::confirm_line(
                "activity-discard-warning",
                i18n::t_in(locale, Key::ActivityDiscardWarning),
            ));
            crate::views::panel::populate_discard_items(
                &mut spec,
                frozen.as_deref(),
                locale,
                ACTIVITY_DISCARD_IDS,
            );
            Some(spec)
        },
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

pub(crate) struct DiscardReview {
    generated: Option<GeneratedTitle>,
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
            generated: feed
                .pending_removals()
                .find(|row| row.id == id)
                .and_then(model::generated_title),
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
            (&self.target, self.title.as_deref(), self.generated),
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CleanupDismissKind {
    DiscardRecording,
    KeepRecording,
    Foreign,
    Legacy,
}

impl CleanupDismissKind {
    pub(crate) fn label_in(self, locale: Locale) -> &'static str {
        let key = match self {
            Self::DiscardRecording => Key::ActivityActionDiscardRecording,
            Self::KeepRecording => Key::ActivityActionKeepRecording,
            Self::Foreign => Key::ActivityActionDismissForeign,
            Self::Legacy => Key::ActivityActionDismissLegacy,
        };
        i18n::t_in(locale, key)
    }

    fn confirm_label_in(self, locale: Locale) -> &'static str {
        match self {
            Self::DiscardRecording => i18n::t_in(locale, Key::ActivityDiscardConfirm),
            _ => self.label_in(locale),
        }
    }
}

fn dismissal_title_in(target: &Target, name: Option<&str>, locale: Locale) -> String {
    let (plain, named) = match target {
        Target::Meeting(_) => (Key::DeleteDismissTitle, Key::DeleteDismissNamed),
        Target::Recording(_) => (Key::DismissalRecording, Key::DismissalRecordingNamed),
        Target::Session(_) => (Key::DismissalSession, Key::DismissalSessionNamed),
        Target::Person(_) => (Key::DismissalPerson, Key::DismissalPersonNamed),
        Target::Voice(_) => (Key::DismissalVoice, Key::DismissalVoiceNamed),
        Target::Readings(_) => (Key::DismissalReadings, Key::DismissalReadingsNamed),
        Target::PlaybackCache => (Key::DismissalPlayback, Key::DismissalPlaybackNamed),
    };
    match name.filter(|name| !name.trim().is_empty()) {
        Some(name) => i18n::fmt_in(locale, named, &[("title", name)]),
        None => i18n::t_in(locale, plain).into(),
    }
}

pub(crate) fn confirm_cleanup_dismissal(
    request: (&Target, Option<&str>, Option<GeneratedTitle>),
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
    request: (&Target, Option<&str>, Option<GeneratedTitle>),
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
    let (target, name, generated) = request;
    let target = target.clone();
    let name = name.map(str::to_owned);
    let details = gpui::SharedString::from(details);
    let opener = window.focused(cx).unwrap_or_else(|| cx.focus_handle());
    kit::confirm_dialog(
        opener,
        window,
        cx,
        move |cx| {
            let locale = i18n::locale(cx);
            let localized = generated.map(|title| model::generated_title_in(title, locale));
            Some(cleanup_dismissal_spec_in(
                &target,
                localized.as_deref().or(name.as_deref()),
                kind,
                warning,
                &details,
                locale,
            ))
        },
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

// Rebuild the disclosure when the locale changes. The request, file preview
// and verbatim Copy details text still belong to the same confirmation.
fn cleanup_dismissal_spec_in(
    target: &Target,
    name: Option<&str>,
    kind: CleanupDismissKind,
    warning: Option<&str>,
    details: &gpui::SharedString,
    locale: Locale,
) -> kit::ConfirmSpec {
    let title = match kind {
        CleanupDismissKind::DiscardRecording => name.map_or_else(
            || i18n::t_in(locale, Key::ActivityDiscardTitlePlain).to_owned(),
            |name| i18n::fmt_in(locale, Key::ActivityDiscardTitleNamed, &[("name", name)]),
        ),
        CleanupDismissKind::KeepRecording => name.map_or_else(
            || i18n::t_in(locale, Key::DismissalKeep).to_owned(),
            |name| i18n::fmt_in(locale, Key::DismissalKeepNamed, &[("name", name)]),
        ),
        CleanupDismissKind::Foreign | CleanupDismissKind::Legacy => {
            dismissal_title_in(target, name, locale)
        }
    };
    let mut spec = kit::ConfirmSpec::new(
        kit::confirm_line("cleanup-dismiss-title", title),
        "cleanup-dismiss-body",
        "cleanup-dismiss-footer",
        "cleanup-dismiss-cancel",
        kit::confirm_line("cleanup-dismiss-confirm", kind.confirm_label_in(locale)),
    );
    spec.scroll_title = true;
    spec.warning = warning.map(|words| {
        kit::confirm_line(
            "cleanup-request-interrupted",
            super::removal_words_in(words, locale),
        )
    });
    if kind == CleanupDismissKind::DiscardRecording {
        spec.goes
            .extend(details.lines().take(5).enumerate().map(|(index, path)| {
                kit::confirm_line(format!("cleanup-discard-file-{index}"), path.to_owned())
            }));
        if details.lines().nth(5).is_some() {
            spec.goes.push(kit::confirm_line(
                "cleanup-discard-more",
                i18n::t_in(locale, Key::DismissalMore),
            ));
        }
    } else {
        spec.caveat = Some(kit::confirm_line(
            "cleanup-dismiss-explanation",
            i18n::t_in(locale, Key::DismissalNothingDeleted),
        ));
        spec.irreversible = false;
        spec.primary_action = true;
        let consequence = if kind == CleanupDismissKind::KeepRecording {
            Some(i18n::t_in(locale, Key::CleanupSaveMeeting).to_owned())
        } else if warning.is_none() && matches!(target, Target::Session(_)) {
            Some(i18n::t_in(locale, Key::CleanupKeepForTranscript).to_owned())
        } else {
            target
                .dismissal_consequence(warning.is_some())
                .map(|words| super::removal_words_in(words, locale))
        };
        if let Some(consequence) = consequence {
            spec.changes
                .push(kit::confirm_line("cleanup-dismiss-keeps", consequence));
        }
    }
    if !details.is_empty() {
        spec.copy_details = Some(details.clone());
    }
    spec
}

pub(crate) fn dismissal_details(value: &serde_json::Value) -> Option<String> {
    value["details"].as_str().map(str::to_owned)
}

pub(crate) fn cleanup_result_details(value: &serde_json::Value) -> Option<String> {
    dismissal_details(value).or_else(|| {
        crate::views::removal_result::LeftInPlace::read(value).map(|result| result.details)
    })
}

#[cfg(test)]
fn cleanup_feedback(value: &serde_json::Value) -> (kit::StatusKind, String) {
    cleanup_feedback_in(value, Locale::EnUs)
}

pub(crate) fn cleanup_feedback_in(
    value: &serde_json::Value,
    locale: Locale,
) -> (kit::StatusKind, String) {
    if let Some(pending) = value.get("pending")
        && let Ok(entry) =
            serde_json::from_value::<broscribe_core::cleanup::PendingEntry>(pending.clone())
    {
        let kind = if entry.wait_message().is_some() {
            kit::StatusKind::Pending
        } else {
            kit::StatusKind::Failed
        };
        return (kind, super::removal_words_in(&entry.message(), locale));
    }
    let message = |fallback| {
        value["message"].as_str().map_or_else(
            || i18n::t_in(locale, fallback).to_owned(),
            |words| super::removal_words_in(words, locale),
        )
    };
    match value["state"].as_str() {
        Some("dismissed") if value["target"] == SCHEDULED_STORAGE_ROW => (
            kit::StatusKind::Done,
            i18n::t_in(locale, Key::ActivityCleanupStorageDismissed).into(),
        ),
        Some("dismissed") if value["target"] == broscribe_core::ledger::older::ROW => (
            kit::StatusKind::Done,
            i18n::t_in(locale, Key::ActivityCleanupOlderDismissed).into(),
        ),
        Some("dismissed") => {
            let consequence = value["consequence"].as_str().map_or_else(
                || i18n::t_in(locale, Key::ActivityCleanupNothingRemoved).to_owned(),
                |words| super::removal_words_in(words, locale),
            );
            let text = if value["storage_rule"] == true {
                let storage = i18n::t_in(locale, Key::ActivityCleanupStorageRuleNote);
                i18n::fmt_in(
                    locale,
                    Key::ActivityCleanupDismissedStorage,
                    &[("consequence", &consequence), ("storage", storage)],
                )
            } else {
                i18n::fmt_in(
                    locale,
                    Key::ActivityCleanupDismissedPlain,
                    &[("consequence", &consequence)],
                )
            };
            (kit::StatusKind::Done, text)
        }
        Some("deleted") => (
            kit::StatusKind::Done,
            crate::views::removal_result::LeftInPlace::read_in(value, locale).map_or_else(
                || message(Key::ActivityCleanupDeleted),
                |result| {
                    let lead = message(Key::ActivityCleanupRemovalComplete);
                    format!("{lead} {}", result.words)
                },
            ),
        ),
        Some("kept") => (
            kit::StatusKind::Done,
            crate::views::removal_result::LeftInPlace::read_in(value, locale)
                .map_or_else(|| message(Key::ActivityCleanupKept), |result| result.words),
        ),
        Some("gone") if value["target"] == "playback-cache" => (
            kit::StatusKind::Done,
            i18n::t_in(locale, Key::ActivityCleanupPlaybackCacheReady).into(),
        ),
        Some("gone") => (
            kit::StatusKind::Done,
            i18n::t_in(locale, Key::ActivityCleanupAlreadyGone).into(),
        ),
        Some("in_use" | "pending") if value["waiting"].is_string() => (
            kit::StatusKind::Pending,
            super::removal_words_in(value["waiting"].as_str().unwrap_or_default(), locale),
        ),
        Some("in_use") if value["message"].is_string() => (
            kit::StatusKind::Failed,
            message(Key::ActivityCleanupStillNeedsAttention),
        ),
        _ => (
            kit::StatusKind::Failed,
            i18n::t_in(locale, Key::ActivityCleanupStillNeedsAttention).into(),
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

    #[gpui::test]
    fn discard_confirmation_relabels_without_changing_files_or_command(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::{AppContext as _, Role};
        use std::{cell::RefCell, rc::Rc};

        let (_, visual) = kit::root_window(cx, 880., 760., |_, cx| cx.new(|_| gpui::Empty));
        let name = "Synthetic {name}";
        let details = (0..6)
            .map(|i| format!("synthetic/{i}.wav"))
            .collect::<Vec<_>>()
            .join("\n");
        let command = [
            "cleanup",
            "retry",
            "session:s-0000a2",
            "--confirm-discard",
            "synthetic-token",
        ]
        .map(str::to_owned)
        .to_vec();
        let confirmed = Rc::new(RefCell::new(Vec::new()));
        visual.update(|window, cx| {
            let review = DiscardReview {
                generated: None,
                target: Target::Session("s-0000a2".into()),
                title: Some(name.into()),
                details: details.clone(),
                command: command.clone(),
            };
            let sent = confirmed.clone();
            review.open(window, cx, move |args, _, _| sent.borrow_mut().push(args));
        });
        visual.run_until_parked();
        for locale in [Locale::EnUs, Locale::PtBr, Locale::FrFr] {
            visual.update(|window, cx| {
                i18n::apply_locale(locale, cx);
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                assert_eq!(
                    tree.read(tree.find("cleanup-dismiss-title")).1,
                    i18n::fmt_in(locale, Key::ActivityDiscardTitleNamed, &[("name", name)])
                );
                assert_eq!(
                    tree.read(tree.find("cleanup-dismiss-confirm")).1,
                    i18n::t_in(locale, Key::ActivityDiscardConfirm)
                );
                for (i, path) in details.lines().take(5).enumerate() {
                    assert_eq!(
                        tree.read(tree.find(&format!("cleanup-discard-file-{i}"))).1,
                        path
                    );
                }
                assert!(tree.all("cleanup-discard-file-5").is_empty());
                assert_eq!(
                    tree.read(tree.find("cleanup-discard-more")).1,
                    i18n::t_in(locale, Key::DismissalMore)
                );
                tree.assert_button_label(
                    "confirm-copy-details",
                    i18n::t_in(locale, Key::CommonCopyDetails),
                );
            });
        }
        kit::dialog_gate::click(visual, "confirm-copy-details", Role::Button);
        assert_eq!(
            visual.read_from_clipboard().and_then(|item| item.text()),
            Some(details)
        );
        assert!(confirmed.borrow().is_empty());
        kit::dialog_gate::click(visual, "cleanup-dismiss-confirm", Role::Button);
        assert_eq!(confirmed.borrow().as_slice(), &[command]);
    }

    #[test]
    fn dismissal_distinguishes_interrupted_requests_from_kept_recordings() {
        let target = Target::Session("s-0000a2".into());
        let warning = "Some items may already have been removed.";
        let details = gpui::SharedString::from("Synthetic details\nsynthetic/audio.wav");
        for locale in [Locale::PtBr, Locale::FrFr] {
            let spec = cleanup_dismissal_spec_in(
                &target,
                Some("Synthetic"),
                CleanupDismissKind::Foreign,
                Some(warning),
                &details,
                locale,
            );
            assert!(!spec.irreversible && spec.primary_action);
            assert!(spec.title.1.contains("Synthetic"));
            assert_eq!(
                spec.warning.unwrap().1.as_ref(),
                i18n::t_in(locale, Key::CleanupWarning)
            );
            assert_eq!(
                spec.changes[0].1.as_ref(),
                i18n::t_in(locale, Key::CleanupDismissSession)
            );
            assert_eq!(spec.copy_details.as_ref(), Some(&details));
            let spec = cleanup_dismissal_spec_in(
                &target,
                None,
                CleanupDismissKind::KeepRecording,
                None,
                &details,
                locale,
            );
            assert_eq!(
                spec.title.1.as_ref(),
                i18n::t_in(locale, Key::DismissalKeep)
            );
            assert_eq!(
                spec.changes[0].1.as_ref(),
                i18n::t_in(locale, Key::CleanupSaveMeeting)
            );
            assert_eq!(
                spec.caveat.unwrap().1.as_ref(),
                i18n::t_in(locale, Key::DismissalNothingDeleted)
            );
            let value = json!({
                "state": "dismissed",
                "consequence": "BroScribe can transcribe and save this recording as a meeting.",
                "details": details.to_string(),
            });
            let (kind, words) = cleanup_feedback_in(&value, locale);
            assert_eq!(kind, kit::StatusKind::Done);
            assert!(words.ends_with(i18n::t_in(locale, Key::CleanupSaveMeeting)));
            assert_eq!(
                cleanup_result_details(&value).as_deref(),
                Some(details.as_ref())
            );
        }
    }

    #[test]
    fn r27_pending_cleanup_feedback_preserves_the_remedy_and_interrupted_warning() {
        use broscribe_core::cleanup::{Doubt, Target};

        for (reason, advice, translated, untouched) in [
            (
                Doubt::RestoreProfile,
                "Restore access to the person profile, then choose Try again.",
                Key::DeleteAdviceProfile,
                true,
            ),
            (
                Doubt::NotUpdated,
                "Restore access to the listed records, then choose Try again.",
                Key::DeleteAdviceAccess,
                false,
            ),
        ] {
            let result = json!({"state": "pending", "pending": {
                "target": Target::PlaybackCache,
                "items": [{"path": "/synthetic", "reason": reason}],
                "advice": advice, "at": broscribe_core::schema::now(), "untouched": untouched,
            }});
            let (kind, words) = cleanup_feedback(&result);
            assert_eq!(kind, kit::StatusKind::Failed);
            assert!(words.contains(advice), "{words}");
            assert_eq!(
                words.contains("Some items may already have been removed."),
                !untouched
            );
            for locale in [Locale::PtBr, Locale::FrFr] {
                let (kind, words) = cleanup_feedback_in(&result, locale);
                assert_eq!(kind, kit::StatusKind::Failed);
                assert!(words.contains(i18n::t_in(locale, translated)), "{words}");
                assert_eq!(
                    words.contains(i18n::t_in(locale, Key::CleanupWarning)),
                    !untouched,
                    "{words}"
                );
            }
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

    #[test]
    fn p3b_cleanup_feedback_in_localizes_deleted_and_kept_left_in_place_outcomes() {
        let deleted = json!({
            "state": "deleted",
            "left_in_place": [
                { "path": "/synthetic/meeting/notes.wav", "reason": "unlisted" }
            ]
        });
        assert_eq!(
            cleanup_feedback_in(&deleted, Locale::EnUs),
            (
                kit::StatusKind::Done,
                "Removal complete. These items were left in place. “notes.wav” (BroScribe has no record of creating it here).".into(),
            )
        );
        assert_eq!(
            cleanup_feedback_in(&deleted, Locale::PtBr),
            (
                kit::StatusKind::Done,
                "Remoção concluída. Estes itens foram mantidos no lugar. “notes.wav” (o BroScribe não tem registro de ter criado isto aqui).".into(),
            )
        );
        assert_eq!(
            cleanup_feedback_in(&deleted, Locale::FrFr),
            (
                kit::StatusKind::Done,
                "Suppression terminée. Ces éléments ont été laissés en place. «\u{00a0}notes.wav\u{00a0}» (BroScribe n’a aucune trace de sa création ici).".into(),
            )
        );

        // Custom CLI diagnostic message on deleted outcome is preserved alongside localized left_in_place.
        let deleted_custom = json!({
            "state": "deleted",
            "message": "Custom diagnostic note.",
            "left_in_place": [
                { "path": "/synthetic/meeting/extra.wav", "reason": "changed" }
            ]
        });
        let (_, fr_custom) = cleanup_feedback_in(&deleted_custom, Locale::FrFr);
        assert!(
            fr_custom.starts_with("Custom diagnostic note. Ces éléments ont été laissés en place.")
        );
        assert!(fr_custom.contains("extra.wav"));

        // Kept outcome with legacy audio localizes across EN / PT-BR / FR-FR.
        let kept_legacy = json!({
            "state": "kept",
            "left_in_place": [
                { "path": "/synthetic/meeting/recording.wav", "reason": "legacy_audio" }
            ]
        });
        assert_eq!(
            cleanup_feedback_in(&kept_legacy, Locale::EnUs).1,
            broscribe_core::cleanup::LEGACY_AUDIO_LEFT_MESSAGE
        );
        assert!(
            cleanup_feedback_in(&kept_legacy, Locale::PtBr)
                .1
                .starts_with("Esta gravação foi criada por uma versão anterior do BroScribe")
        );
        assert!(
            cleanup_feedback_in(&kept_legacy, Locale::FrFr)
                .1
                .starts_with("Cet enregistrement a été créé par une ancienne version de BroScribe")
        );
    }

    #[gpui::test]
    fn linux_ocr_activity_retry_restarts_directly_after_setup_closes_and_falls_back_when_installed(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::state::AppState;
        use broscribe_core::activity::{ActivityProgress, ActivityState};
        use broscribe_core::config::Config;
        use broscribe_core::library::Library;
        use broscribe_platform::fakes::FakePaths;
        use broscribe_platform::resolve_paths;
        use broscribe_platform::visual::{LINUX_OCR_MODEL_BYTES, LINUX_OCR_MODEL_ID};
        use gpui::AppContext as _;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};

        let dir = tempfile::tempdir().unwrap();
        let paths = resolve_paths(&FakePaths::new(dir.path())).unwrap();
        std::fs::create_dir_all(&paths.data_dir).unwrap();
        let library = Library::open(dir.path().join("lib")).unwrap();

        let ocr_installed = Arc::new(AtomicBool::new(false));
        let ocr_installed_c = Arc::clone(&ocr_installed);
        let pull_calls = Arc::new(AtomicUsize::new(0));
        let pull_calls_c = Arc::clone(&pull_calls);

        let mut init = crate::test_support::app_init(
            paths,
            Config::default(),
            library,
            dir.path().join("broscribe"),
        );
        init.cli = crate::test_support::fake_runner(dir.path().join("lib"), move |req, _| {
            let joined = req.full_joined();
            if joined.contains("models pull") && joined.contains(LINUX_OCR_MODEL_ID) {
                pull_calls_c.fetch_add(1, Ordering::SeqCst);
                ocr_installed_c.store(true, Ordering::SeqCst);
                return Ok(serde_json::json!({ "ok": true }));
            }
            if joined.contains("models list") {
                let state = if ocr_installed_c.load(Ordering::SeqCst) {
                    "installed"
                } else {
                    "missing"
                };
                return Ok(serde_json::json!({
                    "models": [{
                        "id": LINUX_OCR_MODEL_ID,
                        "display_name": "Ocrs Tile OCR (Linux)",
                        "roles": ["ocr"],
                        "state": state,
                        "bytes": LINUX_OCR_MODEL_BYTES
                    }]
                }));
            }
            Ok(serde_json::json!({}))
        });
        let state = cx.new(|cx| AppState::new(init, cx));

        let opened_pages: Arc<Mutex<Vec<Option<SettingsPage>>>> = Arc::new(Mutex::new(Vec::new()));
        let opened_pages_c = Arc::clone(&opened_pages);
        let _sub = cx.update(|cx| {
            cx.subscribe(&state, move |_, event: &AppEvent, _| {
                if let AppEvent::OpenSettings(page) = event {
                    opened_pages_c.lock().unwrap().push(*page);
                }
            })
        });

        // Prime the shared catalog while Setup is closed.
        state
            .read_with(cx, |s, _| s.model_catalog().clone())
            .update(cx, |catalog, cx| catalog.refresh(cx));
        cx.run_until_parked();

        let controller = cx.new(|cx| ActivityController::new(state.clone(), cx));
        let visual = cx.add_empty_window();
        let ocr_item = ActivityItem {
            id: format!("setup-linux-ocr-download:{LINUX_OCR_MODEL_ID}"),
            kind: ActivityKind::ModelDownload,
            label: "Downloading Linux OCR".into(),
            meeting: None,
            target: None,
            state: ActivityState::Failed,
            confirmation: None,
            progress: ActivityProgress {
                fraction: None,
                words: "Download failed.".into(),
            },
            started_at: broscribe_core::schema::now(),
            failure_attempt: None,
            needs_model: false,
            holds_only_copy: false,
            actions: vec![ActivityAction::app(ActivityVerb::Retry)],
            expires_at: None,
            related_meetings: Vec::new(),
            import_path: None,
            session_id: None,
            missing_model_id: None,
            copy_meta: None,
        };
        let retry = ActivityAction::app(ActivityVerb::Retry);

        // First retry while OCR is still missing and downloads are idle restarts directly.
        visual.update(|window, cx| {
            controller.update(cx, |view, cx| {
                activate_item(view, &ocr_item, &retry, window, cx);
            });
        });
        visual.run_until_parked();
        assert_eq!(pull_calls.load(Ordering::SeqCst), 1);
        assert!(opened_pages.lock().unwrap().is_empty());

        // Once installed, retry falls back to Settings › Recording without pulling again.
        visual.update(|window, cx| {
            controller.update(cx, |view, cx| {
                activate_item(view, &ocr_item, &retry, window, cx);
            });
        });
        visual.run_until_parked();
        assert_eq!(pull_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            *opened_pages.lock().unwrap(),
            vec![Some(SettingsPage::Recording)]
        );
    }
}
