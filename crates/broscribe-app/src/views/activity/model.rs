//! User-facing Activity rows and transient worker observations.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use chrono::{DateTime, FixedOffset};
use gpui::App;

use crate::generation::{TemplateName, TemplateRun, generation_recovery_in};
use crate::i18n::{self, Key, Locale, PluralKey};
use crate::jobs::activity::{
    ActivityFeed, DaemonActivitySnapshot, DownloadActivity, DownloadName, StoppedSessionPhase,
    StoppedSessionSnapshot,
};
use crate::jobs::{
    FailedJob, JobSource, WorkerNotice, WorkerState, core_user_text_in, failure_text, stored_error,
};
use crate::state::AppState;
use crate::ui::format;
use crate::views::import_sheet::{ImportRunStatus, ImportRuns, file_label};
use broscribe_core::MeetingId;
use broscribe_core::activity::{
    self, ActivityAction, ActivityCopyMeta, ActivityItem, ActivityKind, ActivityMeeting,
    ActivityProgress, ActivityState, ActivityVerb, GeneratedTitle, UNREADABLE_QUEUE_ROW,
};
use broscribe_core::learning::REIDENTIFY_KIND;
use broscribe_core::queue::{
    JobId, MANIFEST_KIND, RECORD_FINAL_KIND, RECORD_PROVISIONAL_KIND, REPROCESS_KIND, kind_label,
};
use broscribe_ipc::protocol::{JournalIssue, StoppedRecordingState};
use broscribe_ipc::recording_words;

use super::ActivityController;

/// Priority-ordered Activity sections matching D31 (`Needs you`, `In progress`,
/// `Queued`, `Done today`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ActivityGroup {
    NeedsYou,
    InProgress,
    Queued,
    DoneToday,
}

impl ActivityGroup {
    pub(crate) fn of(item: &ActivityItem) -> Self {
        match item.state {
            ActivityState::Failed | ActivityState::DoneWithProblems => Self::NeedsYou,
            ActivityState::Queued if item.confirmation.is_some() => Self::NeedsYou,
            ActivityState::Running => Self::InProgress,
            ActivityState::Queued => Self::Queued,
            ActivityState::DoneRecently | ActivityState::Stopped => Self::DoneToday,
        }
    }
}

/// Summary counts across Activity groups + SHL-F85 `WorkerState::Unavailable`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ActivitySummary {
    pub needs_you_count: usize,
    pub failure_count: usize,
    pub in_progress_count: usize,
    pub queued_count: usize,
    pub done_today_count: usize,
}

impl ActivitySummary {
    pub(crate) fn from_items<'a>(
        items: impl IntoIterator<Item = &'a ActivityItem>,
        worker: &WorkerState,
    ) -> Self {
        let mut out = Self::default();
        if matches!(worker, WorkerState::Unavailable { .. }) {
            out.needs_you_count += 1;
            out.failure_count += 1;
        }
        for item in items {
            match ActivityGroup::of(item) {
                ActivityGroup::NeedsYou => {
                    out.needs_you_count += 1;
                    if item.state == ActivityState::Failed
                        && !super::render::foreign_removal_needs_attention(item)
                    {
                        out.failure_count += 1;
                    }
                }
                ActivityGroup::InProgress => out.in_progress_count += 1,
                ActivityGroup::Queued => out.queued_count += 1,
                ActivityGroup::DoneToday => out.done_today_count += 1,
            }
        }
        out
    }
}

/// Effective runnable queue position for a non-daemon-ranked queued item,
/// adjusting for jobs already running (`excluded_running_ranks` /
/// `excluded_provisional_running_ranks`, both sorted ascending) without
/// double-counting or undercounting. During active capture (`capturing == true`),
/// provisional drafts run ahead of ordinary jobs and use `local_provisional_rank`.
pub fn effective_core_ranks(
    meta: &ActivityCopyMeta,
    capturing: bool,
    excluded_running_ranks: &[usize],
    excluded_provisional_running_ranks: &[usize],
    any_running: bool,
) -> Option<usize> {
    let (rank, excluded) = if capturing && let Some(rank) = meta.local_provisional_rank {
        (rank, excluded_provisional_running_ranks)
    } else {
        (
            meta.local_runnable_rank.or(meta.local_provisional_rank)?,
            excluded_running_ranks,
        )
    };
    let excluded_before = excluded.partition_point(|&r| r < rank);
    Some(rank.saturating_sub(excluded_before) + usize::from(any_running))
}

/// Scheduler-faithful count of tasks ahead of a queued stopped final recording.
///
/// - While capture is active (`capture_active == true`), final recording jobs
///   are deferred by the scheduler until recording stops, so an otherwise
///   zero-ahead position cannot claim "Starts next" (`None` → generic "Queued").
/// - When `daemon_ahead > 0`, the daemon's `StoppedJobClassifier` already
///   counted its own running job.
/// - When `daemon_ahead == 0` and `job_running == true` (for example, an
///   in-process local worker job or the brief window before daemon rerank),
///   at least 1 task is ahead.
pub(crate) fn stopped_tasks_ahead(
    daemon_ahead: usize,
    core_rank: Option<usize>,
    job_running: bool,
    capture_active: bool,
) -> Option<usize> {
    if capture_active {
        // Final recording jobs are deferred by the scheduler while another
        // recording is active, so do not promise a queue start position.
        return None;
    }
    let effective = if daemon_ahead > 0 {
        daemon_ahead
    } else if let Some(rank) = core_rank {
        rank + usize::from(job_running)
    } else if job_running {
        1
    } else {
        0
    };
    Some(effective)
}

/// Scheduler-faithful count of tasks ahead of a queued `item`.
pub(crate) fn tasks_ahead(
    item: &ActivityItem,
    daemon_queued_ahead: &HashMap<&str, usize>,
    capturing: bool,
    excluded_running_ranks: &[usize],
    excluded_provisional_running_ranks: &[usize],
    any_running: bool,
) -> Option<usize> {
    if item.state != ActivityState::Queued {
        return None;
    }
    if let Some(session_id) = item.session_id.as_deref()
        && let Some(&ahead) = daemon_queued_ahead.get(session_id)
    {
        let core_rank = item.copy_meta.as_ref().and_then(|meta| {
            effective_core_ranks(
                meta,
                capturing,
                excluded_running_ranks,
                excluded_provisional_running_ranks,
                false,
            )
        });
        return stopped_tasks_ahead(ahead, core_rank, any_running, capturing);
    }
    effective_core_ranks(
        item.copy_meta.as_ref()?,
        capturing,
        excluded_running_ranks,
        excluded_provisional_running_ranks,
        any_running,
    )
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct JobEvents {
    running_jobs: Vec<JobLine>,
    job_failure: Option<JobFailureLine>,
    worker_starting: bool,
    pub(super) worker_notice: Option<WorkerNotice>,
}

impl JobEvents {
    pub(super) fn of(state: &AppState, include_daemon: bool) -> Self {
        Self {
            running_jobs: running_jobs(state, include_daemon),
            worker_starting: state.jobs().worker == WorkerState::Running
                && !state
                    .jobs()
                    .active
                    .iter()
                    .any(|j| j.source == JobSource::LocalWorker),
            worker_notice: WorkerNotice::from_worker_state(&state.jobs().worker),
            job_failure: state
                .shown_job_failure(include_daemon)
                .map(|failed| JobFailureLine {
                    job_id: failed.job_id.clone(),
                    attempt: failed.failure_attempt.clone(),
                    label: {
                        let kind = failed
                            .kind
                            .as_deref()
                            .map_or(ActivityKind::Other, ActivityKind::for_job);
                        let base =
                            event_label(failed.kind.as_deref(), failed_template(state, failed));
                        match failed.kind.as_deref() {
                            Some(job_kind) => kind.failed_label_for_job(job_kind, &base),
                            None => kind.failed_label(&base),
                        }
                    },
                    meeting: job_meeting(state, failed.meeting_id.as_ref()),
                    text: failure_message(state, failed),
                    kind: failed.kind.clone(),
                    needs_model: matches!(
                        failed.message.as_deref().and_then(stored_error),
                        Some(broscribe_core::Error::ModelMissing(_))
                    ),
                    missing_model_id: failed
                        .message
                        .as_deref()
                        .and_then(activity::model_missing_id)
                        .map(str::to_owned),
                    source: failed.source,
                }),
        }
    }

    pub(super) fn job_failure_missing_model_id(&self) -> Option<&str> {
        self.job_failure
            .as_ref()
            .and_then(|f| f.missing_model_id.as_deref())
    }
}

/// Progress events can arrive before their queue records or carry finer
/// detail. Keep the stable job name separate from that changing detail.
#[derive(Clone, Debug, PartialEq, Eq)]
struct JobLine {
    id: String,
    kind: Option<String>,
    label: String,
    meeting: Option<ActivityMeeting>,
    phase: Option<SemanticText>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct JobFailureLine {
    job_id: String,
    attempt: Option<String>,
    label: String,
    meeting: Option<ActivityMeeting>,
    text: SemanticText,
    kind: Option<String>,
    needs_model: bool,
    missing_model_id: Option<String>,
    source: JobSource,
}

/// What Activity calls a job of `kind`: the core's label, naming the
/// template of a template job the user started from here (progress events
/// carry only the kind).
pub(crate) fn job_label(state: &AppState, job_id: &str, kind: Option<&str>) -> String {
    event_label(
        kind,
        state
            .generations()
            .template_name(job_id, TemplateRun::Progress),
    )
}

fn failed_template<'a>(state: &'a AppState, failed: &FailedJob) -> Option<&'a TemplateName> {
    state.generations().template_name(
        &failed.job_id,
        TemplateRun::Failure(failed.failure_attempt.as_deref()),
    )
}

fn event_label(kind: Option<&str>, template: Option<&TemplateName>) -> String {
    let kind = kind.unwrap_or_default();
    let input = match template {
        Some(name) => serde_json::json!({ "template_name": name.source() }),
        None => serde_json::Value::Null,
    };
    kind_label(kind, &input)
}

#[cfg(test)]
pub(crate) fn failed_job_text(state: &AppState, failed: &FailedJob) -> String {
    failure_message(state, failed).resolve(Locale::EnUs)
}

fn failure_message(state: &AppState, failed: &FailedJob) -> SemanticText {
    SemanticText::WorkerFailure {
        kind: failed.kind.clone().unwrap_or_default(),
        title: failed
            .meeting_id
            .as_ref()
            .and_then(|id| state.job_meeting_title(id))
            .map(str::to_owned),
        template: failed_template(state, failed).cloned(),
        stored: failed.message.clone().unwrap_or_default(),
    }
}

fn worker_failure_in(
    locale: Locale,
    kind: &str,
    title: Option<&str>,
    template: Option<&str>,
    stored: &str,
) -> String {
    let activity = ActivityKind::for_job(kind);
    let title = title.map(|title| format::job_meeting_title_in(locale, title));
    let what = match (title, activity, template) {
        (Some(title), ActivityKind::Template, Some(name)) => i18n::fmt_in(
            locale,
            Key::FeedbackGenerationActivityTemplate,
            &[("title", title), ("name", name)],
        ),
        (None, ActivityKind::Template, Some(name)) => {
            let failed = i18n::t_in(locale, Key::FeedbackGenerationActivityTemplateFailed);
            format!("{failed} · {name}.")
        }
        (Some(title), _, _) if activity != ActivityKind::Other => {
            let key = match activity {
                ActivityKind::Summary => Key::FeedbackGenerationActivitySummary,
                ActivityKind::Translation => Key::FeedbackGenerationActivityTranslation,
                ActivityKind::Template => Key::FeedbackGenerationActivityTemplateUnnamed,
                _ => Key::FeedbackGenerationActivityFailure,
            };
            i18n::fmt_in(locale, key, &[("title", title)])
        }
        _ => i18n::t_in(locale, Key::FeedbackGenerationActivityBackground).to_owned(),
    };
    let cause = match activity {
        ActivityKind::Summary | ActivityKind::Template | ActivityKind::Translation => {
            generation_recovery_in(locale, stored, activity)
        }
        _ => match stored_error(stored) {
            Some(error) => core_user_text_in(locale, &error),
            None => {
                let key = activity::failed_job_cause(kind, Some(stored))
                    .and_then(queue_cause_key)
                    .unwrap_or(Key::FeedbackGenerationUnknown);
                i18n::t_in(locale, key).to_owned()
            }
        },
    };
    failure_text(&what, &cause, "")
}

/// Match only the closed set of path-free causes returned by the core
/// projector. Never interpret a localized display string as a job state.
fn queue_cause_key(cause: &str) -> Option<Key> {
    Some(match cause {
        "A speaker model it needs isn't installed." => {
            Key::FeedbackGenerationActivityMissingSpeaker
        }
        "A search model it needs isn't installed." => Key::FeedbackGenerationActivityMissingSearch,
        "A required helper model isn't installed." => Key::FeedbackGenerationActivityMissingHelper,
        "A speaker model on this computer couldn't finish." => {
            Key::FeedbackGenerationActivityInferenceSpeaker
        }
        "A search model on this computer couldn't finish." => {
            Key::FeedbackGenerationActivityInferenceSearch
        }
        "A helper model on this computer couldn't finish." => {
            Key::FeedbackGenerationActivityInferenceHelper
        }
        "A required file or item is missing." => Key::FeedbackGenerationActivityMissingFile,
        activity::RECORDING_REPLACED => Key::FeedbackCauseRecordingChanged,
        _ => return crate::views::panel::stopped_cause_key(cause),
    })
}

fn job_meeting(state: &AppState, id: Option<&MeetingId>) -> Option<ActivityMeeting> {
    let id = id?;
    Some(ActivityMeeting {
        id: id.clone(),
        title: state.job_meeting_title(id)?.to_owned(),
    })
}

fn retention_stop_key(reason: &broscribe_ipc::RetentionStop) -> Key {
    use broscribe_ipc::RetentionStop;
    match reason {
        RetentionStop::TargetChanged => Key::MaintenanceStopRecording,
        RetentionStop::PolicyChanged => Key::MaintenanceStopPolicy,
        RetentionStop::PendingWriteFailed => Key::MaintenanceStopPending,
        RetentionStop::ProgressWriteFailed => Key::MaintenanceStopProgress,
        RetentionStop::Failed { code } if code == "library_busy" => Key::MaintenanceStopBusy,
        RetentionStop::Failed { .. } => Key::MaintenanceStopFailed,
    }
}

fn running_jobs(state: &AppState, include_daemon: bool) -> Vec<JobLine> {
    let mut seen = HashSet::new();
    state
        .jobs()
        .active
        .iter()
        .filter(|job| {
            (include_daemon || job.source != JobSource::Daemon) && seen.insert(&job.job_id)
        })
        .map(|job| JobLine {
            id: job.job_id.clone(),
            kind: job.kind.clone(),
            label: job_label(state, &job.job_id, job.kind.as_deref()),
            meeting: job_meeting(state, job.meeting_id.as_ref()),
            phase: (job.kind.as_deref() != Some(REIDENTIFY_KIND))
                .then(|| {
                    job.retention_stop
                        .as_ref()
                        .map(|reason| SemanticText::Static(retention_stop_key(reason)))
                        .or_else(|| {
                            job.message
                                .as_deref()
                                .map(str::trim)
                                .filter(|words| !words.is_empty())
                                .map(worker_phase)
                        })
                })
                .flatten(),
        })
        .collect()
}

/// Closed worker phases only. Preserve unrecognized progress from older
/// agents, but never show the diagnostic suffix of a retention error.
fn worker_phase(words: &str) -> SemanticText {
    let key = match words {
        "embedding the speaker's turns" => Key::ActivityPhaseSpeaker,
        "embedding the named transcript lines" => Key::ActivityPhaseLines,
        "embedding split speakers" => Key::ActivityPhaseSplit,
        "saving voice samples" => Key::ActivityPhaseSamples,
        "saving updated speaker centroids" => Key::ActivityPhaseVoices,
        "decoding" => Key::ActivityPhaseDecode,
        "writing the playback cache" => Key::ActivityPhaseCache,
        "Transcribing" => Key::RecordSavingTranscribing,
        _ if words.starts_with("retention after completion failed: ") => {
            Key::ActivityPhaseRetentionFailed
        }
        _ => return SemanticText::Raw(words.to_owned()),
    };
    SemanticText::Static(key)
}

/// Locale-independent semantic text for app-authored Activity rows so
/// [`super::ActivityAnnouncements`] re-translates them live on locale switches.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum SemanticText {
    Cleanup {
        name: Option<String>,
        generated: Option<GeneratedTitle>,
        words: String,
    },
    Receipt {
        key: Key,
        words: String,
    },
    RemovalList {
        damaged: bool,
    },
    Static(Key),
    Title {
        key: Key,
        title: Option<String>,
    },
    Generated(GeneratedTitle),
    Recheck {
        status: Box<Self>,
        counts: Box<broscribe_core::learning::LearningCounts>,
    },
    FolderConflict {
        folders: String,
    },
    WorkerFailure {
        kind: String,
        title: Option<String>,
        template: Option<TemplateName>,
        stored: String,
    },
    Template {
        name: TemplateName,
        terminal: Option<Key>,
    },
    GenerationFailure {
        kind: ActivityKind,
        heading: Box<Self>,
        stored: String,
    },
    FinalSave {
        prefix: &'static str,
        recovery: &'static str,
    },
    ImportFailure {
        name: String,
        cause: crate::jobs::CliError,
    },
    Downloading(DownloadName),
    DownloadFailure(crate::model_catalog::DownloadFailure),
    WithProfile(Box<Self>),
    WithMissingCapture(Box<Self>),
    Label {
        key: Key,
        name: String,
    },
    Raw(String),
}

impl SemanticText {
    pub(super) fn includes_failure_heading(&self) -> bool {
        match self {
            Self::WorkerFailure { .. }
            | Self::GenerationFailure { .. }
            | Self::ImportFailure { .. }
            | Self::DownloadFailure(_)
            | Self::Static(Key::ActivityDaemonFailedWords) => true,
            Self::WithProfile(detail) | Self::Recheck { status: detail, .. } => {
                detail.includes_failure_heading()
            }
            _ => false,
        }
    }

    pub(super) fn resolve(&self, locale: Locale) -> String {
        match self {
            Self::Static(key) => i18n::t_in(locale, *key).to_owned(),
            Self::Receipt { key, words } => super::receipts::words_in(locale, *key, words),
            Self::Cleanup {
                name,
                generated,
                words,
            } => super::cleanup::detail_in(words, name.as_deref(), *generated, locale),
            Self::RemovalList { damaged } => super::cleanup::list_problem_in(*damaged, locale),
            Self::Title { key, title } => i18n::fmt_in(
                locale,
                *key,
                &[(
                    "title",
                    title
                        .as_deref()
                        .unwrap_or_else(|| i18n::t_in(locale, Key::CommonUntitledMeeting)),
                )],
            ),
            Self::Generated(title) => generated_title_in(*title, locale),
            Self::Recheck { status, counts } => {
                with_counts(locale, status.resolve(locale), counts, true)
            }
            Self::FolderConflict { folders } => i18n::fmt_in(
                locale,
                Key::ActivityDaemonFolderConflict,
                &[("folders", &format_conflict_folders(folders, locale))],
            ),
            Self::WorkerFailure {
                kind,
                title,
                template,
                stored,
            } => worker_failure_in(
                locale,
                kind,
                title.as_deref(),
                template.as_ref().map(|name| name.text_in(locale)),
                stored,
            ),
            Self::Template { name, terminal } => {
                let name = name.text_in(locale);
                match terminal {
                    Some(key) => format!("{} · {name}", i18n::t_in(locale, *key)),
                    None => i18n::fmt_in(
                        locale,
                        Key::FeedbackGenerationActivityTemplateNamed,
                        &[("title", name)],
                    ),
                }
            }
            Self::GenerationFailure {
                kind,
                heading,
                stored,
            } => {
                let heading = heading.resolve(locale);
                let cause = generation_recovery_in(locale, stored, *kind);
                failure_text(&format!("{heading}."), &cause, "")
            }
            Self::FinalSave { prefix, recovery } => {
                crate::views::panel::final_save_text_in(locale, prefix, recovery)
            }
            Self::ImportFailure { name, cause } => {
                crate::views::import_sheet::failure_words(locale, name, cause)
            }
            Self::Downloading(name) => name.running_in(locale),
            Self::DownloadFailure(failure) => failure.words_in(locale),
            Self::WithProfile(detail) => with_profile(locale, &detail.resolve(locale)),
            Self::WithMissingCapture(detail) => failure_text(
                &detail.resolve(locale),
                "",
                i18n::t_in(locale, Key::FeedbackGenerationActivityCaptureMissing),
            ),
            Self::Label { key, name } => format!("{} · {name}", i18n::t_in(locale, *key)),
            Self::Raw(text) => text.clone(),
        }
    }
}

#[derive(Clone, PartialEq)]
pub(super) struct Row {
    pub(super) item: ActivityItem,
    pub(super) cleanup_target_name: Option<String>,
    pub(super) detail: Option<String>,
    /// Semantic label key for app-authored rows (`worker-starting`, daemon
    /// discarding/saving/failed rows) so announcements localize live.
    pub(super) announcement_label: Option<SemanticText>,
    /// Stable, non-counting running detail (without changing progress
    /// percentages) for locale-independent screen-reader announcements.
    pub(super) announcement_detail: Option<SemanticText>,
    /// Pre-enrichment failure detail (semantic for app-authored daemon/journal
    /// fallback text, raw for core/diagnostic text) so lazy `ModelDisplayNames`
    /// resolution updates visible copy without triggering a duplicate `Role::Alert`
    /// and locale switches re-translate app-authored failure copy live.
    pub(super) announcement_failure_detail: SemanticText,
    pub(super) show_import: bool,
    pub(super) open_models: bool,
    pub(super) from_queue: bool,
    pub(super) has_durable_dismiss: bool,
    pub(super) tasks_ahead: Option<usize>,
}

impl Row {
    pub(super) fn can_open_models(&self) -> bool {
        self.open_models
            || self.item.needs_model
            || (self.item.kind == ActivityKind::ModelDownload
                && self.item.state == ActivityState::Failed)
    }

    pub(super) fn daemon_managed_non_dismissible(&self) -> bool {
        self.item
            .copy_meta
            .as_ref()
            .is_some_and(|meta| meta.daemon_managed_non_dismissible)
    }

    pub(super) fn dismissible(&self) -> bool {
        !self.daemon_managed_non_dismissible()
            && !self.has_durable_dismiss
            && !self.item.holds_only_copy
            && dismissible(&self.item)
    }

    pub(super) fn failure_attempt(&self) -> String {
        failure_attempt(&self.item)
    }
}

/// The ID prefix of a pending removal's row (`broscribe_core::activity`).
pub(super) const CLEANUP_ROW: &str = "cleanup-";

pub(crate) fn is_active_recording(item: &ActivityItem) -> bool {
    item.id.starts_with("daemon-recording:")
}

/// Prefer the explicit name. A legacy label alone cannot distinguish
/// a custom template called "template" from a run with no name.
fn job_heading(
    kind: ActivityKind,
    state: ActivityState,
    label: &str,
    job_kind: Option<&str>,
    template: Option<TemplateName>,
) -> Option<SemanticText> {
    use ActivityKind::*;
    use ActivityState::*;
    let key = match (kind, state) {
        (Summary, Failed) => Key::FeedbackGenerationActivitySummaryFailed,
        (Template, Failed) => Key::FeedbackGenerationActivityTemplateFailed,
        (Translation, Failed) => Key::FeedbackGenerationActivityTranslationFailed,
        (Transcription, Failed) if job_kind == Some(RECORD_PROVISIONAL_KIND) => {
            Key::FeedbackGenerationActivityDraftFailed
        }
        (Transcription, Failed) if label == activity::FINAL_SAVE_FAILED => {
            Key::FeedbackAgentSaveAttention
        }
        (Transcription, Failed) => Key::FeedbackGenerationActivityTranscriptionFailed,
        (Import, Failed) => Key::FeedbackGenerationActivityImportFailed,
        (VoiceLearning, Failed) => Key::FeedbackGenerationActivityVoiceFailed,
        (SearchRefresh, Failed) => Key::FeedbackGenerationActivitySearchFailed,
        (SpeakerRecheck, Failed) => Key::FeedbackGenerationActivitySpeakerFailed,
        (PlaybackPreparation, Failed) => Key::FeedbackGenerationActivityPlaybackFailed,
        (Other, Failed) => Key::FeedbackGenerationActivityJobFailed,
        (Transcription, DoneRecently) => Key::ActivityJobTranscribed,
        (Import, DoneRecently) => match label {
            "Meeting import complete" => Key::FeedbackImportMeetingsDone,
            "Recording import complete" => Key::FeedbackImportRecordingDone,
            _ => Key::ActivityJobImported,
        },
        (VoiceLearning, DoneRecently) => Key::ActivityJobLearned,
        (SpeakerRecheck, DoneRecently) => Key::ActivityJobRechecked,
        (PlaybackPreparation, DoneRecently) => Key::ActivityJobPlaybackReady,
        (SearchRefresh, DoneRecently) => Key::ActivityJobRefreshed,
        (Other, DoneRecently) => Key::ActivityJobFinished,
        (Summary, DoneRecently) => Key::FeedbackGenerationActivitySummaryDone,
        (Template, DoneRecently) => Key::FeedbackGenerationActivityTemplateDone,
        (Translation, DoneRecently) => Key::FeedbackGenerationActivityTranslationDone,
        (Transcription, Running | Queued | Stopped) => match job_kind {
            Some(RECORD_PROVISIONAL_KIND) => Key::ActivityJobDraft,
            Some(REPROCESS_KIND) => Key::ActivityJobReprocess,
            _ => Key::ActivityJobRecording,
        },
        (Import, Running | Queued | Stopped) => {
            if job_kind == Some(MANIFEST_KIND) {
                Key::FeedbackImportMeetings
            } else if let Some(name) = label
                .strip_prefix("Importing ")
                .filter(|name| *name != "and transcribing a recording")
            {
                return Some(SemanticText::Title {
                    key: Key::ActivityJobImportFile,
                    title: Some(name.into()),
                });
            } else {
                Key::ActivityJobImport
            }
        }
        (VoiceLearning, Running | Queued | Stopped) => Key::ActivityJobLearn,
        (SpeakerRecheck, Running | Queued | Stopped) => Key::PeopleRecheckChecking,
        (PlaybackPreparation, Running | Queued | Stopped) => Key::ActivityJobPlayback,
        (SearchRefresh, Running | Queued | Stopped) => Key::ActivityJobRefresh,
        (Other, Running | Queued | Stopped) => Key::ActivityJobBackground,
        (Summary, Running | Queued | Stopped) => Key::FeedbackGenerationActivitySummaryRunning,
        (Template, Running | Queued | Stopped) => {
            if let Some(name) = template.or_else(|| {
                label
                    .strip_prefix("Running ")
                    .filter(|name| *name != "template")
                    .map(TemplateName::from)
            }) {
                return Some(SemanticText::Template {
                    name,
                    terminal: None,
                });
            }
            return Some(SemanticText::Static(
                Key::FeedbackGenerationActivityTemplateRunning,
            ));
        }
        (Translation, Running | Queued | Stopped) => {
            if let Some(language) = label
                .strip_prefix("Translating to ")
                .filter(|lang| *lang != "another language")
            {
                return Some(SemanticText::Title {
                    key: Key::FeedbackGenerationActivityTranslationNamed,
                    title: Some(language.to_owned()),
                });
            }
            Key::FeedbackGenerationActivityTranslationRunning
        }
        _ => return None,
    };
    if kind == Template
        && let Some(name) = template
    {
        return Some(SemanticText::Template {
            name,
            terminal: Some(key),
        });
    }
    if matches!(kind, Template | Import)
        && let Some((_, name)) = label.split_once(" · ")
    {
        return Some(SemanticText::Label {
            key,
            name: name.to_owned(),
        });
    }
    Some(SemanticText::Static(key))
}

/// Only wire copy from the core queue is interpreted here. App-generated
/// daemon rows use their StoppedSessionPhase directly.
fn is_generic_queued_words(words: &str) -> bool {
    if matches!(words, "" | "Queued" | "Waiting" | "Waiting to save") {
        return true;
    }
    let Some((prefix, rank)) = words.split_once(" · ") else {
        return false;
    };
    let Some((n, suffix)) = rank.split_once(' ') else {
        return false;
    };
    n.parse::<usize>().is_ok()
        && matches!(
            (prefix, suffix),
            ("Queued", "job ahead" | "jobs ahead") | ("Waiting", "task ahead" | "tasks ahead")
        )
}

/// Shared non-empty folder lookup used by both `render.rs` (button visibility)
/// and `actions.rs` (`Operation::ShowFolder`) so they never disagree.
pub(super) fn reveal_folder_path(feed: &ActivityFeed, item: &ActivityItem) -> Option<PathBuf> {
    feed.cleanup_folder(&item.id)
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .or_else(|| {
            feed.job_failure_details(&item.id)
                .and_then(|d| d.frozen_journal_folder.as_deref())
                .filter(|p| !p.as_os_str().is_empty())
                .map(Path::to_path_buf)
        })
        .or_else(|| {
            let sid = item.session_id.as_deref()?;
            feed.daemon_activity()?.stopped.iter().find_map(|s| {
                (s.session_id == sid)
                    .then_some(s.frozen_journal_folder.as_deref())
                    .flatten()
                    .filter(|p| !p.as_os_str().is_empty())
                    .map(Path::to_path_buf)
            })
        })
}

pub(super) const WORKER_STARTING_ROW: &str = "worker-starting";

pub(super) fn group_band_id(group: ActivityGroup) -> &'static str {
    match group {
        ActivityGroup::NeedsYou => "activity-group-needs-you",
        ActivityGroup::InProgress => "activity-group-in-progress",
        ActivityGroup::Queued => "activity-group-queued",
        ActivityGroup::DoneToday => "activity-group-done-today",
    }
}

pub(super) fn button_element_id(kind: ButtonIdKind) -> gpui::ElementId {
    match kind {
        ButtonIdKind::Ok => "job-ok".into(),
        ButtonIdKind::KeepRecording => "job-keep-recording".into(),
        ButtonIdKind::DismissForeign => "job-dismiss-request-from-another-profile".into(),
        ButtonIdKind::DismissLegacy => "job-dismiss-older-request".into(),
        ButtonIdKind::Dismiss => "job-dismiss".into(),
        ButtonIdKind::Cancel => "job-cancel".into(),
        ButtonIdKind::ReviewDiscard => "job-review-discard".into(),
        ButtonIdKind::TryAgain => "job-try-again".into(),
        ButtonIdKind::OpenMeeting => "job-open-meeting".into(),
        ButtonIdKind::OpenRecording => "job-open-recording".into(),
        ButtonIdKind::DiscardRecording => "job-discard-recording".into(),
        ButtonIdKind::ShowImport => "job-show-import".into(),
        ButtonIdKind::OpenModels => "job-models".into(),
        ButtonIdKind::OpenRelated(index) => format!("job-open-related-{index}").into(),
        ButtonIdKind::ShowFolder => "job-show-folder".into(),
        ButtonIdKind::CopyDetails => "job-copy-details".into(),
    }
}

#[derive(Clone, Copy)]
pub(super) enum ButtonIdKind {
    Ok,
    KeepRecording,
    DismissForeign,
    DismissLegacy,
    Dismiss,
    Cancel,
    ReviewDiscard,
    TryAgain,
    OpenMeeting,
    OpenRecording,
    DiscardRecording,
    ShowImport,
    OpenModels,
    OpenRelated(usize),
    ShowFolder,
    CopyDetails,
}

fn dismissible(item: &ActivityItem) -> bool {
    // Cleanup rows, daemon-managed issues/blocked discards, and the older-recording
    // notice follow their persisted/daemon state and cannot be dismissed locally.
    !item
        .copy_meta
        .as_ref()
        .is_some_and(|meta| meta.daemon_managed_non_dismissible)
        && !item.id.starts_with(CLEANUP_ROW)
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
        session_id: None,
        missing_model_id: None,
        copy_meta: None,
    }
}

fn recording_display_title(title: Option<&str>, locale: Locale) -> &str {
    format::job_meeting_title_in(locale, title.unwrap_or_default().trim())
}

pub(crate) fn generated_title(item: &ActivityItem) -> Option<GeneratedTitle> {
    item.copy_meta.as_ref()?.generated_title
}

pub(crate) fn generated_title_in(title: GeneratedTitle, locale: Locale) -> String {
    match title {
        GeneratedTitle::Meeting | GeneratedTitle::Recording(None) => {
            i18n::t_in(locale, Key::CommonUntitledMeeting).into()
        }
        GeneratedTitle::Recording(Some(started)) => {
            format::recording_from_local_in(locale, started)
        }
    }
}

fn apply_journal_issue_overlay(
    item: &mut ActivityItem,
    issue: &JournalIssue,
    stopped: Option<&StoppedSessionSnapshot>,
    locale: Locale,
) {
    let meta = item.copy_meta.get_or_insert_with(ActivityCopyMeta::default);
    meta.daemon_managed_non_dismissible = true;
    item.expires_at = None;
    item.needs_model = false;
    item.missing_model_id = None;
    // Strip durable Dismiss from daemon-managed rows so neither UI buttons nor
    // stale Operation::Item(Dismiss) callbacks can dismiss them.
    item.actions.retain(|a| a.verb != ActivityVerb::Dismiss);

    if issue.corrupt {
        // Tier A: corrupt journal -> Failed in NeedsYou, no Retry, keep Discard
        // ONLY if existing capability checks already granted it.
        item.state = ActivityState::Failed;
        item.actions.retain(|a| a.verb != ActivityVerb::Retry);
        item.progress.fraction = None;
        item.progress.words = i18n::t_in(locale, Key::ActivityDaemonCorruptJournal).to_owned();
    } else if recording_words::journal_library_issue(&issue.code).is_some() {
        // Tier B: LibraryBlocked -> DoneWithProblems (attention, excluded from
        // failure_count), checked BEFORE automatic retrying.
        item.state = ActivityState::DoneWithProblems;
        item.actions
            .retain(|a| !matches!(a.verb, ActivityVerb::Retry | ActivityVerb::Discard));
        item.progress.fraction = None;
        item.progress.words = crate::views::panel::library_blocked_text_in(
            issue.code == recording_words::JOURNAL_LIBRARY_UNKNOWN,
            locale,
        )
        .to_owned();
    } else {
        // Tier C: transient I/O issue auto-retried by sweep_orphans -> Queued.
        item.state = ActivityState::Queued;
        item.actions
            .retain(|a| !matches!(a.verb, ActivityVerb::Retry | ActivityVerb::Discard));
        item.progress.fraction = None;
        item.progress.words = i18n::t_in(locale, Key::ActivityDaemonAutoRetry).to_owned();
    }
    if item.label.is_empty()
        && let Some(stopped) = stopped
    {
        item.label = recording_display_title(stopped.title.as_deref(), locale).into();
    }
}

fn format_conflict_folders(paths: &str, locale: Locale) -> String {
    paths
        .lines()
        .map(|p| i18n::fmt_in(locale, Key::NotifyDetectedNamed, &[("title", p)]))
        .collect::<Vec<_>>()
        .join(", ")
}

fn daemon_discarding_item(
    stopped: &StoppedSessionSnapshot,
    inspection_error: Option<&str>,
    locale: Locale,
) -> ActivityItem {
    let title = recording_display_title(stopped.title.as_deref(), locale);
    let (state, label, words) = match inspection_error {
        None => (
            ActivityState::Running,
            i18n::fmt_in(
                locale,
                Key::ActivityDaemonDiscardingTitle,
                &[("title", title)],
            ),
            i18n::t_in(locale, Key::ActivityDaemonDiscardingWords).to_owned(),
        ),
        Some(err) => (
            ActivityState::DoneWithProblems,
            i18n::fmt_in(
                locale,
                Key::ActivityDaemonDiscardAttentionTitle,
                &[("title", title)],
            ),
            crate::jobs::refusal_text_in(locale, err),
        ),
    };
    ActivityItem {
        id: format!("daemon-discard:{}", stopped.session_id),
        kind: ActivityKind::Other,
        label,
        meeting: None,
        target: None, // The heading already includes the recording title.
        state,
        confirmation: None,
        progress: ActivityProgress {
            fraction: None,
            words,
        },
        started_at: stopped.stopped_at.fixed_offset(),
        failure_attempt: None,
        needs_model: false,
        holds_only_copy: false,
        actions: Vec::new(),
        expires_at: None,
        related_meetings: Vec::new(),
        import_path: None,
        session_id: Some(stopped.session_id.clone()),
        missing_model_id: None,
        copy_meta: Some(ActivityCopyMeta {
            daemon_managed_non_dismissible: true,
            ..Default::default()
        }),
    }
}

fn stopped_failure_detail(
    stopped: &StoppedSessionSnapshot,
    error: Option<&str>,
) -> Option<SemanticText> {
    if let Some(paths) = stopped.conflict_paths.as_deref() {
        return Some(SemanticText::FolderConflict {
            folders: paths.to_owned(),
        });
    }
    if let Some((prefix, recovery)) = activity::final_save_recovery(error) {
        return Some(SemanticText::FinalSave { prefix, recovery });
    }
    recording_words::transcription_cause(error)
        .and_then(crate::views::panel::stopped_cause_key)
        .map(SemanticText::Static)
}

fn daemon_stopped_fallback_item(stopped: &StoppedSessionSnapshot, locale: Locale) -> ActivityItem {
    let title = recording_display_title(stopped.title.as_deref(), locale);
    let final_job_id = JobId::for_key(RECORD_FINAL_KIND, &stopped.session_id).to_string();
    let saving_title = || i18n::fmt_in(locale, Key::ActivityDaemonSavingTitle, &[("title", title)]);
    let (state, label, words, needs_model, missing_model_id) = match &stopped.phase {
        StoppedSessionPhase::Queued { ahead } => {
            let words = if *ahead == 0 {
                i18n::t_in(locale, Key::ActivityDaemonWaitingToSave).to_owned()
            } else {
                i18n::plural_in(locale, PluralKey::ActivityDaemonWaitingAhead, *ahead as u64)
            };
            (ActivityState::Queued, saving_title(), words, false, None)
        }
        StoppedSessionPhase::Running => (
            ActivityState::Running,
            saving_title(),
            i18n::t_in(locale, Key::ActivityDaemonSavingWords).to_owned(),
            false,
            None,
        ),
        StoppedSessionPhase::Retrying { attempts, error } => {
            if stopped.phase.is_recovery_placeholder() {
                // Recovery placeholder (`attempts == 0 && error == None`) maps
                // to queued/saving presentation, never "Retrying".
                (
                    ActivityState::Queued,
                    saving_title(),
                    i18n::t_in(locale, Key::ActivityDaemonWaitingToSave).to_owned(),
                    false,
                    None,
                )
            } else {
                let cause = stopped_failure_detail(stopped, error.as_deref())
                    .map(|detail| detail.resolve(locale));
                let attempts_str = format::integer_in(locale, *attempts as usize);
                let words = match cause {
                    Some(c) => i18n::fmt_in(
                        locale,
                        Key::ActivityDaemonRetryingCause,
                        &[("attempts", &attempts_str), ("cause", &c)],
                    ),
                    None => i18n::fmt_in(
                        locale,
                        Key::ActivityDaemonRetryingWords,
                        &[("attempts", &attempts_str)],
                    ),
                };
                (
                    ActivityState::Queued,
                    saving_title(),
                    words,
                    activity::error_needs_model(error.as_deref()),
                    error
                        .as_deref()
                        .and_then(activity::model_missing_id)
                        .map(str::to_owned),
                )
            }
        }
        StoppedSessionPhase::Failed { error } => {
            let cause = stopped_failure_detail(stopped, error.as_deref())
                .unwrap_or(SemanticText::Static(Key::ActivityDaemonFailedWords))
                .resolve(locale);
            (
                ActivityState::Failed,
                i18n::fmt_in(locale, Key::ActivityDaemonFailedTitle, &[("title", title)]),
                cause,
                activity::error_needs_model(error.as_deref()),
                error
                    .as_deref()
                    .and_then(activity::model_missing_id)
                    .map(str::to_owned),
            )
        }
        StoppedSessionPhase::Discarding { inspection_error } => {
            return daemon_discarding_item(stopped, inspection_error.as_deref(), locale);
        }
    };
    ActivityItem {
        id: final_job_id,
        kind: ActivityKind::Transcription,
        label,
        meeting: None,
        // The daemon-only heading already names the recording.
        target: None,
        state,
        confirmation: None,
        progress: ActivityProgress {
            fraction: None,
            words,
        },
        started_at: stopped.stopped_at.fixed_offset(),
        failure_attempt: None,
        needs_model,
        holds_only_copy: false,
        actions: Vec::new(),
        expires_at: None,
        related_meetings: Vec::new(),
        import_path: None,
        session_id: Some(stopped.session_id.clone()),
        missing_model_id,
        copy_meta: Some(ActivityCopyMeta {
            daemon_managed_non_dismissible: true,
            ..ActivityCopyMeta::default()
        }),
    }
}

fn queue_failure_detail(
    item: &ActivityItem,
    stored: Option<&str>,
    event: Option<&SemanticText>,
    heading: Option<&SemanticText>,
) -> Option<SemanticText> {
    let meta = item.copy_meta.as_ref();
    if meta.is_some_and(|meta| meta.daemon_managed_non_dismissible) {
        return None;
    }
    let generation = matches!(
        item.kind,
        ActivityKind::Summary | ActivityKind::Template | ActivityKind::Translation
    );
    let mut detail = if let Some((prefix, recovery)) = meta.and_then(|m| m.final_save) {
        SemanticText::FinalSave { prefix, recovery }
    } else if item.holds_only_copy {
        if item.kind != ActivityKind::Import {
            return None;
        }
        SemanticText::Static(Key::FeedbackImportKeptFile)
    } else if let Some(meta) = meta.filter(|m| m.missing_capture) {
        match meta.cause.as_deref() {
            Some(cause) => SemanticText::WithMissingCapture(Box::new(SemanticText::Static(
                queue_cause_key(cause)?,
            ))),
            None => SemanticText::Static(Key::FeedbackGenerationActivityCaptureMissing),
        }
    } else if let Some(event) = event
        && (generation || item.progress.words.is_empty())
    {
        // This detail is also spoken on its own. Use the same template
        // as the queue heading even when the worker had no matching watch.
        let mut detail = event.clone();
        if let (
            SemanticText::WorkerFailure { template, .. },
            Some(SemanticText::Template { name, .. }),
        ) = (&mut detail, heading)
        {
            *template = Some(name.clone());
        }
        detail
    } else if generation && let Some(stored) = stored.filter(|s| !s.trim().is_empty()) {
        SemanticText::GenerationFailure {
            kind: item.kind,
            heading: Box::new(
                heading
                    .cloned()
                    .unwrap_or_else(|| SemanticText::Raw(item.label.clone())),
            ),
            stored: stored.to_owned(),
        }
    } else {
        // Keep richer recovery instructions from the core projector intact.
        // Match only the closed English forms from that projector.
        let meta = meta?;
        // A final save on another profile has a recovery cause in metadata,
        // but the queue withholds the local instructions from its subtitle.
        let cause =
            if item.label == activity::FINAL_SAVE_FAILED && meta.profile_explanation.is_some() {
                activity::FAILED_PLACEHOLDER
            } else {
                meta.cause
                    .as_deref()
                    .unwrap_or(activity::FAILED_PLACEHOLDER)
            };
        let suffix = item
            .progress
            .words
            .strip_prefix(cause)?
            .trim_start_matches('.')
            .trim();
        if !suffix.is_empty() && meta.recheck.is_none() && meta.profile_explanation != Some(suffix)
        {
            return None;
        }
        let key = if cause == activity::FAILED_PLACEHOLDER {
            Key::ActivityBadgeFailed
        } else {
            queue_cause_key(cause)?
        };
        SemanticText::Static(key)
    };
    if let Some(counts) = meta.and_then(|m| m.recheck.as_ref()) {
        detail = SemanticText::Recheck {
            status: Box::new(detail),
            counts: counts.clone(),
        };
    }
    if meta.is_some_and(|meta| meta.profile_explanation.is_some()) {
        detail = SemanticText::WithProfile(Box::new(detail));
    }
    Some(detail)
}

fn enrich_missing_model_words(state: &AppState, item: &mut ActivityItem, locale: Locale) {
    let Some(model_id) = item.missing_model_id.as_deref() else {
        return;
    };
    let Some(display_name) = state.model_display_name(model_id) else {
        return;
    };
    let specific = i18n::fmt_in(
        locale,
        Key::ActivityStateModelNotInstalled,
        &[("name", display_name)],
    );
    for key in [
        Key::FeedbackAgentModelMissing,
        Key::FeedbackGenerationActivityMissingSpeaker,
        Key::FeedbackGenerationActivityMissingSearch,
        Key::FeedbackGenerationActivityMissingHelper,
    ] {
        let generic = i18n::t_in(locale, key);
        if item.progress.words.contains(generic) {
            item.progress.words = item.progress.words.replacen(generic, &specific, 1);
            break;
        }
    }
}

fn with_counts(
    locale: Locale,
    status: String,
    counts: &broscribe_core::learning::LearningCounts,
    pending: bool,
) -> String {
    let report = crate::learning::activity_recheck_in(locale, counts, pending);
    if report.is_empty() {
        status
    } else {
        format!("{} {report}", crate::jobs::sentence(&status))
    }
}

fn with_profile(locale: Locale, status: &str) -> String {
    failure_text(
        &crate::jobs::sentence(status),
        "",
        i18n::t_in(locale, Key::FeedbackGenerationActivityForeign),
    )
}

pub(super) fn queue_position_in(locale: Locale, ahead: usize) -> String {
    if ahead == 0 {
        i18n::t_in(locale, Key::ActivityQueuedNext).to_owned()
    } else {
        i18n::plural_in(locale, PluralKey::ActivityQueuedAhead, ahead as u64)
    }
}

/// Queue subtitles can append recovery advice, a speaker report or a profile warning.
/// Rebuild them from display metadata, without parsing names or report prose.
fn localize_queue_progress(item: &mut ActivityItem, locale: Locale, ahead: Option<usize>) {
    let Some(meta) = item.copy_meta.as_ref() else {
        return;
    };
    let words = &item.progress.words;
    let base = if meta.final_save.is_some()
        || meta.recheck.is_some()
        || meta.profile_explanation.is_some()
    {
        words
            .split_once(". ")
            .map_or(words.as_str(), |(status, _)| status)
    } else {
        words
    };
    let text = match item.state {
        ActivityState::Running
            if base == "In progress"
                || (item.progress.fraction.is_some() && base.ends_with("% complete")) =>
        {
            format_running_progress_words(
                "",
                item.progress
                    .fraction
                    .and_then(|fraction| format::progress_percent_in(locale, fraction)),
                locale,
            )
        }
        ActivityState::Queued if base == "Waiting to retry" => {
            i18n::t_in(locale, Key::FeedbackGenerationActivityRetrying).to_owned()
        }
        ActivityState::Queued if base == "Waiting for the previous worker to release the job" => {
            i18n::t_in(locale, Key::FeedbackGenerationActivityStalled).to_owned()
        }
        ActivityState::Queued if is_generic_queued_words(base) => ahead
            .filter(|_| meta.profile_explanation.is_none())
            .map_or_else(
                || i18n::t_in(locale, Key::ActivityBadgeQueued).to_owned(),
                |ahead| queue_position_in(locale, ahead),
            ),
        ActivityState::Stopped if base == "Stopped" => {
            i18n::t_in(locale, Key::ActivityBadgeStopped).to_owned()
        }
        ActivityState::DoneRecently if base == "Done" => {
            i18n::t_in(locale, Key::ActivityBadgeDone).to_owned()
        }
        _ => return,
    };
    let text = if let Some((prefix, recovery)) = meta.final_save {
        let advice = crate::views::panel::final_save_text_in(locale, prefix, recovery);
        format!("{} {advice}", crate::jobs::sentence(&text))
    } else {
        text
    };
    set_progress_with_report(item, text, locale);
}

fn set_progress_with_report(item: &mut ActivityItem, mut text: String, locale: Locale) {
    if let Some(meta) = &item.copy_meta {
        if let Some(counts) = &meta.recheck {
            text = with_counts(
                locale,
                text,
                counts,
                item.state != ActivityState::DoneRecently,
            );
        }
        if meta.profile_explanation.is_some() {
            text = with_profile(locale, &text);
        }
    }
    item.progress.words = text;
}

fn format_running_progress_words(words: &str, percent: Option<String>, locale: Locale) -> String {
    match (words.is_empty(), percent) {
        (true, None) => i18n::t_in(locale, Key::ActivityBadgeInProgress).to_owned(),
        (false, None) => words.to_owned(),
        (true, Some(percent)) => i18n::fmt_in(
            locale,
            Key::ActivityProgressComplete,
            &[("percent", &percent)],
        ),
        (false, Some(percent)) => i18n::fmt_in(
            locale,
            Key::ActivityProgressWordsComplete,
            &[("words", words), ("percent", &percent)],
        ),
    }
}

fn format_import_detail(
    position: usize,
    total: usize,
    path: &Path,
    is_manifest: bool,
    locale: Locale,
) -> String {
    if is_manifest {
        i18n::t_in(locale, Key::ActivityImportManifestQueued).to_owned()
    } else {
        let position = crate::ui::format::integer_in(locale, position);
        let total = crate::ui::format::integer_in(locale, total);
        let file = file_label(path);
        i18n::fmt_in(
            locale,
            Key::ActivityImportProgress,
            &[("position", &position), ("total", &total), ("file", &file)],
        )
    }
}

/// The rows Activity shows: the stored jobs with their latest events.
pub(crate) fn shown_items(state: &AppState, cx: &App) -> Vec<ActivityItem> {
    let include_daemon = state.activity().read(cx).daemon_activity().is_some();
    visible_items(state, &JobEvents::of(state, include_daemon), cx)
}

fn visible_items(state: &AppState, events: &JobEvents, cx: &App) -> Vec<ActivityItem> {
    let locale = i18n::locale(cx);
    let feed = state.activity().read(cx);
    let daemon = feed.daemon_activity();
    let mut items = feed.items().to_vec();

    // Pre-index daemon collections once in O(D).
    let mut daemon_issues: HashMap<&str, &JournalIssue> = HashMap::new();
    let mut daemon_stopped: HashMap<&str, &StoppedSessionSnapshot> = HashMap::new();
    let mut daemon_discarding: HashMap<&str, Option<&str>> = HashMap::new();
    if let Some(daemon) = daemon {
        for issue in &daemon.journal_issues {
            daemon_issues.insert(issue.session_id.as_str(), issue);
        }
        for stopped in &daemon.stopped {
            daemon_stopped.insert(stopped.session_id.as_str(), stopped);
            if let StoppedSessionPhase::Discarding { inspection_error } = &stopped.phase {
                daemon_discarding.insert(stopped.session_id.as_str(), inspection_error.as_deref());
            }
        }
    }

    // Pre-index Tier 1 session winners in O(N).
    let mut has_cleanup_session: HashSet<String> = HashSet::new();
    let mut blocking_discard_receipts: HashSet<String> = HashSet::new();
    for item in &items {
        if item.id.starts_with("cleanup-session:") {
            if let Some(session) = &item.session_id {
                has_cleanup_session.insert(session.clone());
            }
        } else if item.id.starts_with("discard-result:")
            && !item
                .copy_meta
                .as_ref()
                .is_some_and(|meta| meta.recording_remains)
            && let Some(session) = &item.session_id
        {
            blocking_discard_receipts.insert(session.clone());
        }
    }

    // Pass 1: 7-tier per-session_id reconciliation for existing feed items.
    // `reconciled_final_job_ids` records `JobId::for_key(RECORD_FINAL_KIND, sid)`
    // for every session already resolved or excluded by Tiers 1–4 / 7 so
    // transient `events.running_jobs` and `events.job_failure` cannot resurrect
    // duplicate rows alongside `cleanup-session:`, `discard-result:`,
    // `daemon-discard:`, `daemon-issue:`, or a `saved_sessions` completion fence.
    let mut covered_sessions: HashSet<String> = HashSet::new();
    let mut reconciled_final_job_ids: HashSet<String> = HashSet::new();
    items.retain_mut(|item| {
        if item.id.starts_with("cleanup-session:") {
            if let Some(session) = &item.session_id {
                covered_sessions.insert(session.clone());
                reconciled_final_job_ids
                    .insert(JobId::for_key(RECORD_FINAL_KIND, session).to_string());
            }
            return true;
        }
        if item.id.starts_with("discard-result:") {
            if !item
                .copy_meta
                .as_ref()
                .is_some_and(|meta| meta.recording_remains)
                && let Some(session) = &item.session_id
            {
                covered_sessions.insert(session.clone());
                reconciled_final_job_ids
                    .insert(JobId::for_key(RECORD_FINAL_KIND, session).to_string());
            }
            return true;
        }
        // Provisional draft jobs (`Process now`) are independent of the final
        // recording lifecycle: keep them out of `covered_sessions` so a cached
        // draft never hides the daemon's stopped row for the same session.
        if item
            .copy_meta
            .as_ref()
            .and_then(|meta| meta.job_kind.as_deref())
            == Some(RECORD_PROVISIONAL_KIND)
        {
            return true;
        }
        let Some(session_id) = item.session_id.clone() else {
            return true;
        };
        // Tier 1: cleanup-session or !recording_remains discard-result wins.
        if has_cleanup_session.contains(&session_id)
            || blocking_discard_receipts.contains(&session_id)
        {
            reconciled_final_job_ids
                .insert(JobId::for_key(RECORD_FINAL_KIND, &session_id).to_string());
            return false;
        }
        // Tier 2: authoritative daemon Discarding wins over stale queue final rows.
        if daemon_discarding.contains_key(session_id.as_str()) {
            reconciled_final_job_ids
                .insert(JobId::for_key(RECORD_FINAL_KIND, &session_id).to_string());
            return false;
        }
        // Tier 3: authoritative unresolved journal_issue overlays this row
        // (including terminal DoneRecently/Stopped final jobs).
        if let Some(issue) = daemon_issues.get(session_id.as_str()) {
            apply_journal_issue_overlay(
                item,
                issue,
                daemon_stopped.get(session_id.as_str()).copied(),
                locale,
            );
            reconciled_final_job_ids
                .insert(JobId::for_key(RECORD_FINAL_KIND, &session_id).to_string());
            covered_sessions.insert(session_id);
            return true;
        }
        // Tier 4: timestamp-guarded daemon saved_sessions completion fence.
        if matches!(item.state, ActivityState::Queued | ActivityState::Running)
            && let Some(daemon) = daemon
            && let Some(saved) = daemon.saved_sessions.get(&session_id)
            && item
                .copy_meta
                .as_ref()
                .and_then(|m| m.updated_at)
                .is_some_and(|updated| updated.to_utc() <= saved.saved_at)
        {
            reconciled_final_job_ids
                .insert(JobId::for_key(RECORD_FINAL_KIND, &session_id).to_string());
            covered_sessions.insert(session_id);
            return false;
        }
        // Tiers 5 & 6: surviving non-terminal or terminal queue RECORD_FINAL_KIND row.
        covered_sessions.insert(session_id);
        true
    });

    // Pass 2: emit daemon-authoritative rows for sessions not yet covered.
    if let Some(daemon) = daemon {
        // Active live recording (coexists with RECORD_PROVISIONAL_KIND drafts).
        if let Some(active) = &daemon.active {
            let title = recording_display_title(active.title.as_deref(), locale).to_owned();
            let words = if active.paused {
                i18n::t_in(locale, Key::ActivityStateRecordingPaused)
            } else {
                i18n::t_in(locale, Key::ActivityStateRecording)
            };
            items.push(ActivityItem {
                id: format!("daemon-recording:{}", active.session_id),
                kind: ActivityKind::Transcription,
                label: title,
                meeting: None,
                target: None,
                state: ActivityState::Running,
                confirmation: None,
                progress: ActivityProgress {
                    fraction: None,
                    words: words.into(),
                },
                started_at: active.started_at,
                failure_attempt: None,
                needs_model: false,
                holds_only_copy: false,
                actions: Vec::new(),
                expires_at: None,
                related_meetings: Vec::new(),
                import_path: None,
                session_id: Some(active.session_id.clone()),
                missing_model_id: None,
                copy_meta: Some(ActivityCopyMeta {
                    daemon_managed_non_dismissible: true,
                    ..Default::default()
                }),
            });
        }
        // Tier 2: authoritative daemon Discarding rows.
        for stopped in &daemon.stopped {
            let StoppedSessionPhase::Discarding { inspection_error } = &stopped.phase else {
                continue;
            };
            if covered_sessions.contains(&stopped.session_id) {
                continue;
            }
            reconciled_final_job_ids
                .insert(JobId::for_key(RECORD_FINAL_KIND, &stopped.session_id).to_string());
            covered_sessions.insert(stopped.session_id.clone());
            items.push(daemon_discarding_item(
                stopped,
                inspection_error.as_deref(),
                locale,
            ));
        }
        // Tier 3: standalone unresolved journal_issues (NOT gated by cold-start
        // Unloaded/unreadable-queue failure suppression).
        for issue in &daemon.journal_issues {
            if covered_sessions.contains(&issue.session_id) {
                continue;
            }
            reconciled_final_job_ids
                .insert(JobId::for_key(RECORD_FINAL_KIND, &issue.session_id).to_string());
            covered_sessions.insert(issue.session_id.clone());
            let stopped = daemon_stopped.get(issue.session_id.as_str()).copied();
            let title = recording_display_title(stopped.and_then(|s| s.title.as_deref()), locale)
                .to_owned();
            let mut item = ActivityItem {
                id: format!("daemon-issue:{}", issue.session_id),
                kind: ActivityKind::Transcription,
                label: title,
                meeting: None,
                target: stopped.and_then(|s| s.title.clone()),
                state: ActivityState::Failed,
                confirmation: None,
                progress: ActivityProgress {
                    fraction: None,
                    words: String::new(),
                },
                started_at: stopped
                    .map(|s| s.stopped_at.fixed_offset())
                    .unwrap_or_else(broscribe_core::schema::now),
                failure_attempt: None,
                needs_model: false,
                holds_only_copy: false,
                actions: Vec::new(),
                expires_at: None,
                related_meetings: Vec::new(),
                import_path: None,
                session_id: Some(issue.session_id.clone()),
                missing_model_id: None,
                copy_meta: Some(ActivityCopyMeta {
                    daemon_managed_non_dismissible: true,
                    ..Default::default()
                }),
            };
            apply_journal_issue_overlay(&mut item, issue, stopped, locale);
            items.push(item);
        }
        // Tier 7: daemon-only stopped fallback.
        for stopped in &daemon.stopped {
            if covered_sessions.contains(&stopped.session_id) {
                continue;
            }
            if daemon.saved_sessions.contains_key(&stopped.session_id) {
                reconciled_final_job_ids
                    .insert(JobId::for_key(RECORD_FINAL_KIND, &stopped.session_id).to_string());
                continue;
            }
            if matches!(stopped.phase, StoppedSessionPhase::Failed { .. }) {
                let final_job_id =
                    JobId::for_key(RECORD_FINAL_KIND, &stopped.session_id).to_string();
                if !feed.can_project_daemon_failure(&final_job_id)
                    || feed.is_suppressed_failure(&final_job_id, None)
                    || state.has_dismissed_job_failure(&final_job_id)
                {
                    reconciled_final_job_ids.insert(final_job_id);
                    continue;
                }
            }
            covered_sessions.insert(stopped.session_id.clone());
            items.push(daemon_stopped_fallback_item(stopped, locale));
        }
        for saved_session_id in daemon.saved_sessions.keys() {
            if !covered_sessions.contains(saved_session_id) {
                reconciled_final_job_ids
                    .insert(JobId::for_key(RECORD_FINAL_KIND, saved_session_id).to_string());
            }
        }
    }

    // Index items by id for O(1) running-job overlay and failure check.
    let mut by_id: HashMap<String, usize> = items
        .iter()
        .enumerate()
        .map(|(i, item)| (item.id.clone(), i))
        .collect();

    for job in &events.running_jobs {
        let item = match by_id.get(&job.id).copied() {
            Some(idx)
                if matches!(
                    items[idx].state,
                    ActivityState::Running | ActivityState::Queued
                ) && !items[idx]
                    .copy_meta
                    .as_ref()
                    .is_some_and(|meta| meta.daemon_managed_non_dismissible) =>
            {
                &mut items[idx]
            }
            Some(_) => continue,
            None => {
                if reconciled_final_job_ids.contains(&job.id) {
                    continue;
                }
                let idx = items.len();
                by_id.insert(job.id.clone(), idx);
                items.push(transient(
                    job.id.clone(),
                    job.label.clone(),
                    ActivityState::Running,
                    job.meeting.clone(),
                ));
                &mut items[idx]
            }
        };
        // An event can arrive before the fresh queue snapshot. Use its
        // phase while keeping durable terminal outcomes and the percent stored
        // in the queue authoritative.
        // A recheck event has no display phase. Keep its saved counts
        // even when the queue snapshot is still one step behind.
        item.state = ActivityState::Running;
        let words = job
            .phase
            .as_ref()
            .map(|text| text.resolve(locale))
            .unwrap_or_default();
        let progress = format_running_progress_words(
            &words,
            item.progress
                .fraction
                .and_then(|fraction| format::progress_percent_in(locale, fraction)),
            locale,
        );
        set_progress_with_report(item, progress, locale);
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
            WORKER_STARTING_ROW.into(),
            i18n::t_in(locale, Key::ActivityStateWorkerStarting).into(),
            ActivityState::Running,
            None,
        ));
    }
    if let Some(failure) = &events.job_failure
        && !by_id.contains_key(&failure.job_id)
        && !reconciled_final_job_ids.contains(&failure.job_id)
        && (failure.source != JobSource::Daemon || feed.can_project_daemon_failure(&failure.job_id))
        && !feed.is_suppressed_failure(&failure.job_id, failure.attempt.as_deref())
    {
        let mut item = transient(
            failure.job_id.clone(),
            failure.label.clone(),
            ActivityState::Failed,
            failure.meeting.clone(),
        );
        item.failure_attempt.clone_from(&failure.attempt);
        item.needs_model = failure.needs_model;
        item.missing_model_id.clone_from(&failure.missing_model_id);
        items.push(item);
    }
    // Resolve only fallback titles on these display copies. A user can
    // deliberately name a meeting “Untitled meeting” in any language.
    for item in &mut items {
        if let Some(meeting) = &item.meeting
            && meeting.title.trim().is_empty()
        {
            item.copy_meta
                .get_or_insert_with(Default::default)
                .generated_title = Some(GeneratedTitle::Meeting);
        }
        if let Some(title) = generated_title(item) {
            if let Some(meeting) = &mut item.meeting {
                meeting.title = generated_title_in(title, locale);
            } else if item.target.is_some() {
                item.target = Some(generated_title_in(title, locale));
            }
        }
    }
    items.retain(|item| {
        !dismissible(item)
            || item.holds_only_copy
            || !state.job_failure_dismissed(&item.id, &failure_attempt(item))
    });
    items
}

/// Coarse, progress-free phase of a pending stopped recording projected from
/// the shared 7-tier Activity reconciliation (zero `fraction` / 1 Hz churn).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PendingPhase {
    Queued {
        tasks_ahead: Option<usize>,
    },
    Transcribing,
    Retrying {
        cause: Option<String>,
        conflict_paths: Option<String>,
    },
    /// Tier B: journal cannot be queued in this library: it names none and can
    /// only be discarded (`unknown == true`), or its owning library is not the
    /// open one (`false`).
    /// Never presented as "Retrying" or "tries again automatically".
    LibraryBlocked {
        unknown: bool,
    },
    Failed {
        retryable: bool,
        save_failed: bool,
        cause: Option<String>,
        missing_model_id: Option<String>,
    },
    Discarding {
        blocked: bool,
    },
}

/// The phase of a stopped recording in the agent's own `state`, for lists that
/// have no Activity snapshot yet, and the folders its error names. The list
/// decides whether the agent may be read and which rows it leaves out.
pub(crate) fn stopped_phase_in(
    state: &StoppedRecordingState,
    issue: Option<&JournalIssue>,
    job_running: bool,
    capture_active: bool,
    locale: Locale,
) -> (PendingPhase, Option<String>) {
    use crate::views::panel::{SaveFailure, save_failure, save_failure_text_in};

    let error = match state {
        StoppedRecordingState::Failed { error } | StoppedRecordingState::Retrying { error, .. } => {
            error.as_deref()
        }
        _ => None,
    };
    let conflict_paths = recording_words::conflicting_folders(error).map(str::to_owned);
    let phase = match save_failure(state, issue) {
        Some(SaveFailure::LibraryBlocked { unknown }) => PendingPhase::LibraryBlocked { unknown },
        Some(SaveFailure::Repair) => PendingPhase::Failed {
            retryable: false,
            save_failed: true,
            cause: Some(save_failure_text_in(SaveFailure::Repair, error, locale)),
            missing_model_id: None,
        },
        Some(failure @ SaveFailure::Automatic { .. }) => PendingPhase::Retrying {
            cause: Some(save_failure_text_in(failure, error, locale)),
            conflict_paths: conflict_paths.clone(),
        },
        Some(SaveFailure::Manual) => PendingPhase::Failed {
            retryable: true,
            save_failed: conflict_paths.is_some()
                || activity::final_save_recovery(error).is_some()
                || recording_words::recording_save_conflict(error).is_some(),
            cause: Some(save_failure_text_in(SaveFailure::Manual, error, locale)),
            missing_model_id: error
                .and_then(activity::model_missing_id)
                .map(str::to_owned),
        },
        None => match state {
            StoppedRecordingState::Queued { ahead } => PendingPhase::Queued {
                tasks_ahead: stopped_tasks_ahead(*ahead, None, job_running, capture_active),
            },
            StoppedRecordingState::Running { .. } => PendingPhase::Transcribing,
            StoppedRecordingState::Discarding { inspection_error } => PendingPhase::Discarding {
                blocked: inspection_error.is_some(),
            },
            // Only the placeholder before its job exists is no failure.
            StoppedRecordingState::Retrying { .. } | StoppedRecordingState::Failed { .. } => {
                PendingPhase::Queued { tasks_ahead: None }
            }
        },
    };
    (phase, conflict_paths)
}

/// Shared E12 read model for a pending stopped recording consumed by Meetings
/// (`Waiting`), Today (`Now`), and Activity readers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PendingRecordingRow {
    pub session_id: String,
    pub title: String,
    pub phase: PendingPhase,
    /// `Some(started_at)` when queue-backed, `Some(stopped_at)` display
    /// fallback for daemon-only stopped rows, `None` for standalone
    /// `JournalIssue` entries.
    pub display_time: Option<DateTime<FixedOffset>>,
    pub stop_reason: Option<String>,
    pub conflict_paths: Option<String>,
    /// Linked meeting ID, falling back to `feed.session_meeting(&session_id)`.
    pub meeting_id: Option<MeetingId>,
    pub actions_authorized: bool,
}

/// Failed transcription entry projected for Today's "Needs you" section from
/// the reconciled Activity feed (progress-free).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TodayFailedTranscription {
    pub meeting_id: MeetingId,
    pub title: String,
    pub save_failed: bool,
    pub recording_backed: bool,
}

/// Value-compared, provenance-preserving Activity snapshot for Today (zero
/// `fraction` fields so progress ticks never repaint Today).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct TodayActivitySnapshot {
    pub pending_recordings: Vec<PendingRecordingRow>,
    pub active_reprocess_meetings: BTreeSet<MeetingId>,
    pub suppressed_recording_meetings: BTreeSet<MeetingId>,
    pub suppressed_recording_sessions: BTreeSet<String>,
    pub failed_transcriptions: Vec<TodayFailedTranscription>,
}

struct RankContext<'a> {
    capturing: bool,
    any_running: bool,
    daemon_queued_ahead: HashMap<&'a str, usize>,
    excluded_running_ranks: Vec<usize>,
    excluded_provisional_running_ranks: Vec<usize>,
}

fn compute_rank_context<'a>(
    items: &[ActivityItem],
    daemon: Option<&'a DaemonActivitySnapshot>,
    running_by_id: &HashMap<&str, &JobLine>,
) -> RankContext<'a> {
    let capturing = daemon.is_some_and(|d| d.active.is_some());
    let daemon_queued_ahead: HashMap<&'a str, usize> = daemon
        .map(|d| {
            d.stopped
                .iter()
                .filter_map(|s| match s.phase {
                    StoppedSessionPhase::Queued { ahead } => Some((s.session_id.as_str(), ahead)),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default();
    let any_running = daemon.is_some_and(DaemonActivitySnapshot::any_job_running)
        || items.iter().any(|item| {
            item.state == ActivityState::Running
                && (item
                    .copy_meta
                    .as_ref()
                    .is_some_and(|meta| meta.job_kind.is_some())
                    || running_by_id.contains_key(item.id.as_str()))
        });
    let mut excluded_running_ranks: Vec<usize> = Vec::new();
    let mut excluded_provisional_running_ranks: Vec<usize> = Vec::new();
    for item in items {
        let is_running_job = running_by_id.contains_key(item.id.as_str())
            || daemon
                .and_then(|d| d.running_job_id.as_deref())
                .is_some_and(|id| id == item.id);
        if !is_running_job {
            continue;
        }
        if let Some(meta) = item.copy_meta.as_ref() {
            if let Some(rank) = meta.local_runnable_rank {
                excluded_running_ranks.push(rank);
            }
            if let Some(rank) = meta.local_provisional_rank {
                excluded_provisional_running_ranks.push(rank);
            }
        }
    }
    excluded_running_ranks.sort_unstable();
    excluded_provisional_running_ranks.sort_unstable();
    RankContext {
        capturing,
        any_running,
        daemon_queued_ahead,
        excluded_running_ranks,
        excluded_provisional_running_ranks,
    }
}

fn is_recording_job(item: &ActivityItem) -> bool {
    item.session_id.is_some()
        || item
            .copy_meta
            .as_ref()
            .and_then(|meta| meta.job_kind.as_deref())
            .is_some_and(|kind| kind == RECORD_FINAL_KIND || kind == RECORD_PROVISIONAL_KIND)
        || item.label == broscribe_core::activity::FINAL_SAVE_FAILED
        || item.actions.iter().any(|action| {
            matches!(action.verb, ActivityVerb::Retry | ActivityVerb::Discard)
                && action
                    .command
                    .as_deref()
                    .is_some_and(|cmd| cmd.iter().any(|arg| arg == "--session"))
        })
}

fn pending_row_title(
    item: &ActivityItem,
    stopped: Option<&StoppedSessionSnapshot>,
    locale: Locale,
) -> String {
    let candidate = stopped
        .and_then(|s| s.title.as_deref())
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .or_else(|| {
            item.meeting
                .as_ref()
                .map(|m| m.title.trim())
                .filter(|t| !t.is_empty())
        })
        .or_else(|| {
            item.target
                .as_deref()
                .map(str::trim)
                .filter(|t| !t.is_empty())
        });
    candidate
        .unwrap_or_else(|| i18n::t_in(locale, Key::CommonUntitledMeeting))
        .to_owned()
}

fn project_pending_recordings(
    feed: &ActivityFeed,
    items: &[ActivityItem],
    daemon: Option<&DaemonActivitySnapshot>,
    ranks: &RankContext<'_>,
    locale: Locale,
) -> Vec<PendingRecordingRow> {
    use crate::views::panel::{SaveFailure, save_failure_text_in};

    let daemon_issues_by_session: HashMap<&str, &JournalIssue> = daemon
        .map(|d| {
            d.journal_issues
                .iter()
                .map(|issue| (issue.session_id.as_str(), issue))
                .collect()
        })
        .unwrap_or_default();
    let daemon_stopped_by_session: HashMap<&str, &StoppedSessionSnapshot> = daemon
        .map(|d| {
            d.stopped
                .iter()
                .map(|s| (s.session_id.as_str(), s))
                .collect()
        })
        .unwrap_or_default();
    // `daemon_activity()` is already cleared on Disconnected, Event::Lagged,
    // startup_pending, and canonical library mismatch, so `daemon.is_some()` is
    // the single display-time authorization predicate.
    let actions_authorized = daemon.is_some();

    let mut rows = Vec::new();
    for item in items {
        if item.id.starts_with("daemon-recording:")
            || item.id.starts_with("discard-result:")
            || matches!(
                item.state,
                ActivityState::DoneRecently | ActivityState::Stopped
            )
            || item.copy_meta.as_ref().and_then(|m| m.job_kind.as_deref())
                == Some(RECORD_PROVISIONAL_KIND)
        {
            continue;
        }
        let Some(session_id) = item.session_id.as_deref() else {
            continue;
        };
        let stopped = daemon_stopped_by_session.get(session_id).copied();
        let issue = daemon_issues_by_session.get(session_id).copied();
        let from_queue = feed.is_queue_item(&item.id);
        let display_time = if from_queue {
            (item.started_at != DateTime::<FixedOffset>::default()).then_some(item.started_at)
        } else {
            stopped.map(|s| s.stopped_at.fixed_offset())
        };
        let stop_reason = stopped.and_then(|s| s.stop_reason.clone());
        let conflict_paths = stopped.and_then(|s| s.conflict_paths.clone());
        let meeting_id = item
            .meeting
            .as_ref()
            .map(|m| m.id.clone())
            .or_else(|| feed.session_meeting(session_id).cloned());
        let title = pending_row_title(item, stopped, locale);

        let stopped_error = stopped.and_then(|s| match &s.phase {
            StoppedSessionPhase::Retrying { error, .. } | StoppedSessionPhase::Failed { error } => {
                error.as_deref()
            }
            _ => None,
        });

        let phase = if item.id.starts_with("cleanup-session:")
            || item.id.starts_with("daemon-discard:")
        {
            let blocked = if item.id.starts_with("cleanup-session:") {
                matches!(
                    item.state,
                    ActivityState::DoneWithProblems | ActivityState::Failed | ActivityState::Queued
                )
            } else {
                item.state == ActivityState::DoneWithProblems
            };
            PendingPhase::Discarding { blocked }
        } else if let Some(issue) = issue {
            if issue.corrupt {
                PendingPhase::Failed {
                    retryable: false,
                    save_failed: true,
                    cause: Some(save_failure_text_in(SaveFailure::Repair, None, locale)),
                    missing_model_id: None,
                }
            } else if recording_words::journal_library_issue(&issue.code).is_some() {
                PendingPhase::LibraryBlocked {
                    unknown: issue.code == recording_words::JOURNAL_LIBRARY_UNKNOWN,
                }
            } else {
                PendingPhase::Retrying {
                    cause: Some(save_failure_text_in(
                        SaveFailure::Automatic { attempts: 0 },
                        stopped_error,
                        locale,
                    )),
                    conflict_paths: conflict_paths.clone(),
                }
            }
        } else {
            match item.state {
                ActivityState::Running => PendingPhase::Transcribing,
                ActivityState::Queued => {
                    if let Some(StoppedSessionPhase::Retrying { attempts, error }) =
                        stopped.map(|s| &s.phase)
                    {
                        if stopped.is_some_and(|s| s.phase.is_recovery_placeholder()) {
                            PendingPhase::Queued { tasks_ahead: None }
                        } else {
                            PendingPhase::Retrying {
                                cause: Some(save_failure_text_in(
                                    SaveFailure::Automatic {
                                        attempts: *attempts,
                                    },
                                    error.as_deref(),
                                    locale,
                                )),
                                conflict_paths: conflict_paths.clone(),
                            }
                        }
                    } else {
                        PendingPhase::Queued {
                            tasks_ahead: tasks_ahead(
                                item,
                                &ranks.daemon_queued_ahead,
                                ranks.capturing,
                                &ranks.excluded_running_ranks,
                                &ranks.excluded_provisional_running_ranks,
                                ranks.any_running,
                            ),
                        }
                    }
                }
                ActivityState::Failed | ActivityState::DoneWithProblems => {
                    let retryable = item.actions.iter().any(|a| a.verb == ActivityVerb::Retry)
                        || stopped
                            .is_some_and(|s| matches!(s.phase, StoppedSessionPhase::Failed { .. }));
                    let save_failed = item.label == broscribe_core::activity::FINAL_SAVE_FAILED
                        || conflict_paths.is_some()
                        || broscribe_core::activity::final_save_recovery(stopped_error).is_some()
                        || recording_words::recording_save_conflict(stopped_error).is_some();
                    let cause = if let Some(detail) = queue_failure_detail(item, None, None, None) {
                        Some(detail.resolve(locale))
                    } else if !item.progress.words.is_empty() {
                        Some(item.progress.words.clone())
                    } else if stopped_error.is_some() {
                        Some(save_failure_text_in(
                            SaveFailure::Manual,
                            stopped_error,
                            locale,
                        ))
                    } else {
                        None
                    };
                    PendingPhase::Failed {
                        retryable,
                        save_failed,
                        cause,
                        missing_model_id: item.missing_model_id.clone(),
                    }
                }
                ActivityState::DoneRecently | ActivityState::Stopped => continue,
            }
        };

        rows.push(PendingRecordingRow {
            session_id: session_id.to_owned(),
            title,
            phase,
            display_time,
            stop_reason,
            conflict_paths,
            meeting_id,
            actions_authorized,
        });
    }
    rows
}

/// Shared E12 pending-recording projection consumed by Meetings (`Waiting`).
pub(crate) fn pending_recordings(state: &AppState, cx: &App) -> Vec<PendingRecordingRow> {
    let feed = state.activity().read(cx);
    let daemon = feed.daemon_activity();
    let events = JobEvents::of(state, daemon.is_some());
    let mut items = visible_items(state, &events, cx);
    activity::sort(&mut items);
    let running_by_id: HashMap<&str, &JobLine> = events
        .running_jobs
        .iter()
        .map(|job| (job.id.as_str(), job))
        .collect();
    let ranks = compute_rank_context(&items, daemon, &running_by_id);
    project_pending_recordings(feed, &items, daemon, &ranks, i18n::locale(cx))
}

/// Value-compared, provenance-preserving Activity snapshot for Today.
pub(crate) fn today_activity_snapshot(state: &AppState, cx: &App) -> TodayActivitySnapshot {
    let feed = state.activity().read(cx);
    let daemon = feed.daemon_activity();
    let events = JobEvents::of(state, daemon.is_some());
    let mut items = visible_items(state, &events, cx);
    activity::sort(&mut items);
    let running_by_id: HashMap<&str, &JobLine> = events
        .running_jobs
        .iter()
        .map(|job| (job.id.as_str(), job))
        .collect();
    let ranks = compute_rank_context(&items, daemon, &running_by_id);
    let pending_recordings =
        project_pending_recordings(feed, &items, daemon, &ranks, i18n::locale(cx));

    let mut active_reprocess_meetings = BTreeSet::new();
    let mut failed_transcriptions = Vec::new();
    for item in &items {
        if item.kind != ActivityKind::Transcription {
            continue;
        }
        let recording_backed = is_recording_job(item);
        if matches!(item.state, ActivityState::Running | ActivityState::Queued) {
            if !recording_backed && let Some(meeting) = &item.meeting {
                active_reprocess_meetings.insert(meeting.id.clone());
            }
        } else if item.state == ActivityState::Failed
            && let Some(meeting) = &item.meeting
        {
            failed_transcriptions.push(TodayFailedTranscription {
                meeting_id: meeting.id.clone(),
                title: meeting.title.clone(),
                save_failed: item.label == broscribe_core::activity::FINAL_SAVE_FAILED,
                recording_backed,
            });
        }
    }

    let mut suppressed_recording_sessions: BTreeSet<String> = BTreeSet::new();
    let mut suppressed_recording_meetings: BTreeSet<MeetingId> = BTreeSet::new();

    for row in &pending_recordings {
        if matches!(
            row.phase,
            PendingPhase::LibraryBlocked { .. }
                | PendingPhase::Queued { .. }
                | PendingPhase::Transcribing
                | PendingPhase::Retrying { .. }
                | PendingPhase::Discarding { .. }
        ) {
            suppressed_recording_sessions.insert(row.session_id.clone());
            if let Some(meeting_id) = &row.meeting_id {
                suppressed_recording_meetings.insert(meeting_id.clone());
            }
        }
    }
    // Include `!recording_remains` `discard-result:<session>` receipts even
    // though they live in Done today rather than PendingRecordingRow.
    for item in feed.items() {
        if item.id.starts_with("discard-result:")
            && item
                .copy_meta
                .as_ref()
                .is_some_and(|meta| !meta.recording_remains)
            && let Some(sid) = item.session_id.as_ref()
        {
            suppressed_recording_sessions.insert(sid.clone());
        }
    }
    // Also collect cold-start daemon authoritative overrides directly (even
    // while `queue_snapshot_state == Unloaded`), excluding `Done` / `saved_sessions`
    // and Tier A corrupt issues.
    if let Some(daemon) = daemon {
        let corrupt_sessions: HashSet<&str> = daemon
            .journal_issues
            .iter()
            .filter(|issue| issue.corrupt)
            .map(|issue| issue.session_id.as_str())
            .collect();
        // Every non-corrupt `JournalIssue` classifies into either Tier B
        // (`journal_library_issue().is_some()`) or Tier C (transient auto-retry);
        // both suppress stale failure cards even before the initial queue read.
        for issue in &daemon.journal_issues {
            if !issue.corrupt {
                suppressed_recording_sessions.insert(issue.session_id.clone());
            }
        }
        for stopped in &daemon.stopped {
            if corrupt_sessions.contains(stopped.session_id.as_str())
                || daemon.saved_sessions.contains_key(&stopped.session_id)
            {
                continue;
            }
            if matches!(
                stopped.phase,
                StoppedSessionPhase::Queued { .. }
                    | StoppedSessionPhase::Running
                    | StoppedSessionPhase::Retrying { .. }
                    | StoppedSessionPhase::Discarding { .. }
            ) {
                suppressed_recording_sessions.insert(stopped.session_id.clone());
            }
        }
    }

    // Union meeting IDs from raw overridden RECORD_FINAL_KIND items and
    // `feed.session_meeting(&session_id)` (covering previously durably-dismissed
    // failures omitted from `snapshot.items`).
    if !suppressed_recording_sessions.is_empty() {
        for item in feed.items() {
            if item
                .copy_meta
                .as_ref()
                .and_then(|meta| meta.job_kind.as_deref())
                == Some(RECORD_FINAL_KIND)
                && let Some(sid) = item.session_id.as_deref()
                && suppressed_recording_sessions.contains(sid)
                && let Some(meeting) = &item.meeting
            {
                suppressed_recording_meetings.insert(meeting.id.clone());
            }
        }
        for sid in &suppressed_recording_sessions {
            if let Some(meeting_id) = feed.session_meeting(sid) {
                suppressed_recording_meetings.insert(meeting_id.clone());
            }
        }
    }

    TodayActivitySnapshot {
        pending_recordings,
        active_reprocess_meetings,
        suppressed_recording_meetings,
        suppressed_recording_sessions,
        failed_transcriptions,
    }
}

pub(super) fn rows_from(
    state: &AppState,
    imports: &ImportRuns,
    events: &JobEvents,
    cx: &App,
) -> Vec<Row> {
    let locale = i18n::locale(cx);
    let feed = state.activity().read(cx);
    let daemon = feed.daemon_activity();
    let mut items = visible_items(state, events, cx);
    activity::sort(&mut items);
    let running_by_id: HashMap<&str, &JobLine> = events
        .running_jobs
        .iter()
        .map(|job| (job.id.as_str(), job))
        .collect();
    let daemon_issues_by_session: HashMap<&str, &JournalIssue> = daemon
        .map(|d| {
            d.journal_issues
                .iter()
                .map(|issue| (issue.session_id.as_str(), issue))
                .collect()
        })
        .unwrap_or_default();
    let daemon_stopped_by_session: HashMap<&str, &StoppedSessionSnapshot> = daemon
        .map(|d| {
            d.stopped
                .iter()
                .map(|s| (s.session_id.as_str(), s))
                .collect()
        })
        .unwrap_or_default();
    let ranks = compute_rank_context(&items, daemon, &running_by_id);
    let mut imports_by_id: HashMap<u64, _> = HashMap::new();
    let mut imports_by_path: HashMap<&std::path::Path, _> = HashMap::new();
    for run in imports.summary_runs() {
        imports_by_id.insert(run.id, run);
        imports_by_path.entry(run.path.as_path()).or_insert(run);
    }
    let import_progress = imports.progress();
    items
        .into_iter()
        .map(|mut item| {
            // A stopped session can share the worker's final job ID. Keep
            // the daemon's title and announcement together until the queue loads.
            let daemon_managed = item
                .copy_meta
                .as_ref()
                .is_some_and(|meta| meta.daemon_managed_non_dismissible);
            let failure = events.job_failure.as_ref().filter(|failure| {
                !daemon_managed
                    && item.state == ActivityState::Failed
                    && failure.job_id == item.id
                    && item.failure_attempt == failure.attempt
            });
            // Post-completion retention can still emit progress for a finished job.
            let running = running_by_id
                .get(item.id.as_str())
                .copied()
                .filter(|_| !daemon_managed && item.state == ActivityState::Running);
            let from_queue = feed.is_queue_item(&item.id);
            let stopped = item
                .session_id
                .as_deref()
                .and_then(|id| daemon_stopped_by_session.get(id).copied());
            let ahead = tasks_ahead(
                &item,
                &ranks.daemon_queued_ahead,
                ranks.capturing,
                &ranks.excluded_running_ranks,
                &ranks.excluded_provisional_running_ranks,
                ranks.any_running,
            );
            let rankable = if daemon_managed {
                !from_queue
                    && !item.id.starts_with("daemon-issue:")
                    && stopped
                        .is_some_and(|s| matches!(s.phase, StoppedSessionPhase::Queued { .. }))
            } else {
                is_generic_queued_words(&item.progress.words)
            };
            let heading_for = |kind, job_kind| {
                let template = if kind == ActivityKind::Template {
                    let meta = item.copy_meta.as_ref();
                    let source = if from_queue {
                        TemplateRun::Queue(meta.and_then(|m| m.template_run.as_deref()))
                    } else if item.state == ActivityState::Failed {
                        TemplateRun::Failure(item.failure_attempt.as_deref())
                    } else {
                        TemplateRun::Progress
                    };
                    let stored = meta.and_then(|m| m.template_name.as_deref());
                    let watches = state.generations();
                    let mut known = watches
                        .template_name(&item.id, source)
                        .filter(|name| stored.is_none_or(|raw| raw == name.source()));
                    // Live progress can overtake a known queue snapshot on
                    // rerun. Keep unknown queue entries and terminal rows
                    // bound to their own stored name.
                    if from_queue && running.is_some() && known.is_some() {
                        known = watches
                            .template_name(&item.id, TemplateRun::Progress)
                            .or(known);
                    }
                    known.cloned().or_else(|| stored.map(TemplateName::from))
                } else {
                    None
                };
                job_heading(kind, item.state, &item.label, job_kind, template)
            };
            let queue_kind = item
                .copy_meta
                .as_ref()
                .and_then(|meta| meta.job_kind.as_deref());
            let download = feed.download(&item.id);
            let download_failure = match download.map(|row| &row.status) {
                Some(DownloadActivity::Failed(cause)) => Some(cause),
                _ => None,
            };
            let import_failure = item
                .copy_meta
                .as_ref()
                .and_then(|meta| meta.import_failure_run)
                .and_then(|id| imports_by_id.get(&id))
                .and_then(|run| match &run.status {
                    ImportRunStatus::Failed(cause) => Some(SemanticText::ImportFailure {
                        name: file_label(&run.path),
                        cause: cause.clone(),
                    }),
                    _ => None,
                });
            let removal = feed.cleanup_target(&item.id).is_some();
            let list_problem = item.id == broscribe_core::activity::UNREADABLE_CLEANUP_LIST_ROW;
            let receipt = super::receipts::heading(&item);
            let heading = if let Some(key) = receipt {
                Some(SemanticText::Static(key))
            } else if removal || list_problem {
                super::cleanup::heading_key(&item.label).map(SemanticText::Static)
            } else if import_failure.is_some() && !from_queue {
                Some(SemanticText::Static(
                    Key::FeedbackGenerationActivityImportFailed,
                ))
            } else if let Some(download) = download_failure {
                let key = Key::FeedbackModelDownloadFailed;
                Some(match download {
                    crate::model_catalog::DownloadFailure::Model(Some(name), _) => {
                        SemanticText::Label {
                            key,
                            name: name.clone(),
                        }
                    }
                    _ => SemanticText::Static(key),
                })
            } else if let Some(row) = download.filter(|_| item.state == ActivityState::Running) {
                Some(SemanticText::Downloading(row.name.clone()))
            } else if from_queue && daemon_managed && queue_kind == Some(RECORD_FINAL_KIND) {
                // A journal issue supersedes the job's original state and title.
                Some(SemanticText::Static(
                    if item.state == ActivityState::Queued {
                        Key::ActivityDaemonWaitingToSave
                    } else {
                        Key::FeedbackAgentSaveAttention
                    },
                ))
            } else if from_queue && !daemon_managed && queue_kind.is_some() {
                heading_for(item.kind, queue_kind)
            } else if !from_queue && (failure.is_some() || running.is_some()) {
                let kind = failure
                    .and_then(|f| f.kind.as_deref())
                    .or_else(|| running.and_then(|j| j.kind.as_deref()));
                heading_for(
                    kind.map_or(ActivityKind::Other, ActivityKind::for_job),
                    kind,
                )
            } else {
                None
            };
            let failure_detail = if let Some(key) = receipt {
                Some(SemanticText::Receipt {
                    key,
                    words: item.progress.words.clone(),
                })
            } else if list_problem {
                Some(SemanticText::RemovalList {
                    damaged: matches!(heading, Some(SemanticText::Static(Key::CleanupListDamaged))),
                })
            } else if removal {
                Some(SemanticText::Cleanup {
                    name: feed.cleanup_target_name(&item.id).map(str::to_owned),
                    generated: generated_title(&item),
                    words: item.progress.words.clone(),
                })
            } else if import_failure.is_some() {
                import_failure
            } else if let Some(download) = download_failure {
                Some(SemanticText::DownloadFailure(download.clone()))
            } else if item.state == ActivityState::Failed {
                queue_failure_detail(
                    &item,
                    feed.generation_failure(&item.id),
                    failure.map(|event| &event.text),
                    heading.as_ref(),
                )
            } else {
                None
            };
            if let Some(text) = &heading {
                item.label = text.resolve(locale);
            }
            if let Some(detail) = &failure_detail {
                item.progress.words = detail.resolve(locale);
            } else if from_queue && !daemon_managed && queue_kind.is_some() && running.is_none() {
                localize_queue_progress(&mut item, locale, ahead);
            }
            // Capture pre-enrichment failure words so lazy ModelDisplayNames
            // resolution updates visible copy without re-announcing Role::Alert.
            let announcement_failure_words = item.progress.words.clone();
            enrich_missing_model_words(state, &mut item, locale);
            let import_sheet_id = item
                .id
                .strip_prefix("import-sheet:")
                .and_then(|id| id.parse::<u64>().ok());
            let import = if let Some(id) = import_sheet_id {
                imports_by_id.get(&id).copied()
            } else {
                item.import_path
                    .as_deref()
                    .and_then(|path| imports_by_path.get(path).copied())
            };
            let detail = if let Some((position, total, run)) = import_progress
                && import.is_some_and(|import| import.id == run.id)
                && item.state == ActivityState::Running
            {
                Some(format_import_detail(
                    position,
                    total,
                    &run.path,
                    run.is_manifest(),
                    locale,
                ))
            } else {
                item.import_path.as_deref().map(file_label).filter(|file| {
                    !item.label.contains(file) && !item.progress.words.contains(file)
                })
            };
            let announcement_detail = running.and_then(|job| job.phase.clone());
            let announcement_label = if item.id == WORKER_STARTING_ROW {
                Some(SemanticText::Static(Key::ActivityStateWorkerStarting))
            } else if is_active_recording(&item)
                && daemon
                    .and_then(|d| d.active.as_ref())
                    .and_then(|a| a.title.as_deref())
                    .is_none_or(|t| t.trim().is_empty())
                || item.id.starts_with("daemon-issue:")
                    && item.target.as_deref().is_none_or(|t| t.trim().is_empty())
            {
                Some(SemanticText::Static(Key::CommonUntitledMeeting))
            } else if item.id.starts_with("daemon-discard:") {
                let title = item
                    .session_id
                    .as_deref()
                    .and_then(|id| daemon_stopped_by_session.get(id))
                    .and_then(|stopped| stopped.title.clone())
                    .filter(|title| !title.trim().is_empty());
                let key = match item.state {
                    ActivityState::DoneWithProblems => Key::ActivityDaemonDiscardAttentionTitle,
                    _ => Key::ActivityDaemonDiscardingTitle,
                };
                Some(SemanticText::Title { key, title })
            } else if !from_queue
                && let Some(sid) = item.session_id.as_deref()
                && let Some(stopped) = daemon_stopped_by_session.get(sid).copied()
                && !item.id.starts_with("daemon-issue:")
                && !item.id.starts_with("cleanup-session:")
                && !is_active_recording(&item)
            {
                let title = stopped
                    .title
                    .clone()
                    .filter(|title| !title.trim().is_empty());
                let key = match item.state {
                    ActivityState::Failed => Key::ActivityDaemonFailedTitle,
                    _ => Key::ActivityDaemonSavingTitle,
                };
                Some(SemanticText::Title { key, title })
            } else {
                heading
            };
            let announcement_failure_detail = if let Some(detail) = failure_detail {
                detail
            } else if item.state == ActivityState::Failed {
                if let Some(sid) = item.session_id.as_deref()
                    && daemon_issues_by_session
                        .get(sid)
                        .is_some_and(|issue| issue.corrupt)
                {
                    SemanticText::Static(Key::ActivityDaemonCorruptJournal)
                } else if !from_queue
                    && let Some(sid) = item.session_id.as_deref()
                    && let Some(stopped) = daemon_stopped_by_session.get(sid).copied()
                    && !item.id.starts_with("daemon-issue:")
                    && !item.id.starts_with("cleanup-session:")
                    && let StoppedSessionPhase::Failed { error } = &stopped.phase
                {
                    stopped_failure_detail(stopped, error.as_deref())
                        .unwrap_or(SemanticText::Static(Key::ActivityDaemonFailedWords))
                } else {
                    SemanticText::Raw(announcement_failure_words)
                }
            } else {
                SemanticText::Raw(announcement_failure_words)
            };
            let has_durable_dismiss = !daemon_managed
                && item
                    .actions
                    .iter()
                    .any(|action| action.verb == ActivityVerb::Dismiss);
            Row {
                cleanup_target_name: feed.cleanup_target_name(&item.id).map(|name| {
                    generated_title(&item).map_or_else(
                        || name.to_owned(),
                        |title| generated_title_in(title, locale),
                    )
                }),
                item,
                detail,
                announcement_label,
                announcement_detail,
                announcement_failure_detail,
                show_import: import.is_some(),
                open_models: failure.is_some_and(|failure| failure.needs_model),
                from_queue,
                has_durable_dismiss,
                tasks_ahead: ahead.filter(|_| rankable),
            }
        })
        .collect()
}

#[cfg(test)]
thread_local! {
    static ROWS_BUILT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(super) fn rows_built() -> usize {
    ROWS_BUILT.get()
}

pub(super) fn rows(view: &ActivityController, cx: &App) -> Vec<Row> {
    #[cfg(test)]
    ROWS_BUILT.set(ROWS_BUILT.get() + 1);
    rows_from(view.state.read(cx), view.imports.read(cx), &view.events, cx)
}

pub fn summary(state: &AppState, cx: &App) -> ActivitySummary {
    let feed = state.activity().read(cx);
    let include_daemon = feed.daemon_activity().is_some();
    let worker = &state.jobs().worker;
    let worker_unavailable = matches!(worker, WorkerState::Unavailable { .. });
    let worker_starting = *worker == WorkerState::Running
        && !state
            .jobs()
            .active
            .iter()
            .any(|j| j.source == JobSource::LocalWorker);
    let mut seen_active = HashSet::new();
    let active_jobs: Vec<(String, JobSource)> = state
        .jobs()
        .active
        .iter()
        .filter(|job| {
            (include_daemon || job.source != JobSource::Daemon)
                && seen_active.insert(job.job_id.as_str())
        })
        .map(|job| (job.job_id.clone(), job.source))
        .collect();
    let shown_failure = state
        .shown_job_failure(include_daemon)
        .map(|f| (f.job_id.clone(), f.failure_attempt.clone(), f.source));
    let key = crate::jobs::activity::SummaryCacheKey {
        feed_revision: feed.revision(),
        worker_unavailable,
        worker_starting,
        active_jobs,
        shown_failure,
        dismissed_failures_revision: state.dismissed_failures_revision(),
    };
    feed.cached_summary(&key, || {
        let events = JobEvents::of(state, include_daemon);
        let items = visible_items(state, &events, cx);
        ActivitySummary::from_items(&items, worker)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generation_queue_and_event_recovery_follow_locale_and_keep_profile_advice() {
        let raw = format!(
            "{} (stale_transcript)",
            broscribe_core::publication::TRANSCRIPT_CHANGED
        );
        let mut item = transient(
            "synthetic".into(),
            "Template failed · Synthetic".into(),
            ActivityState::Failed,
            None,
        );
        item.kind = ActivityKind::Template;
        item.copy_meta = Some(ActivityCopyMeta {
            job_kind: Some(broscribe_core::queue::TEMPLATE_KIND.into()),
            profile_explanation: Some(
                "This job belongs to another or unconfirmed BroScribe profile.",
            ),
            ..Default::default()
        });
        let heading = job_heading(
            item.kind,
            item.state,
            &item.label,
            Some(broscribe_core::queue::TEMPLATE_KIND),
            Some(TemplateName::from("Synthetic")),
        );
        let detail = queue_failure_detail(&item, Some(&raw), None, heading.as_ref()).unwrap();
        assert!(detail.includes_failure_heading());
        for locale in Locale::ALL {
            let text = detail.resolve(locale);
            assert!(text.starts_with(i18n::t_in(
                locale,
                Key::FeedbackGenerationActivityTemplateFailed
            )));
            assert!(text.contains("Synthetic"));
            assert!(text.contains(i18n::t_in(locale, Key::FeedbackGenerationTemplateChanged)));
            assert!(text.ends_with(i18n::t_in(locale, Key::FeedbackGenerationActivityForeign)));
            assert!(!text.contains("stale_transcript"));
            let text = worker_failure_in(
                locale,
                broscribe_core::queue::TRANSLATE_KIND,
                Some("Synthetic"),
                None,
                &raw,
            );
            assert!(text.ends_with(i18n::t_in(locale, Key::FeedbackCauseTranslationChanged)));
        }

        // A worker can report an unwatched failure, or have an outdated
        // name. The queue heading already identifies the failed template.
        for (title, template) in [
            (Some("Atlas"), None),
            (Some("Atlas"), Some(TemplateName::from("Old name"))),
            (None, None),
        ] {
            let event = SemanticText::WorkerFailure {
                kind: broscribe_core::queue::TEMPLATE_KIND.into(),
                title: title.map(str::to_owned),
                template,
                stored: raw.clone(),
            };
            let speech =
                queue_failure_detail(&item, Some(&raw), Some(&event), heading.as_ref()).unwrap();
            assert!(speech.includes_failure_heading());
            for locale in Locale::ALL {
                let text = speech.resolve(locale);
                assert!(text.contains("Synthetic"), "{locale:?}");
                assert_eq!(text.contains("Atlas"), title.is_some(), "{locale:?}");
                assert!(!text.contains("Old name"));
                if title.is_none() {
                    assert_eq!(text, detail.resolve(locale));
                }
            }
        }
        item.holds_only_copy = true;
        assert!(queue_failure_detail(&item, Some(&raw), None, None).is_none());
    }

    #[test]
    fn durable_recovery_survives_localization_even_without_a_job_cause() {
        let mut item = transient(
            "synthetic".into(),
            "Failed".into(),
            ActivityState::Failed,
            None,
        );
        item.kind = ActivityKind::Transcription;
        item.copy_meta = Some(ActivityCopyMeta {
            missing_capture: true,
            ..Default::default()
        });
        let missing = queue_failure_detail(&item, None, None, None).unwrap();
        item.copy_meta = Some(ActivityCopyMeta {
            final_save: Some((
                activity::FINAL_SAVE_KEPT_CAPTURE,
                activity::FINAL_SAVE_AUDIO_MISSING,
            )),
            ..Default::default()
        });
        let save = queue_failure_detail(&item, None, None, None).unwrap();
        // A verification failure can still have retries left. The queue
        // appends the same capture status and advice to its waiting line.
        let mut retry = item.clone();
        retry.state = ActivityState::Queued;
        retry.progress.words = format!(
            "Waiting to retry. {} {}",
            activity::FINAL_SAVE_KEPT_CAPTURE,
            activity::FINAL_SAVE_AUDIO_MISSING
        );
        // A recovery command is local to the owning profile. The queue
        // still carries the cause, but shows only the warning here.
        let warning = "This job belongs to another or unconfirmed BroScribe profile.";
        let mut foreign = item.clone();
        foreign.label = activity::FINAL_SAVE_FAILED.into();
        foreign.progress.words = format!("{}. {warning}", activity::FAILED_PLACEHOLDER);
        foreign.copy_meta = Some(ActivityCopyMeta {
            cause: Some(activity::FINAL_SAVE_AUDIO_MISSING.into()),
            profile_explanation: Some(warning),
            ..Default::default()
        });
        let other_profile = queue_failure_detail(&foreign, None, None, None).unwrap();
        item.copy_meta = None;
        item.holds_only_copy = true;
        item.kind = ActivityKind::Import;
        let kept = queue_failure_detail(&item, None, None, None).unwrap();
        for locale in [Locale::EnUs, Locale::PtBr, Locale::FrFr] {
            let mut waiting = retry.clone();
            localize_queue_progress(&mut waiting, locale, Some(0));
            assert_eq!(
                waiting.progress.words,
                format!(
                    "{}. {}",
                    i18n::t_in(locale, Key::FeedbackGenerationActivityRetrying),
                    save.resolve(locale),
                )
            );
            assert_eq!(
                other_profile.resolve(locale),
                format!(
                    "{}. {}",
                    i18n::t_in(locale, Key::ActivityBadgeFailed),
                    i18n::t_in(locale, Key::FeedbackGenerationActivityForeign)
                )
            );
            assert_eq!(
                missing.resolve(locale),
                i18n::t_in(locale, Key::FeedbackGenerationActivityCaptureMissing)
            );
            assert_eq!(
                kept.resolve(locale),
                i18n::t_in(locale, Key::FeedbackImportKeptFile)
            );
            assert!(
                save.resolve(locale)
                    .starts_with(i18n::t_in(locale, Key::FeedbackAgentCaptureKept))
            );
            assert!(
                save.resolve(locale)
                    .ends_with(i18n::t_in(locale, Key::FeedbackAgentRestoreAudio))
            );
        }
    }

    #[test]
    fn p3b_is_generic_queued_words_keeps_informative_subtitles() {
        for generic in [
            "",
            "Queued",
            "Waiting",
            "Waiting to save",
            "Queued · 2 jobs ahead",
            "Waiting · 1 task ahead",
        ] {
            assert!(
                is_generic_queued_words(generic),
                "expected generic: {generic}"
            );
        }
        for informative in [
            "Queued. 1 meeting waits until its other jobs finish.",
            "Queued · 2 jobs ahead. 1 meeting waits until its other jobs finish.",
            "Queued · custom advice",
            "Waiting to retry",
            "Waiting for the previous worker to release the job",
            "Retrying (attempt 2)",
        ] {
            assert!(
                !is_generic_queued_words(informative),
                "must preserve informative subtitle: {informative}"
            );
        }
        let mut item = transient("speaker".into(), String::new(), ActivityState::Queued, None);
        item.copy_meta = Some(ActivityCopyMeta {
            recheck: Some(Box::new(broscribe_core::learning::LearningCounts {
                deferred: 1,
                ..Default::default()
            })),
            ..Default::default()
        });
        for locale in Locale::ALL {
            item.progress.words =
                "Queued · 2 jobs ahead. 1 meeting waits until its other jobs finish.".into();
            localize_queue_progress(&mut item, locale, Some(2));
            assert!(item.progress.words.starts_with(&i18n::plural_in(
                locale,
                PluralKey::ActivityQueuedAhead,
                2
            )));
            assert!(item.progress.words.ends_with(&i18n::plural_in(
                locale,
                PluralKey::PeopleRecheckDeferred,
                1
            )));
        }
    }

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

    #[test]
    fn p3a_activity_group_summary_and_tasks_ahead_rules() {
        use crate::jobs::activity::{StoppedSessionPhase, StoppedSessionSnapshot};

        let mut queued = transient("j-q".into(), "Queued".into(), ActivityState::Queued, None);
        queued.copy_meta = Some(ActivityCopyMeta {
            local_runnable_rank: Some(2),
            ..Default::default()
        });
        assert_eq!(ActivityGroup::of(&queued), ActivityGroup::Queued);

        // No running job -> tasks_ahead == local_runnable_rank (2).
        let empty_daemon: HashMap<&str, usize> = HashMap::new();
        assert_eq!(
            tasks_ahead(&queued, &empty_daemon, false, &[], &[], false),
            Some(2)
        );
        // Running job already excluded from runnable ranks -> 2 + 1 = 3 (no undercounting).
        assert_eq!(
            tasks_ahead(&queued, &empty_daemon, false, &[], &[], true),
            Some(3)
        );
        // Running job was still at runnable rank 0 -> (2 - 1) + 1 = 2 (no double-counting).
        assert_eq!(
            tasks_ahead(&queued, &empty_daemon, false, &[0], &[], true),
            Some(2)
        );

        // During active capture, provisional draft uses local_provisional_rank (0)
        // instead of general local_runnable_rank (4).
        let mut provisional =
            transient("j-prov".into(), "Draft".into(), ActivityState::Queued, None);
        provisional.copy_meta = Some(ActivityCopyMeta {
            job_kind: Some(broscribe_core::queue::RECORD_PROVISIONAL_KIND.into()),
            local_runnable_rank: Some(4),
            local_provisional_rank: Some(0),
            ..Default::default()
        });
        assert_eq!(
            tasks_ahead(&provisional, &empty_daemon, false, &[], &[], false),
            Some(4)
        );
        assert_eq!(
            tasks_ahead(&provisional, &empty_daemon, true, &[], &[], false),
            Some(0)
        );
        assert_eq!(
            tasks_ahead(&provisional, &empty_daemon, true, &[], &[], true),
            Some(1)
        );

        // Authoritative daemon Queued { ahead } overrides core rank.
        let mut daemon_q = queued.clone();
        daemon_q.session_id = Some("s-1".into());
        let daemon_ahead: HashMap<&str, usize> = [("s-1", 5)].into_iter().collect();
        assert_eq!(
            tasks_ahead(&daemon_q, &daemon_ahead, false, &[0], &[], true),
            Some(5)
        );

        // Recovery placeholder Retrying { attempts: 0, error: None } projects as
        // Queued / "Waiting to save", never "Retrying".
        let placeholder = StoppedSessionSnapshot {
            session_id: "s-placeholder".into(),
            title: Some("Synthetic meeting".into()),
            phase: StoppedSessionPhase::Retrying {
                attempts: 0,
                error: None,
            },
            stopped_at: chrono::Utc::now(),
            stop_reason: None,
            conflict_paths: None,
            frozen_journal_folder: None,
        };
        let projected = daemon_stopped_fallback_item(&placeholder, Locale::EnUs);
        assert_eq!(projected.state, ActivityState::Queued);
        assert!(!projected.progress.words.contains("Retrying"));

        let error = Some(format!(
            "{} Verify failed (os error 13)",
            activity::FINAL_SAVE_KEPT_CAPTURE
        ));
        for phase in [
            StoppedSessionPhase::Retrying {
                attempts: 1,
                error: error.clone(),
            },
            StoppedSessionPhase::Failed { error },
        ] {
            let stopped = StoppedSessionSnapshot {
                phase,
                ..placeholder.clone()
            };
            for locale in [Locale::EnUs, Locale::PtBr, Locale::FrFr] {
                let words = daemon_stopped_fallback_item(&stopped, locale)
                    .progress
                    .words;
                assert!(
                    words.contains(i18n::t_in(locale, Key::FeedbackAgentCaptureKept)),
                    "{words}"
                );
                assert!(
                    words.contains(i18n::t_in(locale, Key::FeedbackAgentVerifyRecording)),
                    "{words}"
                );
            }
        }

        // ActivitySummary counts Unavailable once in needs_you_count & failure_count,
        // while Restarting is uncounted.
        let failed = transient("j-f".into(), "Failed".into(), ActivityState::Failed, None);
        let attention = transient(
            "j-a".into(),
            "Attention".into(),
            ActivityState::DoneWithProblems,
            None,
        );
        let done = transient(
            "j-d".into(),
            "Done".into(),
            ActivityState::DoneRecently,
            None,
        );
        let items = [queued, failed, attention, done];

        let restarting =
            ActivitySummary::from_items(&items, &WorkerState::Restarting { crashes: 1 });
        assert_eq!(restarting.needs_you_count, 2);
        assert_eq!(restarting.failure_count, 1);
        assert_eq!(restarting.queued_count, 1);
        assert_eq!(restarting.done_today_count, 1);

        let unavailable = ActivitySummary::from_items(
            &items,
            &WorkerState::Unavailable {
                detail: "synthetic".into(),
                crashes: Some(3),
            },
        );
        assert_eq!(unavailable.needs_you_count, 3);
        assert_eq!(unavailable.failure_count, 2);
    }

    #[test]
    fn p3a_journal_issue_overlay_strips_dismiss_and_enforces_three_tiers() {
        let mut base = transient(
            "j-final".into(),
            "Failed".into(),
            ActivityState::Failed,
            None,
        );
        base.actions = vec![
            ActivityAction::app(ActivityVerb::Retry),
            ActivityAction::app(ActivityVerb::Discard),
            ActivityAction::app(ActivityVerb::Dismiss),
        ];

        // Tier A (corrupt): Failed, strips Retry & Dismiss, preserves granted Discard, non-dismissible.
        let mut tier_a = base.clone();
        apply_journal_issue_overlay(
            &mut tier_a,
            &JournalIssue {
                session_id: "s-a".into(),
                code: "corrupt".into(),
                corrupt: true,
            },
            None,
            Locale::EnUs,
        );
        assert_eq!(tier_a.state, ActivityState::Failed);
        assert!(!dismissible(&tier_a));
        assert!(
            !tier_a
                .actions
                .iter()
                .any(|a| a.verb == ActivityVerb::Dismiss)
        );
        assert!(!tier_a.actions.iter().any(|a| a.verb == ActivityVerb::Retry));
        assert!(
            tier_a
                .actions
                .iter()
                .any(|a| a.verb == ActivityVerb::Discard)
        );

        // Tier B (LibraryBlocked): DoneWithProblems (attention), strips Dismiss/Retry/Discard.
        let mut tier_b = base.clone();
        apply_journal_issue_overlay(
            &mut tier_b,
            &JournalIssue {
                session_id: "s-b".into(),
                code: broscribe_ipc::recording_words::JOURNAL_LIBRARY_UNKNOWN.into(),
                corrupt: false,
            },
            None,
            Locale::EnUs,
        );
        assert_eq!(tier_b.state, ActivityState::DoneWithProblems);
        assert!(!dismissible(&tier_b));
        assert!(tier_b.actions.is_empty());

        // Tier C (transient auto-retry): Queued, non-dismissible.
        let mut tier_c = base;
        apply_journal_issue_overlay(
            &mut tier_c,
            &JournalIssue {
                session_id: "s-c".into(),
                code: "io".into(),
                corrupt: false,
            },
            None,
            Locale::EnUs,
        );
        assert_eq!(tier_c.state, ActivityState::Queued);
        assert!(!dismissible(&tier_c));
        assert!(tier_c.actions.is_empty());
    }

    #[gpui::test]
    fn p3a_seven_tier_reconciliation_handles_receipts_issues_saved_fence_and_discarding(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::jobs::activity::{
            DaemonActivitySnapshot, QueueSnapshotState, SavedSessionSnapshot, StoppedSessionPhase,
            StoppedSessionSnapshot,
        };
        use crate::state::{AppState, AppStateInit};
        use broscribe_core::config::Config;
        use broscribe_core::maintenance::ModeLease;
        use broscribe_platform::ResolvedPaths;
        use gpui::AppContext as _;
        use std::path::PathBuf;
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let lib = broscribe_core::Library::open(dir.path().join("lib")).unwrap();
        let data_dir = dir.path().join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let paths = ResolvedPaths {
            data_dir: data_dir.clone(),
            cache_dir: dir.path().join("cache"),
            default_library_dir: dir.path().join("lib"),
            data_dir_overridden: true,
            data_dir_from_env: None,
            library_from_env: None,
        };
        let init = AppStateInit::new(
            paths,
            Config::default(),
            lib,
            PathBuf::from("/bin/true"),
            Arc::new(ModeLease::acquire(&data_dir, ModeLease::DEFAULT_WAIT).unwrap()),
        )
        .unwrap();
        let state = cx.new(|cx| AppState::new(init, cx));
        let feed = state.read_with(cx, |s, _| s.activity().clone());

        let t0 = broscribe_core::schema::now();
        let t_earlier = t0 - chrono::Duration::seconds(30);
        let t_later = t0 + chrono::Duration::seconds(30);

        // Build feed items covering:
        // 1. s-remains: discard-result with recording_remains == true + failed queue row (both survive!).
        // 2. s-dismissed-overlay: durable Failed queue row ALREADY dismissed locally, overlaid by Tier B issue -> must remain visible & non-dismissible!
        // 3. s-saved-old: Queued row with updated_at <= saved_at -> suppressed by Tier 4 fence.
        // 4. s-saved-new: Queued row with updated_at > saved_at -> NOT suppressed (restart_finished).
        // 5. s-discarding: cached Failed row superseded by Tier 2 daemon Discarding { Some("io") } even though previously dismissed!
        let mut remains_receipt = transient(
            "discard-result:s-remains".into(),
            "Recording left in place · S".into(),
            ActivityState::DoneRecently,
            None,
        );
        remains_receipt.session_id = Some("s-remains".into());
        remains_receipt.copy_meta = Some(ActivityCopyMeta {
            recording_remains: true,
            ..Default::default()
        });

        let mut remains_failed = transient(
            "j-remains".into(),
            "Couldn't save".into(),
            ActivityState::Failed,
            None,
        );
        remains_failed.session_id = Some("s-remains".into());
        remains_failed.failure_attempt = Some("queue:1".into());

        let mut overlaid = transient(
            "j-overlaid".into(),
            "Couldn't save".into(),
            ActivityState::Failed,
            None,
        );
        overlaid.session_id = Some("s-overlaid".into());
        overlaid.failure_attempt = Some("queue:3".into());
        overlaid.actions = vec![ActivityAction::app(ActivityVerb::Dismiss)];

        let mut saved_old = transient(
            "j-saved-old".into(),
            "Saving old".into(),
            ActivityState::Queued,
            None,
        );
        saved_old.session_id = Some("s-saved-old".into());
        saved_old.copy_meta = Some(ActivityCopyMeta {
            updated_at: Some(t_earlier),
            ..Default::default()
        });

        let mut saved_new = transient(
            "j-saved-new".into(),
            "Saving restarted".into(),
            ActivityState::Queued,
            None,
        );
        saved_new.session_id = Some("s-saved-new".into());
        saved_new.copy_meta = Some(ActivityCopyMeta {
            updated_at: Some(t_later),
            ..Default::default()
        });

        let mut discarding_cached = transient(
            "j-discarding".into(),
            "Couldn't save".into(),
            ActivityState::Failed,
            None,
        );
        discarding_cached.session_id = Some("s-discarding".into());
        discarding_cached.failure_attempt = Some("queue:2".into());
        discarding_cached.actions = vec![ActivityAction::app(ActivityVerb::Dismiss)];

        // Pre-dismiss both j-overlaid and j-discarding locally.
        state.update(cx, |s, cx| {
            s.dismiss_job_failure("j-overlaid".into(), "queue:3".into(), cx);
            s.dismiss_job_failure("j-discarding".into(), "queue:2".into(), cx);
        });

        feed.update(cx, |feed, cx| {
            feed.set_local_items(
                "test-7tier",
                vec![
                    remains_receipt,
                    remains_failed,
                    overlaid,
                    saved_old,
                    saved_new,
                    discarding_cached,
                ],
                cx,
            );
            feed.set_queue_snapshot_state_for_tests(
                QueueSnapshotState::Loaded {
                    queue_unreadable: false,
                    unreadable_job_ids: HashSet::new(),
                },
                cx,
            );
            feed.authorize_daemon_for_tests(
                DaemonActivitySnapshot {
                    active: None,
                    stopped: vec![StoppedSessionSnapshot {
                        session_id: "s-discarding".into(),
                        title: Some("Blocked discard".into()),
                        phase: StoppedSessionPhase::Discarding {
                            inspection_error: Some("io".into()),
                        },
                        stopped_at: t0.to_utc(),
                        stop_reason: None,
                        conflict_paths: None,
                        frozen_journal_folder: None,
                    }],
                    saved_sessions: [
                        (
                            "s-saved-old".into(),
                            SavedSessionSnapshot {
                                meeting_id: "m-000001".into(),
                                title: None,
                                saved_at: t0.to_utc(),
                            },
                        ),
                        (
                            "s-saved-new".into(),
                            SavedSessionSnapshot {
                                meeting_id: "m-000002".into(),
                                title: None,
                                saved_at: t0.to_utc(),
                            },
                        ),
                    ]
                    .into_iter()
                    .collect(),
                    journal_issues: vec![JournalIssue {
                        session_id: "s-overlaid".into(),
                        code: recording_words::JOURNAL_LIBRARY_UNKNOWN.into(),
                        corrupt: false,
                    }],
                    running_job_id: None,
                },
                cx,
            );
        });

        cx.update(|cx| {
            let app = state.read(cx);
            let events = JobEvents::of(app, true);
            let items = visible_items(app, &events, cx);
            let ids: HashSet<&str> = items.iter().map(|i| i.id.as_str()).collect();
            // (a) recording_remains receipt AND recovered failure both survive.
            assert!(ids.contains("discard-result:s-remains"));
            assert!(ids.contains("j-remains"));
            // (b) previously dismissed row overlaid by Tier B issue stays visible & non-dismissible.
            let overlaid_row = items.iter().find(|i| i.id == "j-overlaid").unwrap();
            assert_eq!(overlaid_row.state, ActivityState::DoneWithProblems);
            assert!(!dismissible(overlaid_row));
            assert!(
                !overlaid_row
                    .actions
                    .iter()
                    .any(|a| a.verb == ActivityVerb::Dismiss)
            );
            // (d) saved fence suppresses updated_at <= saved_at, keeps updated_at > saved_at.
            assert!(!ids.contains("j-saved-old"));
            assert!(ids.contains("j-saved-new"));
            // (e) blocked daemon Discarding replaces previously dismissed cached Failed row.
            assert!(!ids.contains("j-discarding"));
            let disc_row = items
                .iter()
                .find(|i| i.id == "daemon-discard:s-discarding")
                .unwrap();
            assert_eq!(disc_row.state, ActivityState::DoneWithProblems);
            assert!(!dismissible(disc_row));

            // Summary parity matches visible items!
            let sum = summary(app, cx);
            // NeedsYou: j-remains (Failed), j-overlaid (DoneWithProblems), daemon-discard:s-discarding (DoneWithProblems).
            assert_eq!(sum.needs_you_count, 3);
            assert_eq!(sum.failure_count, 1);
            assert_eq!(sum.queued_count, 1);
            assert_eq!(sum.done_today_count, 1);
        });
    }

    #[test]
    fn only_a_watched_builtin_relabels_the_template_in_cached_activity() {
        use broscribe_core::queue::TEMPLATE_KIND;
        let dir = tempfile::tempdir().unwrap();
        let kind = ActivityKind::Template;
        for mut definition in broscribe_core::templates::list(dir.path()).unwrap() {
            let builtin = TemplateName::from(&definition);
            let label = kind_label(
                TEMPLATE_KIND,
                &serde_json::json!({"template_name": definition.name}),
            );
            definition.overridden = true;
            let literal = TemplateName::from(&definition);
            for (state, words) in [
                (ActivityState::Running, label.clone()),
                (ActivityState::Failed, kind.failed_label(&label)),
                (ActivityState::DoneRecently, kind.completed_label(&label)),
            ] {
                for watched in [Some(&builtin), Some(&literal), None] {
                    let heading =
                        job_heading(kind, state, &words, Some(TEMPLATE_KIND), watched.cloned())
                            .unwrap();
                    for locale in Locale::ALL {
                        let expected = if watched == Some(&builtin) {
                            builtin.text_in(locale)
                        } else {
                            &definition.name
                        };
                        assert!(
                            heading.resolve(locale).contains(expected),
                            "{} {state:?} {locale:?}",
                            definition.id
                        );
                    }
                }
            }
        }
    }

    #[gpui::test]
    fn template_activity_keeps_cached_and_live_run_names_distinct(cx: &mut gpui::TestAppContext) {
        for cached in [
            ActivityState::Failed,
            ActivityState::Stopped,
            ActivityState::Queued,
        ] {
            check_template_run(cx, cached);
        }
    }

    fn check_template_run(cx: &mut gpui::TestAppContext, cached: ActivityState) {
        use crate::generation::{GenerationTarget, WatchedJob};
        use broscribe_core::queue::{JobState, Queue, TEMPLATE_KIND, template_job_key};
        use gpui::AppContext as _;
        let (dir, state) = activity_state(cx);
        let definition = broscribe_core::templates::get(dir.path(), "follow-up-email").unwrap();
        let meeting = MeetingId::parse("m-0000a1").unwrap();
        let imports = cx.new(|_| ImportRuns::default());
        let (lib, feed) = state.read_with(cx, |s, _| (s.library().clone(), s.activity().clone()));
        let queue = Queue::open(lib.root()).unwrap();
        let job = lib
            .write(|tx| {
                let id = queue.enqueue(
                    tx,
                    TEMPLATE_KIND,
                    &template_job_key(&meeting, &definition.id),
                    serde_json::json!({
                        "template_name": definition.name, "template_id": definition.id,
                        "meeting_id": meeting, "interactive": true,
                    }),
                )?;
                if cached == ActivityState::Stopped {
                    let token = queue.get(&id)?.generation_run.unwrap();
                    queue.cancel_generation(tx, &id, &token)?;
                } else if cached == ActivityState::Failed {
                    queue.set_state(tx, &id, JobState::Failed, Some("worker crashed".into()))?;
                }
                Ok(id)
            })
            .unwrap();
        let original = queue.get(&job).unwrap();
        let attempt = original.failure_attempt();
        feed.update(cx, |feed, cx| feed.refresh(&lib, cx));
        cx.run_until_parked();
        let watched = WatchedJob {
            generation_run: original.generation_run,
            meeting_id: meeting,
            target: GenerationTarget::Template {
                id: definition.id.clone(),
                name: TemplateName::from(&definition),
            },
            baseline: None,
            failures_before: 0,
        };
        let check = |s: &AppState, cx: &App, builtin: bool| {
            let rows = rows_from(s, imports.read(cx), &JobEvents::of(s, false), cx);
            let row = rows.iter().find(|r| r.item.id == job.as_str()).unwrap();
            let expected = if builtin {
                i18n::t_in(i18n::locale(cx), Key::TemplatesBuiltinEmail)
            } else {
                &definition.name
            };
            assert!(
                row.item.label.contains(expected),
                "template heading (builtin={builtin}, cached={cached:?})"
            );
            if cached == ActivityState::Queued && !builtin {
                assert!(row.from_queue);
                assert_eq!(row.item.state, ActivityState::Running);
                // Its event says 43 %, but the queue holds no percent.
                assert_eq!(row.item.progress.fraction, None);
                assert!(
                    row.announcement_label
                        .as_ref()
                        .unwrap()
                        .resolve(Locale::FrFr)
                        .contains(expected)
                );
            }
            if cached == ActivityState::Failed {
                let event_name = s
                    .generations()
                    .template_name(job.as_str(), TemplateRun::Failure(attempt.as_deref()));
                assert_eq!(event_name.is_some(), builtin);
                assert!(
                    row.item.progress.words.contains(expected),
                    "failure detail (builtin={builtin})"
                );
            }
        };
        state.update(cx, |s, cx| {
            i18n::apply_locale(Locale::FrFr, cx);
            if cached != ActivityState::Queued {
                // An older failure or stopped row may belong to an override.
                s.watch_generation(
                    job.clone(),
                    WatchedJob {
                        generation_run: Some("next".into()),
                        ..watched.clone()
                    },
                    cx,
                );
                check(s, cx, false);
            }
            s.watch_generation(job.clone(), watched.clone(), cx);
            check(s, cx, true);
            if cached == ActivityState::Queued {
                use crate::jobs::{ProgressEvent, ProgressEventKind};
                // A new override starts before Activity refreshes the old
                // queue snapshot. Its live progress must use the literal name.
                s.watch_generation(
                    job.clone(),
                    WatchedJob {
                        generation_run: Some("new-request".into()),
                        target: GenerationTarget::Template {
                            id: definition.id.clone(),
                            name: TemplateName::Literal(definition.name.clone()),
                        },
                        ..watched
                    },
                    cx,
                );
                s.jobs_mut().apply(
                    ProgressEvent {
                        event: ProgressEventKind::Progress,
                        job_id: Some(job.to_string()),
                        kind: Some(TEMPLATE_KIND.into()),
                        meeting_id: None,
                        failure_attempt: None,
                        fraction: Some(0.43),
                        message: None,
                        retention_stop: None,
                    },
                    JobSource::LocalWorker,
                );
                check(s, cx, false);
            }
        });
        if cached == ActivityState::Queued {
            return;
        }
        cx.run_until_parked();
        state.update(cx, |s, cx| {
            assert!(s.generations().is_empty());
            assert!(
                s.generations()
                    .template_name(job.as_str(), TemplateRun::Progress)
                    .is_none()
            );
            i18n::apply_locale(Locale::PtBr, cx);
            check(s, cx, true);
        });
    }

    #[test]
    fn a_literal_template_name_is_distinct_from_the_unnamed_fallback() {
        use broscribe_core::queue::TEMPLATE_KIND;
        let kind = ActivityKind::Template;
        let name = TemplateName::from("template");
        let label = event_label(Some(TEMPLATE_KIND), Some(&name));
        assert_eq!(label, event_label(Some(TEMPLATE_KIND), None));
        for (state, words) in [
            (ActivityState::Running, label.clone()),
            (ActivityState::Failed, kind.failed_label(&label)),
            (ActivityState::DoneRecently, kind.completed_label(&label)),
        ] {
            let resolve = |value| {
                job_heading(kind, state, &words, Some(TEMPLATE_KIND), value)
                    .unwrap()
                    .resolve(Locale::PtBr)
            };
            assert!(
                resolve(Some(name.clone())).ends_with("template"),
                "{state:?}"
            );
            assert!(!resolve(None).contains("template"), "{state:?}");
        }
    }

    #[test]
    fn job_headings_follow_queue_kinds_and_keep_literal_import_names() {
        use broscribe_core::queue::*;
        for kind in [
            RECORD_PROVISIONAL_KIND,
            RECORD_FINAL_KIND,
            REPROCESS_KIND,
            CONFIRM_KIND,
            PLAYBACK_KIND,
            REIDENTIFY_KIND,
            VECTORS_KIND,
            MANIFEST_KIND,
            IMPORT_KIND,
            "synthetic",
        ] {
            let category = ActivityKind::for_job(kind);
            let base = kind_label(kind, &serde_json::Value::Null);
            for (state, label) in [
                (ActivityState::Running, base.clone()),
                (ActivityState::DoneRecently, category.completed_label(&base)),
            ] {
                let heading = job_heading(category, state, &label, Some(kind), None).unwrap();
                assert_eq!(heading.resolve(Locale::EnUs), label);
                for locale in [Locale::PtBr, Locale::FrFr] {
                    assert_ne!(heading.resolve(locale), label);
                }
            }
        }
        let name = "Synthetic · {name}.wav";
        for state in [
            ActivityState::Running,
            ActivityState::Queued,
            ActivityState::Stopped,
        ] {
            let heading = job_heading(
                ActivityKind::Import,
                state,
                &format!("Importing {name}"),
                Some(IMPORT_KIND),
                None,
            )
            .unwrap();
            for locale in Locale::ALL {
                assert!(heading.resolve(locale).ends_with(name));
            }
        }
    }

    fn activity_state(
        cx: &mut gpui::TestAppContext,
    ) -> (tempfile::TempDir, gpui::Entity<AppState>) {
        use crate::state::{AppState, AppStateInit};
        use broscribe_core::config::Config;
        use broscribe_core::maintenance::ModeLease;
        use broscribe_platform::ResolvedPaths;
        use gpui::AppContext as _;
        use std::path::PathBuf;
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let lib = broscribe_core::Library::open(dir.path().join("lib")).unwrap();
        let data_dir = dir.path().join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let paths = ResolvedPaths {
            data_dir: data_dir.clone(),
            cache_dir: dir.path().join("cache"),
            default_library_dir: dir.path().join("lib"),
            data_dir_overridden: true,
            data_dir_from_env: None,
            library_from_env: None,
        };
        let init = AppStateInit::new(
            paths,
            Config::default(),
            lib,
            PathBuf::from("/bin/true"),
            Arc::new(ModeLease::acquire(&data_dir, ModeLease::DEFAULT_WAIT).unwrap()),
        )
        .unwrap();
        let state = cx.new(|cx| AppState::new(init, cx));
        (dir, state)
    }

    #[gpui::test]
    fn download_progress_and_cached_speech_follow_the_locale(cx: &mut gpui::TestAppContext) {
        use crate::jobs::activity::DownloadActivity;
        use gpui::AppContext as _;
        let (_dir, state) = activity_state(cx);
        let imports = cx.new(|_| ImportRuns::default());
        let feed = state.read_with(cx, |s, _| s.activity().clone());
        let (id, unnamed) = feed.update(cx, |feed, cx| {
            let id = feed.start_download("synthetic", Some("Orbit {name}"), cx);
            feed.update_download(&id, DownloadActivity::Running(Some(41)), cx);
            (id, feed.start_download("unnamed", None, cx))
        });
        let mut cached = None;
        for (locale, title, words) in [
            (Locale::EnUs, "Downloading Orbit {name}", "41% downloaded"),
            (
                Locale::FrFr,
                "Téléchargement · Orbit {name}",
                "41 % téléchargés",
            ),
            (Locale::PtBr, "Baixando Orbit {name}", "41% baixados"),
        ] {
            cx.update(|cx| {
                i18n::apply_locale(locale, cx);
            });
            cx.run_until_parked();
            cx.update(|cx| {
                let app = state.read(cx);
                let rows = rows_from(app, imports.read(cx), &JobEvents::of(app, true), cx);
                let row = rows.iter().find(|r| r.item.id == id).unwrap();
                let fallback = rows.iter().find(|r| r.item.id == unnamed).unwrap();
                assert!(
                    fallback
                        .item
                        .label
                        .contains(i18n::t_in(locale, Key::SetupUnnamedModel))
                );
                assert_eq!(row.item.label, title);
                assert_eq!(row.item.progress.words, words);
                assert_eq!(row.item.actions[0].verb, ActivityVerb::Cancel);
                let (_, _, speech) = super::super::render::announcement_key(row).unwrap();
                let key = cached.get_or_insert(speech);
                assert_eq!(
                    super::super::render::format_announcement(key, locale),
                    title
                );
            });
        }
    }

    #[gpui::test]
    fn pending_cleanup_titles_only_translate_generated_names(cx: &mut gpui::TestAppContext) {
        use broscribe_core::cleanup::{self, Doubt, Target};
        use gpui::AppContext as _;
        let (_dir, state) = activity_state(cx);
        let imports = cx.new(|_| ImportRuns::default());
        let unnamed = "s-20240718-154000-abcd";
        let named = "s-20240718-154000-dcba";
        let literal = "Recording from Jul 18, 2024 at 15:40";
        let (feed, lib) = state.read_with(cx, |s, _| (s.activity().clone(), s.library().clone()));
        for (session, title) in [(unnamed, None), (named, Some(literal))] {
            let entry = serde_json::from_value(serde_json::json!({
                "target": Target::Session(session.into()), "title": title,
                "items": [{"path":"synthetic/track.f32","reason":Doubt::ConfirmDiscard}],
                "advice": cleanup::DISCARD_CONFIRM_ADVICE, "at": broscribe_core::schema::now(),
            }))
            .unwrap();
            lib.write(|tx| cleanup::put_pending(tx, &entry)).unwrap();
        }
        feed.update(cx, |f, cx| f.refresh(&lib, cx));
        cx.run_until_parked();
        let mut cached = None;
        for locale in Locale::ALL {
            cx.update(|cx| {
                i18n::apply_locale(locale, cx);
                let app = state.read(cx);
                let rows = rows_from(app, imports.read(cx), &JobEvents::of(app, true), cx);
                let stamp = format::recording_from_local_in(
                    locale,
                    chrono::NaiveDate::from_ymd_opt(2024, 7, 18)
                        .unwrap()
                        .and_hms_opt(15, 40, 0)
                        .unwrap(),
                );
                for (id, name) in [(unnamed, stamp.as_str()), (named, literal)] {
                    let row = rows
                        .iter()
                        .find(|r| r.item.session_id.as_deref() == Some(id))
                        .unwrap();
                    assert!(row.item.progress.words.contains(name));
                    let feed = feed.read(cx);
                    let item = feed
                        .pending_removals()
                        .find(|r| r.id == row.item.id)
                        .unwrap();
                    let raw = feed.cleanup_target_name(&item.id);
                    assert!(
                        super::super::pending_removal_title_in(item, raw, locale).contains(name)
                    );
                    assert!(
                        super::super::pending_removal_words_in(item, raw, locale).contains(name)
                    );
                    if id == unnamed {
                        let (_, _, speech) = super::super::render::announcement_key(row).unwrap();
                        let key = cached.get_or_insert(speech);
                        assert!(
                            super::super::render::format_announcement(key, locale).contains(name)
                        );
                    }
                }
            });
        }
    }

    #[gpui::test]
    fn retention_progress_uses_structured_stop_reason_and_hides_diagnostics(
        cx: &mut gpui::TestAppContext,
    ) {
        use broscribe_ipc::RetentionStop;
        let (_dir, state) = activity_state(cx);
        let failure = |code: &str| RetentionStop::Failed { code: code.into() };
        for (reason, expected) in [
            (RetentionStop::TargetChanged, Key::MaintenanceStopRecording),
            (RetentionStop::PolicyChanged, Key::MaintenanceStopPolicy),
            (
                RetentionStop::PendingWriteFailed,
                Key::MaintenanceStopPending,
            ),
            (
                RetentionStop::ProgressWriteFailed,
                Key::MaintenanceStopProgress,
            ),
            (failure("library_busy"), Key::MaintenanceStopBusy),
            (failure("io"), Key::MaintenanceStopFailed),
        ] {
            let wire = serde_json::json!({
                "event": "progress",
                "job_id": "j-retention",
                "kind": "import",
                "message": "reworded retention prose",
                "retention_stop": reason,
            })
            .to_string();
            let event = crate::jobs::parse_progress_line(&wire).unwrap();
            assert_eq!(event.retention_stop, Some(reason));
            state.update(cx, |s, _| {
                s.jobs_mut().apply(event, JobSource::LocalWorker);
            });
            let phase = state.read_with(cx, |s, _| {
                running_jobs(s, true)
                    .into_iter()
                    .find(|j| j.id == "j-retention")
                    .and_then(|j| j.phase)
                    .unwrap()
            });
            for locale in Locale::ALL {
                assert_eq!(phase.resolve(locale), i18n::t_in(locale, expected));
            }
        }
        let failure = worker_phase("retention after completion failed: /private/synthetic");
        for locale in Locale::ALL {
            assert_eq!(
                failure.resolve(locale),
                i18n::t_in(locale, Key::ActivityPhaseRetentionFailed)
            );
        }
    }

    #[gpui::test]
    fn retention_progress_tolerates_unknown_and_clears_on_newer_message(
        cx: &mut gpui::TestAppContext,
    ) {
        let (_dir, state) = activity_state(cx);
        for (extra, expect_some) in [
            ("", false),
            (r#","retention_stop":null"#, false),
            (r#","retention_stop":"policy_changed""#, true),
            (
                r#","retention_stop":{"failed":{"code":"io","message":"read /synthetic/private failed"}}"#,
                true,
            ),
            (r#","retention_stop":"future_reason""#, false),
            (r#","retention_stop":{"future_variant":{"x":1}}"#, false),
        ] {
            let wire = format!(
                r#"{{"event":"progress","job_id":"j-tol","kind":"import","message":"Working"{extra}}}"#
            );
            let event = crate::jobs::parse_progress_line(&wire)
                .unwrap_or_else(|| panic!("parse_progress_line dropped {wire}"));
            assert_eq!(event.message.as_deref(), Some("Working"));
            assert_eq!(event.retention_stop.is_some(), expect_some, "{extra}");
        }

        // Apply retention_stop, verify fraction-only heartbeat keeps it, then verify a newer
        // message clears it (both direct apply and batched merge).
        let stop = crate::jobs::parse_progress_line(
            r#"{"event":"progress","job_id":"j-clear","kind":"import","message":"Retention stopped.","retention_stop":"policy_changed"}"#,
        )
        .unwrap();
        let heartbeat = crate::jobs::parse_progress_line(
            r#"{"event":"progress","job_id":"j-clear","kind":"import","fraction":0.8}"#,
        )
        .unwrap();
        let next = crate::jobs::parse_progress_line(
            r#"{"event":"progress","job_id":"j-clear","kind":"import","message":"embedding the speaker's turns"}"#,
        )
        .unwrap();
        state.update(cx, |s, _| {
            s.jobs_mut().apply(stop.clone(), JobSource::LocalWorker);
            s.jobs_mut()
                .apply(heartbeat.clone(), JobSource::LocalWorker);
        });
        let phase_after_heartbeat = state.read_with(cx, |s, _| {
            running_jobs(s, true)
                .into_iter()
                .find(|j| j.id == "j-clear")
                .and_then(|j| j.phase)
                .unwrap()
        });
        assert_eq!(
            phase_after_heartbeat.resolve(Locale::EnUs),
            i18n::t_in(Locale::EnUs, Key::MaintenanceStopPolicy)
        );
        state.update(cx, |s, _| {
            s.jobs_mut().apply(next.clone(), JobSource::LocalWorker);
        });
        let phase_after_next = state.read_with(cx, |s, _| {
            running_jobs(s, true)
                .into_iter()
                .find(|j| j.id == "j-clear")
                .and_then(|j| j.phase)
                .unwrap()
        });
        assert_eq!(
            phase_after_next.resolve(Locale::EnUs),
            i18n::t_in(Locale::EnUs, Key::ActivityPhaseSpeaker)
        );

        let mut batch = crate::jobs::WorkerBatch::default();
        batch.push(crate::jobs::WorkerMsg::Progress(stop));
        batch.push(crate::jobs::WorkerMsg::Progress(next));
        batch.push(crate::jobs::WorkerMsg::Progress(heartbeat));
        let drained = batch.into_msgs();
        assert_eq!(drained.len(), 1);
        let crate::jobs::WorkerMsg::Progress(merged) = &drained[0] else {
            panic!("expected merged progress");
        };
        assert_eq!(merged.retention_stop, None);
        assert_eq!(
            merged.message.as_deref(),
            Some("embedding the speaker's turns")
        );
    }

    #[gpui::test]
    fn worker_phases_and_generated_recording_names_relabel_without_changing_the_queue(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::jobs::{ProgressEvent, ProgressEventKind};
        use broscribe_core::queue::{IMPORT_KIND, JobState, PLAYBACK_KIND, Queue};
        use gpui::AppContext as _;
        let (_dir, state) = activity_state(cx);
        let imports = cx.new(|_| ImportRuns::default());
        let session = "s-20240718-154000-abcd";
        let library = state.read_with(cx, |s, _| s.library().clone());
        let queue = Queue::open(library.root()).unwrap();
        let id = library
            .write(|tx| {
                queue.enqueue(
                    tx,
                    RECORD_FINAL_KIND,
                    session,
                    serde_json::json!({"session_id":session}),
                )
            })
            .unwrap();
        let done = library
            .write(|tx| {
                let id = queue.enqueue(tx, IMPORT_KIND, "finished", serde_json::json!({}))?;
                queue.set_state(tx, &id, JobState::Done, None)?;
                Ok(id)
            })
            .unwrap();
        let feed = state.read_with(cx, |s, _| s.activity().clone());
        feed.update(cx, |f, cx| f.refresh(&library, cx));
        cx.run_until_parked();
        state.update(cx, |s, _| {
            // Retention can report progress after the import has completed.
            s.jobs_mut().apply(
                ProgressEvent {
                    event: ProgressEventKind::Progress,
                    job_id: Some(done.to_string()),
                    kind: Some(IMPORT_KIND.into()),
                    meeting_id: None,
                    failure_attempt: None,
                    fraction: None,
                    message: Some("retention after completion failed: /private/synthetic".into()),
                    retention_stop: None,
                },
                JobSource::LocalWorker,
            );
            s.jobs_mut().apply(
                ProgressEvent {
                    event: ProgressEventKind::JobStarted,
                    job_id: Some("j-play".into()),
                    kind: Some(PLAYBACK_KIND.into()),
                    meeting_id: None,
                    failure_attempt: None,
                    fraction: Some(0.5),
                    message: Some("decoding".into()),
                    retention_stop: None,
                },
                JobSource::LocalWorker,
            );
        });
        let mut cached = None;
        for (locale, phase, stamp) in [
            (Locale::EnUs, "Decoding audio", "3:40 PM"),
            (Locale::PtBr, "Decodificando áudio", "15:40"),
            (Locale::FrFr, "Décodage de l’audio", "15:40"),
        ] {
            cx.update(|cx| {
                i18n::apply_locale(locale, cx);
                let app = state.read(cx);
                let rows = rows_from(app, imports.read(cx), &JobEvents::of(app, true), cx);
                let completed = rows.iter().find(|r| r.item.id == done.as_str()).unwrap();
                assert_eq!(completed.item.state, ActivityState::DoneRecently);
                assert_eq!(
                    completed.item.progress.words,
                    i18n::t_in(locale, Key::ActivityBadgeDone)
                );
                let playing = rows.iter().find(|r| r.item.id == "j-play").unwrap();
                let (_, _, speech) = super::super::render::announcement_key(playing).unwrap();
                assert!(playing.item.progress.words.starts_with(phase));
                let speech = cached.get_or_insert(speech);
                assert!(super::super::render::format_announcement(speech, locale).ends_with(phase));
                let saved = rows.iter().find(|r| r.item.id == id.as_str()).unwrap();
                let target = saved.item.target.as_deref().unwrap();
                assert!(target.contains(stamp));
                if locale != Locale::EnUs {
                    assert!(!target.contains("Recording from"));
                }
                assert!(
                    saved
                        .item
                        .progress
                        .words
                        .contains(i18n::t_in(locale, Key::FeedbackGenerationActivityForeign))
                );
                assert!(saved.tasks_ahead.is_none());
            });
        }
        // The agent's issue replaces the job status even if its queue
        // snapshot still says "Transcribing a recording".
        for (code, corrupt, key) in [
            ("corrupt", true, Key::FeedbackAgentSaveAttention),
            (
                recording_words::JOURNAL_LIBRARY_UNKNOWN,
                false,
                Key::FeedbackAgentSaveAttention,
            ),
            ("io", false, Key::ActivityDaemonWaitingToSave),
        ] {
            feed.update(cx, |f, cx| {
                f.authorize_daemon_for_tests(
                    DaemonActivitySnapshot {
                        journal_issues: vec![JournalIssue {
                            session_id: session.into(),
                            code: code.into(),
                            corrupt,
                        }],
                        ..Default::default()
                    },
                    cx,
                );
            });
            cx.update(|cx| {
                let app = state.read(cx);
                let rows = rows_from(app, imports.read(cx), &JobEvents::of(app, true), cx);
                let row = rows.iter().find(|r| r.item.id == id.as_str()).unwrap();
                assert_eq!(row.item.label, i18n::t_in(i18n::locale(cx), key));
                assert!(!row.has_durable_dismiss);
                if row.item.state != ActivityState::Queued {
                    let (_, _, speech) = super::super::render::announcement_key(row).unwrap();
                    for locale in Locale::ALL {
                        assert!(
                            super::super::render::format_announcement(&speech, locale)
                                .contains(i18n::t_in(locale, key))
                        );
                    }
                }
            });
        }
        assert_eq!(queue.get(&id).unwrap().input["session_id"], session);
    }

    #[gpui::test]
    fn p3a_transient_events_respect_seven_tier_and_any_running_excludes_capture_and_discard(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::jobs::activity::{
            ActiveRecordingSnapshot, DaemonActivitySnapshot, QueueSnapshotState,
            SavedSessionSnapshot, StoppedSessionPhase, StoppedSessionSnapshot,
        };
        use crate::jobs::{JobSource, ProgressEvent, ProgressEventKind};
        use gpui::AppContext as _;
        let (_dir, state) = activity_state(cx);
        let feed = state.read_with(cx, |s, _| s.activity().clone());
        let imports = cx.new(|_| ImportRuns::default());

        let t0 = broscribe_core::schema::now();
        let s_disc = "s-disc-transient";
        let s_tier_c = "s-tier-c-transient";
        let s_saved = "s-saved-transient";
        let j_disc = JobId::for_key(RECORD_FINAL_KIND, s_disc).to_string();
        let j_tier_c = JobId::for_key(RECORD_FINAL_KIND, s_tier_c).to_string();
        let j_saved = JobId::for_key(RECORD_FINAL_KIND, s_saved).to_string();

        let mut tier_c_row = transient(
            j_tier_c.clone(),
            "Saving".into(),
            ActivityState::Queued,
            None,
        );
        tier_c_row.session_id = Some(s_tier_c.into());

        let mut queued_summary = transient(
            "j-summary-0".into(),
            "Summarizing".into(),
            ActivityState::Queued,
            None,
        );
        queued_summary.copy_meta = Some(ActivityCopyMeta {
            job_kind: Some("enrich".into()),
            local_runnable_rank: Some(0),
            ..Default::default()
        });

        feed.update(cx, |feed, cx| {
            feed.set_local_items("test-transient", vec![tier_c_row, queued_summary], cx);
            feed.set_queue_snapshot_state_for_tests(
                QueueSnapshotState::Loaded {
                    queue_unreadable: false,
                    unreadable_job_ids: HashSet::new(),
                },
                cx,
            );
            feed.authorize_daemon_for_tests(
                DaemonActivitySnapshot {
                    active: Some(ActiveRecordingSnapshot {
                        session_id: "s-live".into(),
                        title: Some("Live call".into()),
                        started_at: t0,
                        paused: false,
                    }),
                    stopped: vec![StoppedSessionSnapshot {
                        session_id: s_disc.into(),
                        title: Some("Discarding call".into()),
                        phase: StoppedSessionPhase::Discarding {
                            inspection_error: None,
                        },
                        stopped_at: t0.to_utc(),
                        stop_reason: None,
                        conflict_paths: None,
                        frozen_journal_folder: None,
                    }],
                    saved_sessions: [(
                        s_saved.into(),
                        SavedSessionSnapshot {
                            meeting_id: "m-20260415-1000-aaaa".into(),
                            title: None,
                            saved_at: t0.to_utc(),
                        },
                    )]
                    .into_iter()
                    .collect(),
                    journal_issues: vec![JournalIssue {
                        session_id: s_tier_c.into(),
                        code: "io".into(),
                        corrupt: false,
                    }],
                    running_job_id: None,
                },
                cx,
            );
        });

        // First: verify with ZERO worker jobs running (only live capture + daemon discard),
        // queued summary at rank 0 has tasks_ahead == Some(0), NOT Some(1)!
        cx.update(|cx| {
            let app = state.read(cx);
            let events = JobEvents::of(app, true);
            let projected = rows_from(app, imports.read(cx), &events, cx);
            let sum_row = projected
                .iter()
                .find(|r| r.item.id == "j-summary-0")
                .unwrap();
            assert_eq!(
                sum_row.tasks_ahead,
                Some(0),
                "live recording and daemon discard must not inflate any_running / tasks_ahead"
            );
        });

        // The daemon can already be saving a recording while the queue
        // snapshot still lacks its final job. A worker event shares the ID.
        let saving = StoppedSessionSnapshot {
            session_id: "s-saving-transient".into(),
            title: Some("Orbit {name}".into()),
            phase: StoppedSessionPhase::Running,
            stopped_at: t0.to_utc(),
            stop_reason: None,
            conflict_paths: None,
            frozen_journal_folder: None,
        };
        let j_saving = JobId::for_key(RECORD_FINAL_KIND, &saving.session_id).to_string();
        feed.update(cx, |feed, cx| {
            let mut snapshot = feed.daemon_activity().unwrap().clone();
            snapshot.stopped.push(saving);
            feed.authorize_daemon_for_tests(snapshot, cx);
        });

        // Transient events must not duplicate or overwrite reconciled sessions.
        state.update(cx, |s, _| {
            for jid in [&j_disc, &j_tier_c, &j_saved, &j_saving] {
                s.jobs_mut().apply(
                    ProgressEvent {
                        event: ProgressEventKind::JobStarted,
                        job_id: Some(jid.clone()),
                        kind: Some(RECORD_FINAL_KIND.into()),
                        meeting_id: None,
                        failure_attempt: None,
                        fraction: Some(0.5),
                        message: Some("Transcribing".into()),
                        retention_stop: None,
                    },
                    JobSource::Daemon,
                );
            }
            s.jobs_mut().apply(
                ProgressEvent {
                    event: ProgressEventKind::JobFailed,
                    job_id: Some(j_disc.clone()),
                    kind: Some(RECORD_FINAL_KIND.into()),
                    meeting_id: None,
                    failure_attempt: Some("queue:1".into()),
                    fraction: None,
                    message: Some("stale failure".into()),
                    retention_stop: None,
                },
                JobSource::Daemon,
            );
        });

        cx.update(|cx| {
            let app = state.read(cx);
            let events = JobEvents::of(app, true);
            let items = visible_items(app, &events, cx);
            let ids: HashSet<&str> = items.iter().map(|i| i.id.as_str()).collect();
            assert!(ids.contains("daemon-discard:s-disc-transient"));
            assert!(
                !ids.contains(j_disc.as_str()),
                "transient progress/failure must not duplicate Tier 2 daemon-discard row"
            );
            assert!(
                !ids.contains(j_saved.as_str()),
                "transient progress must not duplicate Tier 4 saved_sessions row"
            );
            let tier_c = items.iter().find(|i| i.id == j_tier_c).unwrap();
            assert_eq!(
                tier_c.state,
                ActivityState::Queued,
                "transient progress must not overwrite Tier C automatic-recovery row back to Running"
            );
            assert_eq!(tier_c.progress.words, "BroScribe tries again automatically");
        });
        for locale in Locale::ALL {
            cx.update(|cx| {
                i18n::apply_locale(locale, cx);
                let app = state.read(cx);
                let rows = rows_from(app, imports.read(cx), &JobEvents::of(app, true), cx);
                let row = rows.iter().find(|row| row.item.id == j_saving).unwrap();
                assert_eq!(
                    row.item.label,
                    i18n::fmt_in(
                        locale,
                        Key::ActivityDaemonSavingTitle,
                        &[("title", "Orbit {name}")]
                    )
                );
                assert!(row.item.target.is_none());
                assert_eq!(
                    row.item.progress.words,
                    i18n::t_in(locale, Key::ActivityDaemonSavingWords)
                );
                let (_, _, speech) = super::super::render::announcement_key(row).unwrap();
                assert_eq!(
                    super::super::render::format_announcement(&speech, locale),
                    row.item.label
                );
            });
        }
    }
}
