//! User-facing Activity rows and transient worker observations.

use gpui::App;

use crate::generation::{generation_cause, generation_recovery};
use crate::jobs::{FailedJob, WorkerState, core_user_text, failure_text, stored_error};
use crate::state::AppState;
use crate::ui::format;
use crate::views::import_sheet::{ImportRuns, file_label};
use broscribe_core::MeetingId;
use broscribe_core::activity::{
    self, ActivityAction, ActivityItem, ActivityKind, ActivityMeeting, ActivityProgress,
    ActivityState, ActivityVerb, UNREADABLE_QUEUE_ROW,
};
use broscribe_core::learning::REIDENTIFY_KIND;
use broscribe_core::queue::{ENRICH_KIND, TEMPLATE_KIND, kind_label};

use super::ActivityToolbar;

#[derive(Clone, Debug, PartialEq)]
pub(super) struct JobEvents {
    running_jobs: Vec<JobLine>,
    job_failure: Option<JobFailureLine>,
    worker_starting: bool,
}

impl JobEvents {
    pub(super) fn of(state: &AppState) -> Self {
        Self {
            running_jobs: running_jobs(state),
            worker_starting: state.jobs().worker == WorkerState::Running
                && state.jobs().active.is_empty(),
            job_failure: state.shown_job_failure().map(|failed| JobFailureLine {
                job_id: failed.job_id.clone(),
                attempt: failed.failure_attempt.clone(),
                label: {
                    let kind = failed
                        .kind
                        .as_deref()
                        .map_or(ActivityKind::Other, ActivityKind::for_job);
                    let base = job_label(state, &failed.job_id, failed.kind.as_deref());
                    match failed.kind.as_deref() {
                        Some(job_kind) => kind.failed_label_for_job(job_kind, &base),
                        None => kind.failed_label(&base),
                    }
                },
                meeting: job_meeting(state, failed.meeting_id.as_ref()),
                text: failed_job_text(state, failed),
                needs_model: matches!(
                    failed.message.as_deref().and_then(stored_error),
                    Some(broscribe_core::Error::ModelMissing(_))
                ),
            }),
        }
    }
}

/// Progress events can arrive before their queue records or carry finer
/// detail. Keep the stable job name separate from that changing detail.
#[derive(Clone, Debug, PartialEq, Eq)]
struct JobLine {
    id: String,
    label: String,
    meeting: Option<ActivityMeeting>,
    words: String,
    percent: Option<u8>,
    counting: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct JobFailureLine {
    job_id: String,
    attempt: Option<String>,
    label: String,
    meeting: Option<ActivityMeeting>,
    text: String,
    needs_model: bool,
}

/// What Activity calls a job of `kind`: the core's label, naming the
/// template of a template job the user started from here (progress events
/// carry only the kind).
pub(crate) fn job_label(state: &AppState, job_id: &str, kind: Option<&str>) -> String {
    let Some(kind) = kind else {
        return "Background job".to_owned();
    };
    let input = match state.generations().template_name(job_id) {
        Some(name) => serde_json::json!({ "template_name": name }),
        None => serde_json::Value::Null,
    };
    kind_label(kind, &input)
}

pub(crate) fn failed_job_text(state: &AppState, failed: &FailedJob) -> String {
    let label = job_label(state, &failed.job_id, failed.kind.as_deref());
    let title = failed
        .meeting_id
        .as_ref()
        .and_then(|id| state.job_meeting_title(id));
    let what = match title {
        Some(title) if label != "Background job" => {
            let subject = match failed.kind.as_deref() {
                Some(ENRICH_KIND) => "generating the summary".into(),
                _ => {
                    let mut label = label;
                    if let Some(first) = label.get_mut(..1) {
                        first.make_ascii_lowercase();
                    }
                    label
                }
            };
            format!("Couldn't finish {subject} for “{title}”.")
        }
        _ => "Couldn't finish a background job.".to_owned(),
    };
    let cause = match failed.kind.as_deref() {
        Some(ENRICH_KIND | TEMPLATE_KIND) => {
            let cause = generation_cause(failed.message.as_deref().unwrap_or_default());
            generation_recovery(&cause, failed.kind.as_deref() == Some(TEMPLATE_KIND)).to_owned()
        }
        _ => failed
            .message
            .as_deref()
            .and_then(stored_error)
            .as_ref()
            .map(core_user_text)
            .or_else(|| {
                broscribe_core::activity::failed_job_cause(
                    failed.kind.as_deref().unwrap_or_default(),
                    failed.message.as_deref(),
                )
                .map(str::to_owned)
            })
            .unwrap_or_else(|| "Something went wrong.".into()),
    };
    failure_text(&what, &cause, "")
}

fn job_meeting(state: &AppState, id: Option<&MeetingId>) -> Option<ActivityMeeting> {
    let id = id?;
    Some(ActivityMeeting {
        id: id.clone(),
        title: state.job_meeting_title(id)?.to_owned(),
    })
}

fn running_jobs(state: &AppState) -> Vec<JobLine> {
    state
        .jobs()
        .active
        .iter()
        .map(|job| JobLine {
            id: job.job_id.clone(),
            label: job_label(state, &job.job_id, job.kind.as_deref()),
            meeting: job_meeting(state, job.meeting_id.as_ref()),
            words: job.message.as_deref().unwrap_or_default().trim().to_owned(),
            percent: job.fraction.and_then(format::progress_value),
            counting: job.kind.as_deref() == Some(REIDENTIFY_KIND),
        })
        .collect()
}

#[derive(Clone)]
pub(super) struct Row {
    pub(super) item: ActivityItem,
    pub(super) cleanup_target_name: Option<String>,
    pub(super) detail: Option<String>,
    pub(super) announcement: String,
    pub(super) show_import: bool,
    pub(super) open_models: bool,
    pub(super) from_queue: bool,
    pub(super) has_durable_dismiss: bool,
}

impl Row {
    pub(super) fn can_open_models(&self) -> bool {
        self.open_models
            || self.item.needs_model
            || (self.item.kind == ActivityKind::ModelDownload
                && self.item.state == ActivityState::Failed)
    }

    pub(super) fn dismissible(&self) -> bool {
        !self.has_durable_dismiss && !self.item.holds_only_copy && dismissible(&self.item)
    }

    pub(super) fn failure_attempt(&self) -> String {
        failure_attempt(&self.item)
    }
}

/// The ID prefix of a pending removal's row (`broscribe_core::activity`).
pub(super) const CLEANUP_ROW: &str = "cleanup-";

fn dismissible(item: &ActivityItem) -> bool {
    // Cleanup rows and the older-recording notice follow their persisted state.
    !item.id.starts_with(CLEANUP_ROW)
        && item.id != activity::SCHEDULED_STORAGE_ROW
        && item.id != broscribe_core::ledger::older::ROW
        && item.id != UNREADABLE_QUEUE_ROW
        && matches!(
            item.state,
            ActivityState::Failed | ActivityState::DoneWithProblems
        )
}

pub(super) fn failure_attempt(item: &ActivityItem) -> String {
    item.failure_attempt
        .clone()
        .unwrap_or_else(|| format!("local:{}", item.started_at.to_rfc3339()))
}

fn transient(
    id: String,
    label: String,
    state: ActivityState,
    meeting: Option<ActivityMeeting>,
) -> ActivityItem {
    ActivityItem {
        id,
        kind: ActivityKind::Other,
        label,
        actions: meeting
            .as_ref()
            .map(|m| ActivityAction::cli(ActivityVerb::Open, ["show", m.id.as_str()]))
            .into_iter()
            .collect(),
        meeting,
        target: None,
        state,
        confirmation: None,
        progress: ActivityProgress {
            fraction: None,
            words: String::new(),
        },
        started_at: Default::default(),
        failure_attempt: None,
        needs_model: false,
        holds_only_copy: false,
        expires_at: None,
        related_meetings: Vec::new(),
        import_path: None,
    }
}

fn visible_items(state: &AppState, events: &JobEvents, cx: &App) -> Vec<ActivityItem> {
    let feed = state.activity().read(cx);
    let mut items = feed.items().to_vec();
    for job in &events.running_jobs {
        let item = match items.iter_mut().find(|item| item.id == job.id) {
            Some(item) if matches!(item.state, ActivityState::Running | ActivityState::Queued) => {
                item
            }
            Some(_) => continue,
            None => {
                items.push(transient(
                    job.id.clone(),
                    job.label.clone(),
                    ActivityState::Running,
                    job.meeting.clone(),
                ));
                items.last_mut().expect("the transient item was just added")
            }
        };
        // An event can arrive before the fresh queue snapshot. Use its
        // finer detail while keeping durable terminal outcomes authoritative.
        // Rechecks already have readable counts in the snapshot. Their
        // progress messages are worker diagnostics, so keep them out of rows.
        let keep_report =
            job.counting && item.state == ActivityState::Running && !item.progress.words.is_empty();
        item.state = ActivityState::Running;
        if let Some(percent) = job.percent {
            item.progress.fraction = Some(f64::from(percent) / 100.);
        }
        if !keep_report {
            let words = if job.counting { "" } else { job.words.as_str() };
            item.progress.words = match (
                words.is_empty(),
                item.progress.fraction.and_then(format::progress_percent),
            ) {
                (true, None) => "In progress".into(),
                (false, None) => words.to_owned(),
                (true, Some(fraction)) => format!("{fraction} complete"),
                (false, Some(fraction)) => format!("{words} · {fraction} complete"),
            };
        }
        if item.meeting.is_none()
            && let Some(meeting) = &job.meeting
        {
            item.meeting = Some(meeting.clone());
            item.actions.push(ActivityAction::cli(
                ActivityVerb::Open,
                ["show", meeting.id.as_str()],
            ));
        }
    }
    if events.worker_starting
        && !items
            .iter()
            .any(|item| item.state == ActivityState::Running)
    {
        items.push(transient(
            "worker-starting".into(),
            "Starting background jobs…".into(),
            ActivityState::Running,
            None,
        ));
    }
    if let Some(failure) = &events.job_failure
        && !items.iter().any(|item| item.id == failure.job_id)
        && !feed.is_suppressed_failure(&failure.job_id, failure.attempt.as_deref())
    {
        let mut item = transient(
            failure.job_id.clone(),
            failure.label.clone(),
            ActivityState::Failed,
            failure.meeting.clone(),
        );
        item.failure_attempt.clone_from(&failure.attempt);
        items.push(item);
    }
    items.retain(|item| {
        !dismissible(item)
            || item.holds_only_copy
            || !state.job_failure_dismissed(&item.id, &failure_attempt(item))
    });
    items
}

pub(super) fn rows_from(
    state: &AppState,
    imports: &ImportRuns,
    events: &JobEvents,
    cx: &App,
) -> Vec<Row> {
    let feed = state.activity().read(cx);
    let mut items = visible_items(state, events, cx);
    activity::sort(&mut items);
    items
        .into_iter()
        .map(|mut item| {
            let failure = events.job_failure.as_ref().filter(|failure| {
                item.state == ActivityState::Failed
                    && failure.job_id == item.id
                    && item.failure_attempt == failure.attempt
            });
            if let Some(failure) = failure
                && !item.holds_only_copy
                && (item.progress.words.is_empty()
                    || item.progress.words == "Failed"
                    || matches!(item.kind, ActivityKind::Summary | ActivityKind::Template))
            {
                item.progress.words.clone_from(&failure.text);
            }
            let mut summary_runs = imports.summary_runs();
            let import = if let Some(id) = item
                .id
                .strip_prefix("import-sheet:")
                .and_then(|id| id.parse::<u64>().ok())
            {
                summary_runs.find(|run| run.id == id)
            } else {
                item.import_path
                    .as_ref()
                    .and_then(|path| summary_runs.find(|run| &run.path == path))
            };
            let detail = if let Some((position, total, run)) = imports.progress()
                && import.is_some_and(|import| import.id == run.id)
                && item.state == ActivityState::Running
            {
                Some(if run.is_manifest() {
                    "The manifest’s meetings are queued.".into()
                } else {
                    format!(
                        "Importing {position} of {total} · {}",
                        file_label(&run.path)
                    )
                })
            } else {
                item.import_path.as_deref().map(file_label).filter(|file| {
                    !item.label.contains(file) && !item.progress.words.contains(file)
                })
            };
            let announcement = events
                .running_jobs
                .iter()
                .find(|job| job.id == item.id)
                .filter(|job| !job.counting && !job.words.is_empty())
                .map_or_else(
                    || item.label.clone(),
                    |job| format!("{} · {}", item.label, job.words),
                );
            let from_queue = feed.is_queue_item(&item.id);
            let has_durable_dismiss = item
                .actions
                .iter()
                .any(|action| action.verb == ActivityVerb::Dismiss);
            Row {
                cleanup_target_name: feed.cleanup_target_name(&item.id).map(str::to_owned),
                item,
                detail,
                announcement,
                show_import: import.is_some(),
                open_models: failure.is_some_and(|failure| failure.needs_model),
                from_queue,
                has_durable_dismiss,
            }
        })
        .collect()
}

pub(super) fn rows(view: &ActivityToolbar, cx: &App) -> Vec<Row> {
    rows_from(view.state.read(cx), view.imports.read(cx), &view.events, cx)
}

pub(crate) fn counts_for(state: &AppState, cx: &App) -> super::ActivityCounts {
    let events = JobEvents::of(state);
    let items = visible_items(state, &events, cx);
    super::ActivityCounts::from_items(&items)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn older_recordings_notice_cannot_be_dismissed_as_a_job_failure() {
        let prompt = transient(
            broscribe_core::ledger::older::ROW.into(),
            "Older recordings".into(),
            ActivityState::DoneWithProblems,
            None,
        );
        assert!(!dismissible(&prompt));

        let failed_job = ActivityItem {
            id: "synthetic-failed-job".into(),
            ..prompt
        };
        assert!(dismissible(&failed_job));
    }
}
