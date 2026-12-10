//! Activity trigger, accessible progress rows and their permitted actions.

use crate::ui::kit::Button;
use broscribe_core::activity::{ActivityItem, ActivityKind, ActivityState, ActivityVerb};
use gpui::base::Selectable as _;
use gpui::component::button::ButtonVariants as _;
use gpui::component::{ActiveTheme as _, Sizable as _};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, Context, Div, ElementId, InteractiveElement as _, IntoElement, ParentElement,
    Role, StatefulInteractiveElement as _, Styled, Window, div,
};

use crate::jobs::activity::CommandStatus;
use crate::ui::type_scale::{TextRole, TextRoleExt as _, tabular};
use crate::ui::{Spoken, heading, icons, kit, text_line};

use super::ActivityToolbar;
use super::actions::Operation;
use super::model::{self, Row};

pub(super) fn toolbar(
    view: &ActivityToolbar,
    rows: &[Row],
    window: &Window,
    cx: &Context<ActivityToolbar>,
) -> AnyElement {
    let running = count(rows, ActivityState::Running);
    let confirmations = rows
        .iter()
        .filter(|row| {
            row.item.state == ActivityState::Queued
                && row.item.label == broscribe_core::activity::DISCARD_NEEDS_CONFIRMATION
        })
        .count();
    let waiting = count(rows, ActivityState::Queued) - confirmations;
    let foreign = rows
        .iter()
        .filter(|row| foreign_removal_needs_attention(&row.item))
        .count();
    let failed = count(rows, ActivityState::Failed) - foreign;
    let partial = count(rows, ActivityState::DoneWithProblems) + foreign;
    let attention = if partial == 1 {
        "needs attention"
    } else {
        "need attention"
    };
    let counts = [
        (running, "running"),
        (waiting, "waiting"),
        (
            confirmations,
            if confirmations == 1 {
                "needs your confirmation"
            } else {
                "need your confirmation"
            },
        ),
        (failed, "failed"),
        (partial, attention),
    ]
    .into_iter()
    .filter(|(count, _)| *count != 0)
    .map(|(count, word)| format!("{count} {word}"))
    .collect::<Vec<_>>()
    .join(" · ");
    let open = view.popover.is_open(cx);
    let expanded = if open { "expanded" } else { "collapsed" };
    let accessible_name = if counts.is_empty() {
        format!("Activity, {expanded}")
    } else {
        format!("Activity, {counts}, {expanded}")
    };
    let indicator = if failed > 0 {
        let danger = cx.theme().danger;
        div()
            .debug_selector(|| "activity-failed-indicator".into())
            .flex()
            .items_center()
            .gap(kit::SPACE_HALF)
            .child(
                gpui::svg()
                    .path(kit::StatusKind::Failed.glyph_path())
                    .size(kit::SPACE_2)
                    .text_color(danger),
            )
            .child(
                kit::badge(kit::BadgeTone::Neutral, format!("{failed} failed"), cx)
                    .bg(cx.theme().background)
                    .border_color(danger)
                    .text_color(danger)
                    .debug_selector(|| "activity-count-indicator".into()),
            )
    } else {
        let (tone, label) = if partial > 0 {
            (kit::BadgeTone::Attention, format!("{partial} {attention}"))
        } else if confirmations > 0 {
            (kit::BadgeTone::Attention, confirmations.to_string())
        } else {
            (kit::BadgeTone::Neutral, (running + waiting).to_string())
        };
        kit::badge(tone, label, cx).debug_selector(|| "activity-count-indicator".into())
    };
    let trigger = Button::new("toolbar-activity")
        .ghost()
        .selected(open)
        .track_focus(&view.opener)
        .debug_selector(|| "toolbar-activity".into())
        .accessibility_label(accessible_name)
        .icon(gpui::assets::IconName::Activity)
        .label("Activity")
        .when(!counts.is_empty(), |trigger| trigger.child(indicator))
        .on_click(cx.listener(|view, _, window, cx| view.toggle(window, cx)));
    let announcements = rows.iter().filter_map(|row| {
        let item = &row.item;
        let (role, words) = match item.state {
            ActivityState::Failed => (Role::Alert, failure_words(item)),
            ActivityState::DoneWithProblems => (Role::Status, item.label.clone()),
            ActivityState::Running => (Role::Status, row.announcement.clone()),
            ActivityState::Queued
                if item.label == broscribe_core::activity::DISCARD_NEEDS_CONFIRMATION =>
            {
                (Role::Status, pending_removal_words(item))
            }
            _ => return None,
        };
        // The stable name or failure is announced even with Activity closed.
        // The visible rows keep the changing counts and percentage non-live.
        Some(
            div()
                .id(format!("activity-announcement-{}", item.id))
                .absolute()
                .size_0()
                .spoken(role, words),
        )
    });
    div()
        .id("activity-toolbar")
        .relative()
        .flex_none()
        .children(announcements)
        .child(view.popover.render(
            "activity-popover",
            trigger,
            "Activity",
            || panel(view, rows, counts, cx).into_any_element(),
            window,
            cx,
        ))
        .into_any_element()
}

fn count(rows: &[Row], state: ActivityState) -> usize {
    rows.iter().filter(|row| row.item.state == state).count()
}

fn foreign_removal_needs_attention(item: &ActivityItem) -> bool {
    item.state == ActivityState::Failed
        && item
            .actions
            .iter()
            .any(|action| action.dismisses_foreign_cleanup())
        && !item
            .actions
            .iter()
            .any(|action| action.verb == ActivityVerb::Retry)
}

fn failure_words(item: &ActivityItem) -> String {
    // A pending removal says what needs attention and of which meeting
    // before its reason, so two of them never sound alike (R20C-4).
    if item.id.starts_with(model::CLEANUP_ROW) {
        return pending_removal_words(item);
    }
    let subject = item
        .meeting
        .as_ref()
        .map(|meeting| meeting.title.as_str())
        .or(item.target.as_deref());
    if item.progress.words == "Failed" {
        match subject {
            Some(subject) => format!("{}: {subject}.", item.label),
            None => format!("{}.", item.label),
        }
    } else if item.progress.words.starts_with(&item.label)
        || item.progress.words.starts_with("Couldn't")
    {
        item.progress.words.clone()
    } else {
        match subject {
            Some(subject) => format!("{}: {subject}. {}", item.label, item.progress.words),
            None => format!("{}. {}", item.label, item.progress.words),
        }
    }
}

pub(crate) fn pending_removal_words(item: &ActivityItem) -> String {
    match &item.meeting {
        Some(meeting) => format!("{}: {}. {}", item.label, meeting.title, item.progress.words),
        None => format!("{}. {}", item.label, item.progress.words),
    }
}

pub(crate) fn pending_removal_title(item: &ActivityItem, target_name: Option<&str>) -> String {
    let name = target_name.or_else(|| item.meeting.as_ref().map(|meeting| meeting.title.as_str()));
    name.map_or_else(
        || item.label.clone(),
        |name| format!("{} · {name}", item.label),
    )
}

pub(crate) fn cleanup_dismiss_label(item: &ActivityItem) -> &'static str {
    if item.actions.iter().any(|action| action.keeps_discard()) {
        super::actions::KEEP_RECORDING
    } else if item
        .actions
        .iter()
        .any(|action| action.verb == ActivityVerb::Retry)
    {
        super::DISMISS_LEGACY
    } else {
        super::DISMISS_FOREIGN
    }
}

fn panel(
    view: &ActivityToolbar,
    rows: &[Row],
    counts: String,
    cx: &Context<ActivityToolbar>,
) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(kit::SPACE_3)
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(kit::SPACE_2)
                .child(heading("activity-heading", "Activity").text_role(TextRole::Subheading))
                .when(!counts.is_empty(), |header| {
                    header.child(
                        text_line("activity-counts", Role::Label, counts)
                            .text_role(TextRole::Caption)
                            .text_color(cx.theme().muted_foreground),
                    )
                })
                .child(div().flex_1())
                .child(kit::focus_target(
                    Button::new("activity-close")
                        .accessibility_label("Close")
                        .icon(icons::DISMISS)
                        .ghost()
                        .small()
                        .track_focus(&view.close_focus)
                        .on_click(cx.listener(|view, _, window, cx| {
                            view.popover.dismiss(window, cx);
                        })),
                )),
        )
        .when_some(view.feedback.as_ref(), |panel, (kind, words)| {
            panel.child(kit::status_without_wait_clock(
                "activity-feedback",
                *kind,
                words.clone(),
                cx,
            ))
        })
        .when_some(view.feedback_details.clone(), |panel, details| {
            panel.child(kit::text_action(
                "activity-feedback-copy",
                "Copy details",
                cx,
                move |_, _, cx| {
                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(details.clone()));
                },
            ))
        })
        .child(
            div()
                .id("activity-jobs")
                .role(Role::List)
                .aria_label("Background jobs")
                .flex()
                .flex_col()
                .children(
                    rows.iter()
                        .enumerate()
                        .map(|(index, row)| kit::focus_target(job_row(view, row, index != 0, cx))),
                ),
        )
        .child(
            div()
                .border_t_1()
                .border_color(cx.theme().border)
                .pt(kit::SPACE_2)
                .child(meta(
                    "activity-finished-note",
                    "Finished jobs leave this list.".into(),
                    cx,
                )),
        )
}

fn job_row(
    view: &ActivityToolbar,
    row: &Row,
    divided: bool,
    cx: &Context<ActivityToolbar>,
) -> impl IntoElement {
    let item = &row.item;
    let failed = item.state == ActivityState::Failed;
    let title = item.label.clone();
    let command = view.state.read(cx).activity().read(cx).command_status(item);
    let request = match command {
        Some(CommandStatus::Sending) => Some("Sending request…"),
        Some(CommandStatus::AwaitingRefresh) => Some("Waiting for the job status to update…"),
        None => None,
    };
    let selector = format!("activity-row-{}", item.id);
    let actions = buttons(view, row, command, cx);
    let details = div()
        .flex()
        .flex_col()
        .flex_1()
        .flex_basis(gpui::rems(12.))
        .min_w_0()
        .gap(kit::SPACE_HALF)
        .child(
            text_line("job-title", Role::Label, title.clone())
                .text_role(TextRole::Label)
                .font_weight(gpui::FontWeight::SEMIBOLD),
        )
        .when_some(item.meeting.as_ref(), |row, meeting| {
            row.child(meta("job-meeting", meeting.title.clone(), cx))
        })
        .when(item.meeting.is_none(), |row| {
            row.when_some(item.target.as_ref(), |row, target| {
                row.child(meta("job-target", target.clone(), cx))
            })
        })
        .when_some(row.detail.as_ref(), |row, detail| {
            row.child(meta("job-detail", detail.clone(), cx))
        })
        .when(!failed, |row| {
            row.child(tabular(meta(
                "job-progress-words",
                item.progress.words.clone(),
                cx,
            )))
            .when_some(
                item.progress.fraction.filter(|f| f.is_finite()),
                |row, fraction| {
                    row.child(kit::progress(
                        "job-progress",
                        format!("{title} progress"),
                        fraction.clamp(0., 1.) as f32,
                    ))
                },
            )
        })
        .when_some(request, |row, request| {
            row.child(meta("job-request", request.into(), cx))
        });
    div()
        .id(format!("activity-job-{}", item.id))
        .debug_selector(move || selector.clone())
        .role(Role::ListItem)
        .aria_label(if item.id.starts_with(super::model::CLEANUP_ROW) {
            pending_removal_title(item, row.cleanup_target_name.as_deref())
        } else {
            title
        })
        .flex()
        .flex_wrap()
        .items_start()
        .gap(kit::SPACE_2)
        .pb(kit::SPACE_3)
        .when(divided, |row| {
            row.pt(kit::SPACE_3)
                .border_t_1()
                .border_color(cx.theme().border)
        })
        .child(details)
        .when(!actions.is_empty(), |row| {
            row.child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap(kit::SPACE_1)
                    .children(actions.into_iter().map(kit::focus_target)),
            )
        })
        .when(failed, |row| {
            row.child(div().w_full().child(kit::status_line_role(
                "job-failure",
                if foreign_removal_needs_attention(item) {
                    kit::StatusKind::Attention
                } else {
                    kit::StatusKind::Failed
                },
                Role::Label,
                item.progress.words.clone(),
                cx,
            )))
        })
}

fn meta(id: &'static str, words: String, cx: &App) -> impl IntoElement + Styled {
    text_line(id, Role::Label, words)
        .text_role(TextRole::Caption)
        .whitespace_normal()
        .text_color(cx.theme().muted_foreground)
}

fn buttons(
    view: &ActivityToolbar,
    row: &Row,
    command: Option<CommandStatus>,
    cx: &Context<ActivityToolbar>,
) -> Vec<Button> {
    let item = &row.item;
    let older_notice = item.id == broscribe_core::ledger::older::ROW;
    let has_folder = view
        .state
        .read(cx)
        .activity()
        .read(cx)
        .cleanup_folder(&item.id)
        .is_some();
    let mut actions = Vec::new();
    if older_notice && has_folder {
        actions.push(row_button(
            "job-show-folder".into(),
            "Show folder",
            row,
            Operation::ShowFolder,
            true,
            cx,
        ));
    }
    let mut durable_dismiss = None;
    for action in &item.actions {
        if action.verb == ActivityVerb::Dismiss {
            durable_dismiss = Some(action);
            continue;
        }
        let label = match action.verb {
            ActivityVerb::Cancel if older_notice => "OK",
            ActivityVerb::Cancel
                if action.dismisses_foreign_cleanup() || action.keeps_discard() =>
            {
                cleanup_dismiss_label(item)
            }
            ActivityVerb::Cancel
                if item.id.starts_with(model::CLEANUP_ROW)
                    || item.id == broscribe_core::activity::SCHEDULED_STORAGE_ROW =>
            {
                "Dismiss"
            }
            ActivityVerb::Cancel => "Cancel",
            ActivityVerb::Retry
                if item.kind == ActivityKind::ModelDownload
                    && !has_download_retry(view, item, cx) =>
            {
                continue;
            }
            ActivityVerb::Retry
                if item.label == broscribe_core::activity::DISCARD_NEEDS_CONFIRMATION =>
            {
                "Review discard"
            }
            ActivityVerb::Retry => "Try again",
            ActivityVerb::Open => "Open meeting",
            ActivityVerb::Discard => "Discard recording",
            ActivityVerb::Dismiss => unreachable!(),
        };
        let button = row_button(
            format!("job-{}", label.to_lowercase().replace(' ', "-")).into(),
            label,
            row,
            Operation::Item(action.clone()),
            command.is_none()
                || (command == Some(CommandStatus::AwaitingRefresh)
                    && action.verb == ActivityVerb::Open),
            cx,
        )
        .when_some(
            match label {
                "Review discard" => view.discard_review_focus.get(&item.id),
                _ if action.verb == ActivityVerb::Discard
                    || action.dismisses_foreign_cleanup()
                    || action.keeps_discard() =>
                {
                    view.dismissal_focus.get(&item.id)
                }
                _ => None,
            },
            |button, focus| button.track_focus(focus),
        );
        actions.push(button);
    }
    if row.show_import {
        actions.push(row_button(
            "job-show-import".into(),
            "Show import",
            row,
            Operation::ShowImport,
            true,
            cx,
        ));
    }
    if row.can_open_models() {
        actions.push(row_button(
            "job-models".into(),
            "Open model settings",
            row,
            Operation::OpenModels,
            true,
            cx,
        ));
    }
    for (index, id) in item.related_meetings.iter().enumerate() {
        actions.push(row_button(
            format!("job-open-related-{index}").into(),
            &format!("Open related meeting {}", index + 1),
            row,
            Operation::OpenMeeting(id.clone()),
            true,
            cx,
        ));
    }
    if !older_notice && has_folder {
        actions.push(row_button(
            "job-show-folder".into(),
            "Show folder",
            row,
            Operation::ShowFolder,
            true,
            cx,
        ));
    }
    let has_details = {
        let feed = view.state.read(cx).activity().read(cx);
        feed.cleanup_details(&item.id).is_some() || feed.job_failure_details(&item.id).is_some()
    };
    if has_details {
        actions.push(row_button(
            "job-copy-details".into(),
            "Copy details",
            row,
            Operation::CopyDetails,
            true,
            cx,
        ));
    }
    if let Some(action) = durable_dismiss {
        actions.push(row_button(
            "job-dismiss".into(),
            "Dismiss",
            row,
            Operation::Item(action.clone()),
            command.is_none(),
            cx,
        ));
    } else if row.dismissible() {
        actions.push(row_button(
            "job-dismiss".into(),
            "Dismiss",
            row,
            Operation::Dismiss(row.failure_attempt()),
            command != Some(CommandStatus::Sending),
            cx,
        ));
    }
    actions
}

fn has_download_retry(view: &ActivityToolbar, item: &ActivityItem, cx: &App) -> bool {
    view.state
        .read(cx)
        .activity()
        .read(cx)
        .download_action(&item.id, ActivityVerb::Retry)
        .is_some()
}

fn row_button(
    id: ElementId,
    label: &str,
    row: &Row,
    operation: Operation,
    enabled: bool,
    cx: &Context<ActivityToolbar>,
) -> Button {
    let item = &row.item;
    let job_id = item.id.clone();
    let target_name = row.cleanup_target_name.as_deref().or_else(|| {
        matches!(label, super::DISMISS_FOREIGN | super::DISMISS_LEGACY)
            .then(|| item.meeting.as_ref().map(|meeting| meeting.title.as_str()))
            .flatten()
    });
    let target_label = target_name.map(|name| format!("{label} for {name}"));
    let button_text = match (&target_label, label) {
        (Some(text), "Try again") => text.as_str(),
        _ => label,
    };
    let named_action = target_label
        .as_deref()
        .map(|text| format!("{text}, {}", item.label));
    kit::button(id, button_text, enabled, cx, move |view, window, cx| {
        super::actions::activate(view, &job_id, &operation, window, cx);
    })
    .small()
    .ghost()
    .accessibility_label(named_action.unwrap_or_else(|| match &item.meeting {
        Some(meeting) if label == "Open meeting" => format!("{label} {}", meeting.title),
        Some(meeting) => format!("{label}, {} · {}", item.label, meeting.title),
        None => item.target.as_deref().map_or_else(
            || {
                item.import_path.as_deref().map_or_else(
                    || format!("{label}, {}", item.label),
                    |path| format!("{label} {}", crate::views::import_sheet::file_label(path)),
                )
            },
            |target| format!("{label}, {} · {target}", item.label),
        ),
    }))
}

#[cfg(test)]
mod tests {
    use broscribe_core::activity::{
        ActivityItem, ActivityKind, ActivityMeeting, ActivityProgress, ActivityState,
    };

    use super::failure_words;

    fn row(id: &str, meeting: Option<&str>) -> ActivityItem {
        ActivityItem {
            id: format!("cleanup-recording:{id}"),
            kind: ActivityKind::Other,
            label: "Recording deletion needs attention".into(),
            meeting: meeting.map(|title| ActivityMeeting {
                id: broscribe_core::MeetingId::parse(id).unwrap(),
                title: title.into(),
            }),
            target: None,
            state: ActivityState::Failed,
            progress: ActivityProgress {
                fraction: None,
                words: "1 item may still be in use. Move the listed items…".into(),
            },
            started_at: broscribe_core::schema::now(),
            failure_attempt: Some("digest".into()),
            needs_model: false,
            holds_only_copy: false,
            actions: Vec::new(),
            expires_at: None,
            related_meetings: Vec::new(),
            import_path: None,
        }
    }

    /// R20C-4: the alert says what needs attention and of which meeting
    /// before the reason, so two meetings with the same reason are told
    /// apart.
    #[test]
    fn a_pending_removal_alert_names_what_and_which_meeting_first() {
        let first = failure_words(&row("m-000001", Some("Synthetic sync")));
        let second = failure_words(&row("m-000002", Some("Synthetic review")));
        assert!(
            first.starts_with("Recording deletion needs attention: Synthetic sync. 1 item"),
            "{first}"
        );
        assert_ne!(first, second);
    }
}
