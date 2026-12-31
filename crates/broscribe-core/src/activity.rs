//! Background activity projected from the durable queue and cleanup receipts.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use chrono::{DateTime, FixedOffset, Local, NaiveDate, TimeDelta, TimeZone};
use serde::{Deserialize, Serialize};

use crate::cleanup::Holder;
use crate::learning::{REIDENTIFY_KIND, ReidentifyInput};
use crate::library::TolerantMeetingLookup;
#[cfg(test)]
use crate::lifecycle::RECORD_MEETING_ID_FILE;
use crate::ops::recording_available_in;
use crate::process::ProcessProbe;
use crate::queue::{
    CONFIRM_KIND, ENRICH_KIND, GENERATION_CANCELLED, Job, JobId, JobState, MANIFEST_KIND,
    MAX_ATTEMPTS, PLAYBACK_KIND, Queue, QueueSnapshot, RECORD_FINAL_KIND, RECORD_PROVISIONAL_KIND,
    REPROCESS_KIND, REVOKED, TEMPLATE_KIND, TRANSLATE_KIND, VECTORS_KIND, default_retry_delay,
    is_import_kind, kind_label,
};
use crate::schema::{Meeting, ProcessingStatus};
use crate::{Library, MeetingId, Result};

pub const SCHEDULED_STORAGE_ROW: &str = "scheduled-storage";
pub const RECENT_FOR: TimeDelta = TimeDelta::minutes(10);
pub const DISCARD_NEEDS_CONFIRMATION: &str = "Discard needs confirmation";

/// Earliest representable local instant on `date` in `tz`, stepping forward
/// minute by minute within that calendar day so a spring-forward gap at
/// midnight (`00:00 -> 01:00`) resolves to the day's first valid time without
/// crossing into the next day.
pub fn local_day_start_in<Tz: TimeZone>(date: NaiveDate, tz: &Tz) -> Option<DateTime<FixedOffset>> {
    let midnight = date.and_hms_opt(0, 0, 0)?;
    (0..1440).find_map(|minute| {
        let candidate = midnight.checked_add_signed(TimeDelta::minutes(minute))?;
        tz.from_local_datetime(&candidate)
            .earliest()
            .map(|dt| dt.fixed_offset())
    })
}

/// Local calendar-day "Done today" retention boundary anchored strictly to
/// `completed_at`'s local date: keeps a user-visible completion until at least
/// `completed_at + RECENT_FOR` and until the earliest representable local
/// midnight on the following calendar day (DST-safe).
pub fn done_today_expiry_in<Tz: TimeZone>(
    completed_at: DateTime<FixedOffset>,
    tz: &Tz,
) -> DateTime<FixedOffset> {
    let Some(min_expiry) = completed_at.checked_add_signed(RECENT_FOR) else {
        return DateTime::<chrono::Utc>::MAX_UTC.fixed_offset();
    };
    let completed_local = completed_at.with_timezone(tz).fixed_offset();
    let next_midnight = completed_local
        .naive_utc()
        .checked_add_offset(*completed_local.offset())
        .and_then(|local| local.date().succ_opt())
        .and_then(|next_day| {
            local_day_start_in(next_day, tz).or_else(|| {
                // If the entire following calendar date was skipped, fall back to
                // minute 1440 (the midnight after it) while keeping `local_day_start_in`
                // strictly bounded to a single calendar day.
                next_day
                    .succ_opt()
                    .and_then(|day_after| day_after.and_hms_opt(0, 0, 0))
                    .and_then(|midnight| tz.from_local_datetime(&midnight).earliest())
                    .map(|dt| dt.fixed_offset())
            })
        });
    next_midnight.map_or(min_expiry, |midnight| min_expiry.max(midnight))
}

/// [`done_today_expiry_in`] using the system [`Local`] time zone.
pub fn done_today_expiry(completed_at: DateTime<FixedOffset>) -> DateTime<FixedOffset> {
    done_today_expiry_in(completed_at, &Local)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivityKind {
    Transcription,
    Import,
    Summary,
    Template,
    Translation,
    SpeakerRecheck,
    ModelDownload,
    PlaybackPreparation,
    VoiceLearning,
    SearchRefresh,
    Other,
}

impl ActivityKind {
    pub fn for_job(kind: &str) -> Self {
        match kind {
            RECORD_FINAL_KIND | RECORD_PROVISIONAL_KIND | REPROCESS_KIND => Self::Transcription,
            kind if is_import_kind(kind) || kind == MANIFEST_KIND => Self::Import,
            ENRICH_KIND => Self::Summary,
            TEMPLATE_KIND => Self::Template,
            TRANSLATE_KIND => Self::Translation,
            REIDENTIFY_KIND => Self::SpeakerRecheck,
            PLAYBACK_KIND => Self::PlaybackPreparation,
            CONFIRM_KIND => Self::VoiceLearning,
            VECTORS_KIND => Self::SearchRefresh,
            _ => Self::Other,
        }
    }

    /// Title of a terminal failure, with the original context when it identifies a target.
    pub fn failed_label(self, label: &str) -> String {
        match self {
            Self::Transcription => "Transcription failed".into(),
            Self::Import => label
                .strip_prefix("Importing ")
                .filter(|name| !matches!(*name, "and transcribing a recording" | "meetings"))
                .map_or_else(
                    || "Import failed".into(),
                    |name| format!("Import failed · {name}"),
                ),
            Self::Summary => "Summary failed".into(),
            Self::Template => label
                .strip_prefix("Running ")
                .filter(|name| *name != "template")
                .map_or_else(
                    || "Template failed".into(),
                    |name| format!("Template failed · {name}"),
                ),
            Self::Translation => "Translation failed".into(),
            Self::SpeakerRecheck => "Speaker recheck failed".into(),
            Self::ModelDownload => format!("Download failed · {label}"),
            Self::PlaybackPreparation => "Playback preparation failed".into(),
            Self::VoiceLearning => "Voice learning failed".into(),
            Self::SearchRefresh => "Search refresh failed".into(),
            Self::Other => "Background job failed".into(),
        }
    }

    /// Title of a terminal failure for a specific queue job kind.
    pub fn failed_label_for_job(self, job_kind: &str, label: &str) -> String {
        if job_kind == RECORD_PROVISIONAL_KIND {
            "Draft transcript failed".into()
        } else {
            self.failed_label(label)
        }
    }
    /// The title of a completed job, retaining the target when the running
    /// label identifies a recording, template or downloaded model.
    pub fn completed_label(self, label: &str) -> String {
        match self {
            Self::Transcription => "Transcription complete".into(),
            Self::Import => match label {
                "Importing meetings" => "Meeting import complete".into(),
                "Importing a recording" | "Importing and transcribing a recording" => {
                    "Recording import complete".into()
                }
                _ => label.strip_prefix("Importing ").map_or_else(
                    || "Import complete".into(),
                    |name| format!("Import complete · {name}"),
                ),
            },
            Self::Summary => "Summary generated".into(),
            Self::Template => label
                .strip_prefix("Running ")
                .filter(|name| *name != "template")
                .map_or_else(
                    || "Template complete".into(),
                    |name| format!("Template complete · {name}"),
                ),
            Self::Translation => "Translation complete".into(),
            Self::SpeakerRecheck => "Speaker recheck complete".into(),
            Self::ModelDownload => format!("Downloaded · {label}"),
            Self::PlaybackPreparation => "Playback ready".into(),
            Self::VoiceLearning => "Voice learning complete".into(),
            Self::SearchRefresh => "Search refreshed".into(),
            Self::Other => "Background job complete".into(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivityState {
    Running,
    Queued,
    Failed,
    DoneWithProblems,
    Stopped,
    DoneRecently,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivityConfirmation {
    Discard,
    RecordingDeletion,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivityMeeting {
    pub id: MeetingId,
    pub title: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActivityProgress {
    pub fraction: Option<f64>,
    pub words: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivityVerb {
    Cancel,
    Retry,
    Open,
    Discard,
    Dismiss,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivityAction {
    pub verb: ActivityVerb,
    /// Arguments to the existing broscribe command, scoped to this library.
    /// An absent command addresses an app-owned action using the item ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<Vec<String>>,
}

impl ActivityAction {
    pub fn cli<'a>(verb: ActivityVerb, args: impl IntoIterator<Item = &'a str>) -> Self {
        Self {
            verb,
            command: Some(args.into_iter().map(str::to_owned).collect()),
        }
    }

    pub fn dismisses_foreign_cleanup(&self) -> bool {
        self.command.as_ref().is_some_and(|args| {
            args.first().is_some_and(|arg| arg == "cleanup")
                && args.last().is_some_and(|arg| arg == "--from-other-profile")
        })
    }

    pub fn keeps_discard(&self) -> bool {
        self.verb == ActivityVerb::Cancel
            && self.command.as_deref().is_some_and(|args| {
                matches!(args, [cmd, action, target, ..]
                    if cmd == "cleanup" && action == "dismiss" && target.starts_with("session:"))
            })
            && !self.dismisses_foreign_cleanup()
    }

    pub fn app(verb: ActivityVerb) -> Self {
        Self {
            verb,
            command: None,
        }
    }
}

/// Generated subjects are distinct from literal meeting and recording titles.
/// The recording timestamp is the local wall clock encoded by the agent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GeneratedTitle {
    Meeting,
    Recording(Option<chrono::NaiveDateTime>),
}

/// Internal UI-only metadata attached to an [`ActivityItem`] for local
/// reconciliation, rank calculation and copy localization; never serialized
/// into CLI or MCP JSON payloads.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ActivityCopyMeta {
    /// Underlying queue job kind (e.g. `record-final`, `reprocess`).
    pub job_kind: Option<String>,
    /// Match local template display names to this exact run, never just the reusable job ID.
    pub template_run: Option<String>,
    /// An explicit name can be identical to the unnamed job's fallback ("template").
    pub template_name: Option<String>,
    /// Only present when the projector supplied the name.
    pub generated_title: Option<GeneratedTitle>,
    /// The counts behind a speaker recheck subtitle, without speaker details.
    pub recheck: Option<Box<crate::learning::LearningCounts>>,
    /// Concise plain-English cause sentence when present.
    pub cause: Option<String>,
    /// Fixed local recovery prefix and instruction, never the stored error.
    pub final_save: Option<(&'static str, &'static str)>,
    /// A local recording has no remaining capture to retry.
    pub missing_capture: bool,
    /// The app merged a complete import-sheet error into this queue row.
    pub import_failure_run: Option<u64>,
    /// Kept when the app adds a more specific cause from a worker event.
    pub profile_explanation: Option<&'static str>,
    /// Underlying queue job `updated_at` timestamp (for daemon completion fences).
    pub updated_at: Option<DateTime<FixedOffset>>,
    /// 0-based runnable position among all local runnable jobs (scheduler order).
    pub local_runnable_rank: Option<usize>,
    /// 0-based runnable position among local runnable provisional draft jobs.
    pub local_provisional_rank: Option<usize>,
    /// For `discard-result:<session>` receipts: whether the recording stayed in
    /// place (Keep recording / partial discard) so recovered work still projects.
    pub recording_remains: bool,
    /// Set on rows overlaid by an unresolved daemon journal issue or blocked
    /// discard so projection, rendering and dispatch never offer or accept Dismiss.
    pub daemon_managed_non_dismissible: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActivityItem {
    pub id: String,
    pub kind: ActivityKind,
    pub label: String,
    pub meeting: Option<ActivityMeeting>,
    /// Human-readable target (e.g. a recording title or start time) when no
    /// saved meeting exists yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    pub state: ActivityState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmation: Option<ActivityConfirmation>,
    pub progress: ActivityProgress,
    /// The first claim, or the time the request entered the queue.
    pub started_at: DateTime<FixedOffset>,
    /// The queue failure represented by this row, for in-app dismissal.
    #[serde(skip)]
    pub failure_attempt: Option<String>,
    /// Whether this failed job needs a missing model (used by the app to offer
    /// Open model settings even after restarting).
    #[serde(skip)]
    pub needs_model: bool,
    /// Whether this failed job holds the user's only copy of a moved file and
    /// therefore must not offer Dismissal (durable or in-memory).
    #[serde(skip)]
    pub holds_only_copy: bool,
    pub actions: Vec<ActivityAction>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<DateTime<FixedOffset>>,
    /// Additional results of an import or meetings changed by a recheck.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub related_meetings: Vec<MeetingId>,
    /// Used only in the app to recognise imports already visible in the queue.
    #[serde(skip)]
    pub import_path: Option<PathBuf>,
    /// Recording session ID for final recording rows, session cleanup rows,
    /// discard receipts and daemon-derived recording rows (never serialized).
    #[serde(skip)]
    pub session_id: Option<String>,
    /// Validated missing model ID extracted from the stored error (never serialized).
    #[serde(skip)]
    pub missing_model_id: Option<String>,
    /// Internal copy/reconciliation metadata (never serialized).
    #[serde(skip)]
    pub copy_meta: Option<ActivityCopyMeta>,
}

impl ActivityItem {
    pub fn new(
        id: impl Into<String>,
        kind: ActivityKind,
        label: impl Into<String>,
        state: ActivityState,
        words: impl Into<String>,
        started_at: DateTime<FixedOffset>,
    ) -> Self {
        Self {
            id: id.into(),
            kind,
            label: label.into(),
            meeting: None,
            target: None,
            state,
            confirmation: None,
            progress: ActivityProgress {
                fraction: None,
                words: words.into(),
            },
            started_at,
            failure_attempt: None,
            needs_model: false,
            holds_only_copy: false,
            actions: Vec::new(),
            expires_at: None,
            related_meetings: Vec::new(),
            import_path: None,
            session_id: None,
            missing_model_id: None,
            copy_meta: None,
        }
    }
}

pub fn sort(items: &mut [ActivityItem]) {
    items.sort_by(|a, b| {
        a.state
            .cmp(&b.state)
            .then_with(|| {
                if a.state == ActivityState::Queued {
                    a.started_at.cmp(&b.started_at)
                } else {
                    b.started_at.cmp(&a.started_at)
                }
            })
            .then_with(|| a.id.cmp(&b.id))
    });
}

/// Prefix shared with the final-save worker for path-free recovery messages.
pub const FINAL_SAVE_KEPT_CAPTURE: &str = "BroScribe kept the original capture.";
/// Prefix shared with the final-save worker when the capture journal is absent.
pub const FINAL_SAVE_MISSING_CAPTURE: &str = "The original capture is not present.";
pub const FINAL_SAVE_UNKNOWN_CAPTURE: &str = "The original capture could not be checked.";

/// Final-save cause when the capture's completion record cannot be written.
pub const FINAL_SAVE_UNRECORDED: &str = "BroScribe could not record that the recording was saved. Restore this recording's records from a backup and try again.";

/// Final-save cause when the published audio is missing or altered.
pub const FINAL_SAVE_AUDIO_MISSING: &str = "The published audio is missing or could not be verified. Move any replacement file aside first. Restore the saved audio and try again. If the audio is still missing after the final save finishes or BroScribe stops retrying, choose Delete recording in the meeting to keep only the transcript.";

const PREVIOUS_FINAL_SAVE_AUDIO_MISSING: &str = "The published audio is missing or could not be verified. Move any replacement file aside first. Restore the saved audio and try again, or choose Delete recording in the meeting while the recording is still missing to keep only the transcript.";

pub const FINAL_SAVE_FAILED: &str = "Recording save needs attention";

/// Queue progress when the failed state itself is the only information.
pub const FAILED_PLACEHOLDER: &str = "Failed";

/// Expose only fixed recovery instructions, including in system notifications.
pub fn final_save_recovery(error: Option<&str>) -> Option<(&'static str, &'static str)> {
    let error = error?.trim();
    let (prefix, cause) = [
        FINAL_SAVE_KEPT_CAPTURE,
        FINAL_SAVE_MISSING_CAPTURE,
        FINAL_SAVE_UNKNOWN_CAPTURE,
    ]
    .into_iter()
    .find_map(|prefix| error.strip_prefix(prefix).map(|cause| (prefix, cause)))?;
    let cause = match cause.trim() {
        PREVIOUS_FINAL_SAVE_AUDIO_MISSING => FINAL_SAVE_AUDIO_MISSING,
        cause => cause,
    };
    let known = [
        "The saved meeting could not be verified. Restore it and try again.",
        "The saved meeting.md could not be verified. Check the meeting folder and try again.",
        "The search index still needs repair. Choose Repair index in Library and try again.",
        FINAL_SAVE_AUDIO_MISSING,
        FINAL_SAVE_UNRECORDED,
    ];
    let instruction = known.into_iter().find(|words| *words == cause).unwrap_or(
        "The saved recording could not be verified. Check the meeting folder and try again.",
    );
    Some((prefix, instruction))
}

fn unwrap_stored_error(error: &str) -> &str {
    let trimmed = error.trim();
    trimmed
        .strip_prefix("loading the models failed: ")
        .map(str::trim)
        .unwrap_or(trimmed)
}

/// Whether a job's stored error indicates a missing model.
pub fn error_needs_model(error: Option<&str>) -> bool {
    let Some(error) = error.map(unwrap_stored_error) else {
        return false;
    };
    error.starts_with("model missing:") || error == "model_missing"
}

/// Extracts a validated registry model ID from a stored `model missing: ...`
/// error string, rejecting file paths, placeholders and invalid characters.
pub fn model_missing_id(stored: &str) -> Option<&str> {
    let error = unwrap_stored_error(stored);
    let rest = error.strip_prefix("model missing:")?.trim_start();
    let rest = rest.strip_prefix("model ").unwrap_or(rest).trim_start();
    if rest.starts_with('/') || rest.starts_with('\\') {
        return None;
    }
    // Reject Windows drive paths such as `c:\...` or `c:/...`.
    if rest.as_bytes().get(1) == Some(&b':') && matches!(rest.as_bytes().get(2), Some(b'\\' | b'/'))
    {
        return None;
    }
    let token = rest
        .split(|c: char| c.is_whitespace() || c == ':')
        .next()
        .unwrap_or("");
    crate::config::validate_model_id(token).ok()?;
    Some(token)
}

/// The cause of a job refused with [`crate::ops::RECORDING_CHANGED`].
pub const RECORDING_REPLACED: &str =
    "The recording file was replaced. Put the original back, or import the new one.";

/// Durable, path-free, text-free cause when upgrading a saved partial
/// recording cannot match manual transcript edits to the new segmentation.
pub const RECORDING_UPGRADE_EDITS_AMBIGUOUS_CAUSE: &str = "Couldn't apply the recovered audio automatically because manual transcript edits no longer match the new segmentation. The saved version and original recording files were kept intact. Review or restore the edited lines, then try saving again.";

/// Durable, path-free cause when a partial rescue would not improve upon an
/// already saved partial meeting.
pub const PARTIAL_RESCUE_REGRESSION_CAUSE: &str = "The remaining recording audio would not recover more than the already saved partial version. Nothing was changed and original files stay on disk.";

/// Whether a failed finalization job's stored error is specifically a terminal
/// partial-upgrade refusal (matching both the worker's full durable cause
/// strings and their canonical short error codes).
pub fn is_partial_upgrade_refusal(error: Option<&str>) -> bool {
    let Some(error) = error.map(unwrap_stored_error) else {
        return false;
    };
    error == "partial_rescue_regression"
        || error == "recording_upgrade_edits_ambiguous"
        || error == crate::confirmation::CHANGED_CODE
        || error.starts_with(PARTIAL_RESCUE_REGRESSION_CAUSE)
        || error.starts_with(RECORDING_UPGRADE_EDITS_AMBIGUOUS_CAUSE)
        || error.starts_with("The preview changed. Review it before confirming again.")
}

/// Plain, path-free cause for a failed queue job's stored error.
pub fn failed_job_cause(kind: &str, error: Option<&str>) -> Option<&'static str> {
    const RECORDING_FOLDER_CONFLICT: &str = "A meeting folder already uses this recording's ID. Move the conflicting folder out of the library, then try saving again.";
    const RECORDING_REFERENCE_UNMATCHED: &str =
        "Restore the older recording job's original meeting reference, then try saving again.";

    let error = unwrap_stored_error(error?);
    if error.is_empty() {
        return None;
    }
    if error == "recording_upgrade_edits_ambiguous"
        || error.starts_with(RECORDING_UPGRADE_EDITS_AMBIGUOUS_CAUSE)
    {
        return Some(RECORDING_UPGRADE_EDITS_AMBIGUOUS_CAUSE);
    }
    if error == "partial_rescue_regression" || error.starts_with(PARTIAL_RESCUE_REGRESSION_CAUSE) {
        return Some(PARTIAL_RESCUE_REGRESSION_CAUSE);
    }
    if error.starts_with(RECORDING_FOLDER_CONFLICT) {
        return Some(RECORDING_FOLDER_CONFLICT);
    }
    if error.starts_with(RECORDING_REFERENCE_UNMATCHED) {
        return Some(RECORDING_REFERENCE_UNMATCHED);
    }
    if error.ends_with(crate::ops::RECORDING_CHANGED) {
        return Some(RECORDING_REPLACED);
    }
    match error {
        "worker crashed" | "worker exited without completing the job" => {
            return Some("The background worker stopped unexpectedly.");
        }
        "worker exhausted its attempts" => {
            return Some("Every attempt stopped unexpectedly.");
        }
        "interrupted" => {
            return Some("The job was interrupted before it finished.");
        }
        _ => {}
    }
    if let Some(rest) = error.strip_prefix("consent required: ") {
        return Some(match rest.trim() {
            crate::publication::PROVIDER_APPROVAL_CHANGED => {
                crate::publication::PROVIDER_APPROVAL_CHANGED
            }
            crate::publication::SEARCH_APPROVAL_CHANGED => {
                crate::publication::SEARCH_APPROVAL_CHANGED
            }
            _ => "The provider isn't turned on.",
        });
    }
    let transcription = matches!(
        kind,
        RECORD_FINAL_KIND | RECORD_PROVISIONAL_KIND | REPROCESS_KIND
    );
    let speech = transcription || is_import_kind(kind) || kind == MANIFEST_KIND;
    let missing_file = if transcription {
        "Part of the recording is missing."
    } else {
        "A required file or item is missing."
    };
    let speaker = matches!(kind, REIDENTIFY_KIND | CONFIRM_KIND);
    let search = kind == VECTORS_KIND;
    let prefix = error
        .split_once(':')
        .map(|(prefix, _)| prefix)
        .unwrap_or(error);
    match prefix {
        "model missing" | "model_missing" => Some(if speech {
            "A speech model it needs isn't installed."
        } else if speaker {
            "A speaker model it needs isn't installed."
        } else if search {
            "A search model it needs isn't installed."
        } else {
            "A required helper model isn't installed."
        }),
        "schema error" | "decode error" | "schema" | "decode" => {
            Some("Its saved data couldn't be read.")
        }
        "inference error" | "inference" => Some(if speech {
            "A speech model on this computer couldn't finish."
        } else if speaker {
            "A speaker model on this computer couldn't finish."
        } else if search {
            "A search model on this computer couldn't finish."
        } else {
            "A helper model on this computer couldn't finish."
        }),
        "library busy" | "library_busy" | "busy" => Some("BroScribe is busy with the library."),
        "lease lost" | "lease_lost" => Some("Another BroScribe process took over this work."),
        "daemon unavailable" => Some("BroScribe Agent isn't running."),
        "sign-in required" => Some("You need to sign in again."),
        "not configured" => Some("It isn't set up yet."),
        "unsupported" => Some("This isn't supported here."),
        "invalid manifest" => Some("The import manifest couldn't be read."),
        "not found" | "not_found" => Some(missing_file),
        "io" => Some("BroScribe couldn't read or write a file."),
        _ => {
            let (_, number) = error.trim_end_matches(')').rsplit_once("(os error ")?;
            let number: i32 = number.trim().parse().ok()?;
            match std::io::Error::from_raw_os_error(number).kind() {
                std::io::ErrorKind::NotFound => Some(missing_file),
                std::io::ErrorKind::PermissionDenied => {
                    Some("BroScribe isn't allowed to open a required file.")
                }
                _ => Some("BroScribe couldn't read or write a file."),
            }
        }
    }
}

/// Daemon-owned state of a stopped recording session, consulted lazily when
/// projecting failed recording jobs into Activity.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RecordingSessionState {
    pub retryable: bool,
    pub discardable: bool,
    pub title: Option<String>,
    pub issue_code: Option<String>,
    pub issue_corrupt: bool,
    pub frozen_journal_folder: Option<PathBuf>,
}

/// Result of consulting the matching agent about a failed recording session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RecordingSessionLookup {
    /// The agent is disconnected, unreachable, or serving another library.
    Unavailable,
    /// The matching agent answered and the session is still in its stopped list.
    Stopped(RecordingSessionState),
    /// The matching agent answered and the session is no longer in its stopped list.
    Gone,
}

/// Diagnostic details and discard metadata for a failed queue job. Never
/// rendered inline in the Activity row; used by Copy details and the
/// Discard recording confirmation dialog.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JobFailureDetails {
    pub text: String,
    pub discard_name: Option<String>,
    pub frozen_journal_folder: Option<PathBuf>,
}

fn state(job: &Job, held: bool) -> ActivityState {
    if matches!(job.error.as_deref(), Some(GENERATION_CANCELLED | REVOKED)) {
        return ActivityState::Stopped;
    }
    match job.state {
        JobState::Done => ActivityState::DoneRecently,
        JobState::Running | JobState::Analyzed if held => ActivityState::Running,
        JobState::Failed
            if job.attempts >= MAX_ATTEMPTS || job.is_interactive() || job.keeps_file() =>
        {
            ActivityState::Failed
        }
        JobState::Running | JobState::Analyzed if job.is_interactive() => ActivityState::Stopped,
        _ => ActivityState::Queued,
    }
}

fn retry<'a>(
    lib: &'a Library,
    job: &Job,
    meeting: Option<&Meeting>,
    meetings_lookup: &mut Option<Option<TolerantMeetingLookup<'a>>>,
    state: ActivityState,
    recording_session: Option<&RecordingSessionState>,
) -> Option<ActivityAction> {
    if !lib.can_run_job(job)
        || !matches!(state, ActivityState::Failed | ActivityState::Stopped)
        || job.error.as_deref() == Some(REVOKED)
    {
        return None;
    }
    let input = |key| job.input.get(key).and_then(serde_json::Value::as_str);
    let id = meeting.map(|m| m.id.as_str());
    // One argument per value (`--to=<lang>`, etc.), so values starting with `-`
    // or matching global flags never read as options.
    let to_arg;
    let lang_arg;
    let provider_arg;
    let expect_arg;
    let mut args: Vec<String> = match job.kind.as_str() {
        RECORD_FINAL_KIND if state == ActivityState::Failed => {
            let session = input("session_id")
                .filter(|_| recording_session.is_some_and(|session| session.retryable))?;
            vec!["record", "retry", "--session", session]
        }
        PLAYBACK_KIND => {
            let lookup = meetings_lookup
                .get_or_insert_with(|| lib.meeting_lookup_tolerant().ok())
                .as_ref()?;
            meeting.filter(|meeting| recording_available_in(lookup, meeting))?;
            vec!["queue", "retry-playback", job.id.as_str()]
        }
        REPROCESS_KIND => {
            let mut args = vec!["reprocess", id?, "--queue"];
            if let Some(profile) = input("profile") {
                args.extend(["--profile", profile]);
            }
            if job.input["asr_only"] == true {
                args.push("--asr-only");
            }
            if let Some(language) = input("language") {
                lang_arg = format!("--lang={language}");
                args.push(&lang_arg);
            }
            args
        }
        ENRICH_KIND => vec!["enrich", id?, "--queue"],
        TEMPLATE_KIND if input("template_id")?.starts_with('-') => {
            vec!["templates", "run", id?, "--queue"]
        }
        TEMPLATE_KIND => vec!["templates", "run", id?, input("template_id")?, "--queue"],
        TRANSLATE_KIND => {
            if let Some(run) = job.generation_run.as_deref()
                && let Some(meeting) = meeting.filter(|meeting| job.generation_published(meeting))
            {
                // A superseded translation has no result left to repair.
                meeting.translations.get(input("lang")?)?;
                return Some(ActivityAction::cli(
                    ActivityVerb::Retry,
                    ["queue", "repair-translation", job.id.as_str(), "--run", run],
                ));
            }
            to_arg = format!(
                "--to={}",
                crate::translation::normalize_lang(input("lang")?).ok()?
            );
            let mut args = vec!["transcript", "translate", id?, &to_arg, "--queue"];
            if let Some(provider) = input("provider") {
                provider_arg = format!("--provider={provider}");
                args.push(&provider_arg);
            }
            if let Some(expected) = input("provider_confirmation") {
                expect_arg = format!("--expect-providers={expected}");
                args.push(&expect_arg);
            }
            args
        }
        _ => return None,
    }
    .into_iter()
    .map(str::to_owned)
    .collect();
    if matches!(job.kind.as_str(), ENRICH_KIND | TEMPLATE_KIND) {
        // A retry is still bound to the destination the user confirmed, but
        // is a request of its own: without `Config::recorded_opt_in`.
        // Older jobs without a confirmation keep the CLI's consent checks.
        if let Some(expected) = input("provider_confirmation").and_then(|c| c.split('@').next()) {
            args.push(format!("--expect-providers={expected}"));
        }
        if job.input["instructions"].is_string() {
            // Supply the original instructions over stdin. Their contents
            // stay out of this snapshot and the command's arguments.
            args.push("--instructions-stdin".into());
        }
        if job.kind == ENRICH_KIND
            && let Some(template) = input("template")
        {
            // A summary's own template choice: `""` is the standard summary.
            // `--retry-template=<id>` keeps valid leading hyphens out of flag parsing.
            match template {
                "" => args.push("--no-template".into()),
                id if crate::templates::validate_id(id).is_ok() => {
                    args.push(format!("--retry-template={id}"));
                }
                _ => {}
            }
        }
        if let Some(provider) = input("provider") {
            if provider.starts_with('-') {
                args.push(format!("--provider={provider}"));
            } else {
                args.extend(["--provider".to_owned(), provider.to_owned()]);
            }
            if let Some(model) = input("model") {
                args.extend(["--model".to_owned(), model.to_owned()]);
            }
        }
    }
    if job.kind == TEMPLATE_KIND
        && let Some(template) = input("template_id").filter(|id| id.starts_with('-'))
    {
        args.extend(["--".to_owned(), template.to_owned()]);
    }
    Some(ActivityAction::cli(
        ActivityVerb::Retry,
        args.iter().map(String::as_str),
    ))
}

/// Rows and their next queue refresh deadline.
#[derive(Default)]
pub struct ActivitySnapshot {
    pub items: Vec<ActivityItem>,
    /// Re-read the queue then, even without a filesystem event.
    pub next_lease_check: Option<DateTime<FixedOffset>>,
    /// Raw causes for failed generations, only for local presentation through
    /// the app's generation error mapping. Never part of serialized rows.
    pub generation_failures: HashMap<String, String>,
    /// Local details for pending removals, by row ID.
    pub cleanup_details: HashMap<String, CleanupDetails>,
    /// Local diagnostic details and discard metadata for failed queue jobs, by row ID.
    pub job_details: HashMap<String, JobFailureDetails>,
    /// Failed queue jobs intentionally hidden by this snapshot (durably
    /// dismissed or superseded draft jobs), mapped to their current failure
    /// attempt token so live event views never resurrect them.
    pub suppressed_failures: HashMap<String, Option<String>>,
    /// Source paths of durably dismissed failed import jobs and their start
    /// times, so local import-sheet rows for the same failed run stay hidden.
    pub suppressed_import_paths: HashMap<PathBuf, DateTime<FixedOffset>>,
    /// Whether reading the job queue itself failed (`Err`, distinct from an
    /// absent `.queue` directory which leaves this `false`).
    pub queue_unreadable: bool,
    /// Job IDs whose individual `job.json` could not be read (`QueueSnapshot.invalid`).
    pub unreadable_job_ids: HashSet<String>,
    /// Recording session -> meeting ID links observed on local non-revoked
    /// recording jobs (including durably dismissed or expired rows), so Today
    /// can suppress stale failed cards without re-scanning meeting folders.
    pub session_meetings: HashMap<String, MeetingId>,
}

pub const UNREADABLE_CLEANUP_LIST_ROW: &str = "cleanup-list-unreadable";
pub const UNREADABLE_QUEUE_ROW: &str = "queue-unreadable";
pub const MANUAL_FOLDER_RECEIPT_ROW: &str = "manual-folder";

pub struct CleanupDetails {
    /// Paths and reasons for Copy details, never shown in the row.
    pub text: String,
    /// The person or unsaved recording named by the pending action.
    pub target_name: Option<String>,
    pub target: Option<crate::cleanup::Target>,
    pub interruption_warning: Option<&'static str>,
    /// Folder to reveal with Show folder (e.g. a legacy recording left in place).
    pub folder: Option<std::path::PathBuf>,
}

/// Cleanup results scoped to the open profile and library.
#[derive(Clone, Copy)]
pub enum CleanupReceipt {
    ScheduledStorage,
    ManualFolder,
    RecordingRecovery,
    SavedCaptions,
    ManualJournal,
    ProfileMerge,
    TemplateFiles,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ReceiptRetainedItem {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    line: String,
}

impl ReceiptRetainedItem {
    fn from_left_item(item: &crate::cleanup::LeftItem) -> Self {
        Self {
            // Only valid UTF-8 paths serialize to JSON; keep non-UTF-8 paths as
            // `None` so writing never regresses and reading treats them as uncertain.
            path: item.path.to_str().map(PathBuf::from),
            line: crate::cleanup::LeftItem::details(std::slice::from_ref(item)),
        }
    }

    fn is_present_or_unknown(&self) -> bool {
        self.path
            .as_deref()
            .is_none_or(crate::cleanup::present_or_unknown)
    }

    fn detail_line(&self) -> std::borrow::Cow<'_, str> {
        if !self.line.is_empty() {
            std::borrow::Cow::Borrowed(&self.line)
        } else if let Some(path) = &self.path {
            std::borrow::Cow::Owned(path.display().to_string())
        } else {
            std::borrow::Cow::Borrowed("")
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ReceiptRecord {
    at: DateTime<FixedOffset>,
    words: String,
    #[serde(default)]
    details: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    job_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    retained: Vec<ReceiptRetainedItem>,
}

#[derive(Deserialize)]
struct StoredScheduledReceipt(
    DateTime<FixedOffset>,
    String,
    String,
    #[serde(default)] bool,
    #[serde(default)] serde::de::IgnoredAny,
);

impl CleanupReceipt {
    pub const DIR: &str = "activity";
    pub const FILE_PREFIX: &str = "cleanup-receipt-";

    /// Validates the kind and returns the profile hash in a receipt filename.
    pub fn file_profile(name: &str) -> Option<&str> {
        Self::profile_from_stem(
            name.strip_prefix(Self::FILE_PREFIX)?
                .strip_suffix(".json")?,
        )
    }

    pub fn profile_from_stem(stem: &str) -> Option<&str> {
        let (kind, profile) = stem.rsplit_once('-')?;
        (kind.split('-').all(|word| {
            !word.is_empty()
                && word
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        }) && profile.len() == 64
            && profile
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
        .then_some(profile)
    }

    fn name(self) -> (&'static str, &'static str) {
        match self {
            Self::ScheduledStorage => (SCHEDULED_STORAGE_ROW, "Storage rule applied"),
            Self::ManualFolder => (MANUAL_FOLDER_RECEIPT_ROW, "Meeting folder removed"),
            Self::RecordingRecovery => ("recording-recovery", "Recording recovery"),
            Self::SavedCaptions => ("saved-captions", "Saved captions kept"),
            Self::ManualJournal => ("manual-journal", "Recording folder removed"),
            Self::ProfileMerge => ("profile-merge", "Profiles merged"),
            Self::TemplateFiles => ("template-files", "Template files kept"),
        }
    }

    fn profile_key(lib: &Library) -> String {
        let fallback = lib.cleanup_profile().unwrap_or(lib.root());
        lib.job_profile()
            .map(str::to_owned)
            .unwrap_or_else(|| crate::schema::sha256_hex(fallback.as_os_str().as_encoded_bytes()))
    }

    fn legacy_path(self, lib: &Library) -> PathBuf {
        let profile = Self::profile_key(lib);
        lib.root().join(crate::paths::INDEX_DIR).join(format!(
            "{}{}-{profile}.json",
            Self::FILE_PREFIX,
            self.name().0
        ))
    }

    fn path(self, lib: &Library) -> PathBuf {
        profile_activity_path(lib, self.name().0).unwrap_or_else(|| self.legacy_path(lib))
    }

    fn write(self, lib: &Library, value: &impl Serialize) -> Result<()> {
        let path = self.path(lib);
        let _lock = lib
            .cleanup_data_dir()
            .map(|_| lock_activity_dir(&path))
            .transpose()?;
        Self::write_path(&path, value)
    }

    fn write_path(path: &std::path::Path, value: &impl Serialize) -> Result<()> {
        let bytes = serde_json::to_vec(value).map_err(|error| {
            crate::Error::Internal(format!("Serializing Activity receipt: {error}"))
        })?;
        crate::fsutil::write_atomic_with_mode(path, &bytes, Some(0o600))
    }

    fn migrate(self, lib: &Library, path: &std::path::Path) -> Result<()> {
        let old = self.legacy_path(lib);
        if path == old || !crate::cleanup::regular_file(&old)? {
            return Ok(());
        }
        let _lock = lock_activity_dir(path)?;
        let Some(root) = crate::cleanup::StoreRoot::open(lib.root())? else {
            return Ok(());
        };
        let Ok(Some(source)) = root.check(&old, std::fs::Metadata::is_file) else {
            return Ok(());
        };
        if let Some((old_record, old_stopped)) = self.read_path(&source) {
            let mark = crate::ledger::file_mark(&source)?;
            let older_problem = matches!(self, Self::ScheduledStorage)
                && (old_stopped || !old_record.details.is_empty());
            let replaces_clean = older_problem
                && self
                    .read_path(path)
                    .is_some_and(|(record, stopped)| !stopped && record.details.is_empty());
            if replaces_clean || !crate::cleanup::present(path)? {
                let bytes =
                    std::fs::read(&source).map_err(|error| crate::Error::io_at(&source, error))?;
                crate::fsutil::write_atomic_with_mode(path, &bytes, Some(0o600))?;
            }
            root.remove_file(&old, &mark)?;
        }
        Ok(())
    }

    /// Dismiss the exact scheduled receipt shown in Activity.
    pub fn dismiss_scheduled(lib: &Library, expected: Option<&str>) -> Result<()> {
        let receipt = Self::ScheduledStorage;
        let path = receipt.path(lib);
        receipt.migrate(lib, &path)?;
        let _lock = lock_activity_dir(&path)?;
        let Some((record, stopped)) = receipt.read_path(&path) else {
            return Ok(());
        };
        if expected.is_some_and(|stamp| stamp != record.at.to_rfc3339()) {
            return Err(crate::confirmation::changed());
        }
        if stopped || !record.details.is_empty() {
            crate::cleanup::remove_file(&path)?;
        }
        Ok(())
    }

    pub fn publish(
        self,
        lib: &Library,
        mut words: String,
        retained: &[crate::cleanup::LeftItem],
    ) -> Result<()> {
        if !retained.is_empty() {
            words.push_str(" Some files stayed in place. See Copy details.");
        }
        self.write(
            lib,
            &ReceiptRecord {
                at: crate::schema::now(),
                words,
                details: crate::cleanup::LeftItem::details(retained),
                job_id: None,
                retained: Vec::new(),
            },
        )
    }

    /// Publishes a cleanup receipt associated with a specific job ID so a
    /// subsequent clean completion of that job can withdraw its own stale
    /// receipt without erasing another session's warning.
    pub fn publish_for_job(
        self,
        lib: &Library,
        job_id: &str,
        mut words: String,
        retained: &[crate::cleanup::LeftItem],
    ) -> Result<()> {
        if !retained.is_empty() {
            words.push_str(" Some files stayed in place. See Copy details.");
        }
        let retained_items = if matches!(self, Self::RecordingRecovery) {
            retained
                .iter()
                .map(ReceiptRetainedItem::from_left_item)
                .collect()
        } else {
            Vec::new()
        };
        self.write(
            lib,
            &ReceiptRecord {
                at: crate::schema::now(),
                words,
                details: crate::cleanup::LeftItem::details(retained),
                job_id: Some(job_id.to_owned()),
                retained: retained_items,
            },
        )
    }

    /// Clears this receipt only when it belongs to `job_id`, preserving any
    /// warning written by another session.
    pub fn clear_for_job(self, lib: &Library, job_id: &str) -> Result<()> {
        let path = self.path(lib);
        let _lock = lib
            .cleanup_data_dir()
            .map(|_| lock_activity_dir(&path))
            .transpose()?;
        if let Some((record, _)) = self.read_path(&path)
            && record.job_id.as_deref() == Some(job_id)
        {
            crate::cleanup::remove_file(&path)?;
        }
        Ok(())
    }

    /// Records a notice after the caller has committed its work.
    pub fn publish_saved_captions(
        lib: &Library,
        kept: impl IntoIterator<Item = impl AsRef<std::path::Path>>,
    ) {
        let paths: std::collections::BTreeSet<_> = kept
            .into_iter()
            .map(|path| path.as_ref().display().to_string())
            .collect();
        let words = match paths.len() {
            0 => return,
            1 => "Kept captions.jsonl in place without using it. See Copy details.".into(),
            count => {
                format!("Kept {count} caption files in place without using them. See Copy details.")
            }
        };
        let details = paths
            .into_iter()
            .map(|path| format!("{path} — could not be verified against the meeting's file ledger"))
            .collect::<Vec<_>>()
            .join("\n");
        if let Err(error) = Self::SavedCaptions.write(
            lib,
            &ReceiptRecord {
                at: crate::schema::now(),
                words,
                details,
                job_id: None,
                retained: Vec::new(),
            },
        ) {
            tracing::warn!(
                code = error.code(),
                "could not save the kept captions Activity receipt"
            );
        }
    }

    pub fn publish_scheduled_storage(
        lib: &Library,
        words: String,
        details: String,
        interrupted: bool,
        report: &impl Serialize,
    ) -> Result<()> {
        let receipt = Self::ScheduledStorage;
        let path = receipt.path(lib);
        receipt.migrate(lib, &path)?;
        let _lock = lock_activity_dir(&path)?;
        if !interrupted
            && details.is_empty()
            && receipt
                .read_path(&path)
                .is_some_and(|(record, stopped)| stopped || !record.details.is_empty())
        {
            return Ok(());
        }
        Self::write_path(
            &path,
            &(crate::schema::now(), words, details, interrupted, report),
        )
    }

    fn read_record(self, lib: &Library) -> Option<(ReceiptRecord, bool)> {
        let path = self.path(lib);
        if let Err(error) = self.migrate(lib, &path) {
            tracing::warn!(code = error.code(), "could not move the Activity receipt");
        }
        self.read_path(&path).or_else(|| {
            lib.cleanup_data_dir()
                .and_then(|_| self.read_path(&self.legacy_path(lib)))
        })
    }

    fn read_path(self, path: &std::path::Path) -> Option<(ReceiptRecord, bool)> {
        if !matches!(crate::cleanup::regular_file(path), Ok(true)) {
            return None;
        }
        if let Ok(record) = crate::fsutil::read_json::<ReceiptRecord>(path) {
            return Some((record, false));
        }
        crate::fsutil::read_json::<StoredScheduledReceipt>(path)
            .ok()
            .map(
                |StoredScheduledReceipt(at, words, details, interrupted, _)| {
                    (
                        ReceiptRecord {
                            at,
                            words,
                            details,
                            job_id: None,
                            retained: Vec::new(),
                        },
                        matches!(self, Self::ScheduledStorage) && interrupted,
                    )
                },
            )
    }

    fn add(self, lib: &Library, at: DateTime<FixedOffset>, snapshot: &mut ActivitySnapshot) {
        if let Some((record, interrupted)) = self.read_record(lib) {
            self.add_row(self.name().0, record, interrupted, at, snapshot);
        }
    }

    fn add_row(
        self,
        id: &str,
        mut record: ReceiptRecord,
        interrupted: bool,
        at: DateTime<FixedOffset>,
        snapshot: &mut ActivitySnapshot,
    ) {
        if matches!(self, Self::RecordingRecovery)
            && record.job_id.is_some()
            && !record.retained.is_empty()
        {
            let live: Vec<_> = record
                .retained
                .iter()
                .filter(|item| item.is_present_or_unknown())
                .collect();
            if live.is_empty() {
                return;
            }
            let live_details = live
                .iter()
                .map(|item| item.detail_line())
                .filter(|line| !line.is_empty())
                .collect::<Vec<_>>()
                .join("\n");
            if !live_details.is_empty() {
                record.details = live_details;
            }
        }
        let started_at = record.at;
        let dismissible_problem =
            matches!(self, Self::ScheduledStorage) && (interrupted || !record.details.is_empty());
        let durable_recovery =
            matches!(self, Self::RecordingRecovery) && !record.details.is_empty();
        let problem = dismissible_problem || durable_recovery;
        let expires_at = (!problem).then(|| done_today_expiry(started_at));
        if expires_at.is_some_and(|expires_at| expires_at <= at) {
            return;
        }
        let label = if interrupted {
            "Storage rule stopped"
        } else {
            self.name().1
        }
        .into();
        if !record.details.is_empty() {
            snapshot.cleanup_details.insert(
                id.into(),
                CleanupDetails {
                    text: record.details,
                    target_name: None,
                    target: None,
                    interruption_warning: None,
                    folder: None,
                },
            );
        }
        snapshot.items.push(ActivityItem {
            id: id.into(),
            kind: ActivityKind::Other,
            label,
            meeting: None,
            target: None,
            state: if problem {
                ActivityState::DoneWithProblems
            } else {
                ActivityState::DoneRecently
            },
            confirmation: None,
            progress: ActivityProgress {
                fraction: None,
                words: record.words,
            },
            started_at: record.at,
            failure_attempt: None,
            needs_model: false,
            holds_only_copy: false,
            actions: dismissible_problem
                .then(|| {
                    ActivityAction::cli(
                        ActivityVerb::Cancel,
                        [
                            "cleanup",
                            "dismiss",
                            id,
                            "--expect-entry",
                            &record.at.to_rfc3339(),
                        ],
                    )
                })
                .into_iter()
                .collect(),
            expires_at,
            related_meetings: Vec::new(),
            import_path: None,
            session_id: None,
            missing_model_id: None,
            copy_meta: None,
        });
    }
}

/// One read of the queue and at most one lookup per linked meeting. A
/// missing meeting or its unreadable record cannot hide unrelated activity.
pub fn snapshot(
    lib: &Library,
    probe: &dyn ProcessProbe,
    at: DateTime<FixedOffset>,
) -> Result<ActivitySnapshot> {
    snapshot_with_recording_sessions(lib, probe, at, |_| RecordingSessionLookup::Unavailable)
}

/// Options controlling optional expensive checks in [`snapshot_with_options`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SnapshotOptions {
    /// Skip `older_storage` (`Config::load` + meeting folder inventory scan).
    /// Used on queue-record-only refreshes (such as 5-second worker lease
    /// heartbeats) where callers retain the previously discovered notice row.
    pub skip_older_storage: bool,
}

/// Like [`snapshot`], also carrying the matching agent's
/// connection state and stopped-recording metadata (title, discardability, and
/// journal issues) for failed recording jobs. The callback is invoked lazily
/// only when a failed final recording job needs it.
pub fn snapshot_with_recording_sessions(
    lib: &Library,
    probe: &dyn ProcessProbe,
    at: DateTime<FixedOffset>,
    recording_session: impl FnMut(&str) -> RecordingSessionLookup,
) -> Result<ActivitySnapshot> {
    snapshot_with_options(
        lib,
        probe,
        at,
        SnapshotOptions::default(),
        recording_session,
    )
}

/// [`snapshot_with_recording_sessions`] with explicit [`SnapshotOptions`].
pub fn snapshot_with_options(
    lib: &Library,
    probe: &dyn ProcessProbe,
    at: DateTime<FixedOffset>,
    options: SnapshotOptions,
    recording_session: impl FnMut(&str) -> RecordingSessionLookup,
) -> Result<ActivitySnapshot> {
    let mut meetings_lookup: Option<Option<TolerantMeetingLookup<'_>>> = None;
    let queue = Queue::open_existing(lib.root()).and_then(|queue| {
        queue
            .map(|queue| queue.snapshot().map(|snapshot| (queue, snapshot)))
            .transpose()
    });
    let mut activity = match queue {
        Ok(Some((queue, snapshot))) => queue_activity(
            lib,
            &queue,
            snapshot,
            probe,
            at,
            &mut meetings_lookup,
            recording_session,
        ),
        Ok(None) => ActivitySnapshot::default(),
        Err(error) => {
            tracing::warn!(code = error.code(), "the job queue could not be read");
            ActivitySnapshot {
                items: vec![ActivityItem {
                    id: UNREADABLE_QUEUE_ROW.into(),
                    kind: ActivityKind::Other,
                    label: "Couldn't read the job queue".into(),
                    meeting: None,
                    target: None,
                    state: ActivityState::Failed,
                    confirmation: None,
                    progress: ActivityProgress {
                        fraction: None,
                        words: "Restore access to the job queue, then choose Try again.".into(),
                    },
                    started_at: Default::default(),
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
                }],
                queue_unreadable: true,
                ..ActivitySnapshot::default()
            }
        }
    };
    CleanupReceipt::ScheduledStorage.add(lib, at, &mut activity);
    CleanupReceipt::ManualFolder.add(lib, at, &mut activity);
    CleanupReceipt::RecordingRecovery.add(lib, at, &mut activity);
    CleanupReceipt::SavedCaptions.add(lib, at, &mut activity);
    CleanupReceipt::ManualJournal.add(lib, at, &mut activity);
    CleanupReceipt::ProfileMerge.add(lib, at, &mut activity);
    CleanupReceipt::TemplateFiles.add(lib, at, &mut activity);
    if !options.skip_older_storage
        && let Err(error) = older_storage(lib, &mut activity)
    {
        tracing::debug!(code = error.code(), "reading the older recordings notice");
    }
    pending_removals(
        lib,
        probe,
        &mut meetings_lookup,
        &mut activity.items,
        &mut activity.cleanup_details,
    );
    if lib.profile_claims_error().is_some() {
        activity.items.push(ActivityItem {
            id: "profile-claims-unreadable".into(),
            kind: ActivityKind::Other,
            label: crate::maintenance::CLAIMS_READ_WARNING.into(),
            meeting: None,
            target: None,
            state: ActivityState::Failed,
            confirmation: None,
            progress: ActivityProgress {
                fraction: None,
                words: "This profile is using its existing data folder. Restore access to the profile claims registry, then restart BroScribe.".into(),
            },
            started_at: Default::default(),
            failure_attempt: None,
            needs_model: false,
            holds_only_copy: false,
            actions: Vec::new(),
            expires_at: None,
            related_meetings: Vec::new(),
            import_path: None,
            session_id: None,
            missing_model_id: None,
            copy_meta: None,
        });
    }
    if let Some(copied_at) = lib.profile_copied_at()
        && let Some(expires_at) = copied_at
            .checked_add_signed(RECENT_FOR)
            .filter(|end| *end > at)
    {
        activity.items.push(ActivityItem {
            id: "profile-copy".into(),
            kind: ActivityKind::Other,
            label: "Opened a copy of this profile".into(),
            meeting: None,
            target: None,
            state: ActivityState::DoneRecently,
            confirmation: None,
            progress: ActivityProgress {
                fraction: None,
                words: "New recordings use this profile. Unfinished recordings and cleanup requests stay with the original profile.".into(),
            },
            started_at: copied_at,
            failure_attempt: None,
            needs_model: false,
            holds_only_copy: false,
            actions: Vec::new(),
            expires_at: Some(expires_at),
            related_meetings: Vec::new(),
            import_path: None,
            session_id: None,
            missing_model_id: None,
            copy_meta: None,
        });
    }
    sort(&mut activity.items);
    Ok(activity)
}

fn older_storage(lib: &Library, snapshot: &mut ActivitySnapshot) -> Result<()> {
    use crate::{config::Config, ledger::older};
    let Some(data) = lib.cleanup_data_dir() else {
        return Ok(());
    };
    let config = Config::load(data)?;
    let Some(notice) = older::discover_notice(lib, &config)? else {
        return Ok(());
    };
    snapshot.items.push(ActivityItem {
        id: older::ROW.into(),
        kind: ActivityKind::Other,
        label: "Older recordings".into(),
        meeting: None,
        target: None,
        state: ActivityState::DoneWithProblems,
        confirmation: None,
        progress: ActivityProgress {
            fraction: None,
            words: notice.words(),
        },
        started_at: Default::default(),
        failure_attempt: None,
        needs_model: false,
        holds_only_copy: false,
        actions: vec![ActivityAction::cli(
            ActivityVerb::Cancel,
            ["cleanup", "dismiss", older::ROW],
        )],
        expires_at: None,
        related_meetings: Vec::new(),
        import_path: None,
        session_id: None,
        missing_model_id: None,
        copy_meta: None,
    });
    snapshot.cleanup_details.insert(
        older::ROW.into(),
        CleanupDetails {
            text: String::new(),
            target_name: None,
            target: None,
            interruption_warning: None,
            folder: Some(lib.root().to_path_buf()),
        },
    );
    Ok(())
}

pub(crate) fn profile_activity_path(lib: &Library, kind: &str) -> Option<PathBuf> {
    let data = lib.cleanup_data_dir()?;
    let root = crate::fsutil::stable_path(lib.root());
    let key = crate::schema::sha256_hex(
        &[
            CleanupReceipt::profile_key(lib).as_bytes(),
            root.as_os_str().as_encoded_bytes(),
        ]
        .concat(),
    );
    Some(
        data.join(CleanupReceipt::DIR)
            .join(format!("{}{kind}-{key}.json", CleanupReceipt::FILE_PREFIX)),
    )
}

pub(crate) fn lock_activity_dir(path: &std::path::Path) -> Result<std::fs::File> {
    let dir = path.parent().expect("receipt directory");
    crate::fsutil::create_dir_durable(dir)?;
    if !std::fs::symlink_metadata(dir).is_ok_and(|meta| meta.is_dir()) {
        return Err(crate::Error::InvalidInput(
            "Invalid Activity receipt directory".into(),
        ));
    }
    let lock = dir.join("receipts.lock");
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock)
        .map_err(|error| crate::Error::io_at(&lock, error))?;
    file.lock()
        .map_err(|error| crate::Error::io_at(&lock, error))?;
    Ok(file)
}

fn recording_session_id(job: &Job) -> Option<&str> {
    job.input
        .get("session_id")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| match job.kind.as_str() {
            RECORD_FINAL_KIND if !job.key.is_empty() => Some(job.key.as_str()),
            RECORD_PROVISIONAL_KIND => job
                .key
                .split_once('@')
                .map(|(session, _)| session)
                .filter(|s| !s.is_empty()),
            _ => None,
        })
}

fn journal_issue_cause(info: &RecordingSessionState) -> Option<&'static str> {
    match info.issue_code.as_deref() {
        Some("journal_library_unknown") => Some(
            "This recording was made before BroScribe tracked its library, so BroScribe can't save it. Open the recording panel to discard it.",
        ),
        Some("journal_library_mismatch") => {
            Some("This recording belongs to another library. Open that library to recover it.")
        }
        Some(_) | None if info.issue_corrupt => Some(
            "The recording's capture files are damaged and couldn't be recovered automatically.",
        ),
        _ => None,
    }
}

fn job_failure_details(
    job: &Job,
    meeting_id: Option<&MeetingId>,
    session_id: Option<&str>,
    cause: &str,
    kept_file_name: Option<&str>,
    discard_name: Option<String>,
    frozen_journal_folder: Option<PathBuf>,
) -> JobFailureDetails {
    let mut lines = vec![
        format!("Job: {}", job.id),
        format!("Kind: {}", job.kind),
        format!("Attempts: {}", job.attempts),
        format!("Updated: {}", job.updated_at.to_rfc3339()),
    ];
    if let Some(id) = meeting_id {
        lines.push(format!("Meeting: {id}"));
    }
    if let Some(session) = session_id {
        lines.push(format!("Session: {session}"));
    }
    if let Some(name) = kept_file_name {
        lines.push(format!("Kept file: {name}"));
    }
    let cause = cause.trim();
    if !cause.is_empty() {
        lines.push(format!("Cause: {cause}"));
    }
    JobFailureDetails {
        text: lines.join("\n"),
        discard_name,
        frozen_journal_folder,
    }
}

fn queue_activity<'a>(
    lib: &'a Library,
    queue: &Queue,
    snapshot: QueueSnapshot,
    probe: &dyn ProcessProbe,
    at: DateTime<FixedOffset>,
    lookup: &mut Option<Option<TolerantMeetingLookup<'a>>>,
    mut recording_session: impl FnMut(&str) -> RecordingSessionLookup,
) -> ActivitySnapshot {
    let ranks = snapshot.ranks();
    let unreadable_job_ids: HashSet<String> = snapshot
        .invalid
        .iter()
        .map(|inv| inv.id.to_string())
        .collect();
    let mut local_snap = snapshot.clone().with_at(at);
    local_snap.jobs.retain(|job| lib.can_run_job(job));
    let local_pending = local_snap.pending_work(probe, &default_retry_delay);
    let mut local_runnable_ranks: HashMap<JobId, usize> =
        HashMap::with_capacity(local_pending.runnable.len());
    let mut local_provisional_ranks: HashMap<JobId, usize> = HashMap::new();
    let job_kinds_by_id: HashMap<&JobId, &str> = local_snap
        .jobs
        .iter()
        .map(|job| (&job.id, job.kind.as_str()))
        .collect();
    let mut provisional_seen = 0usize;
    for (rank, job_id) in local_pending.runnable.iter().enumerate() {
        local_runnable_ranks.insert(job_id.clone(), rank);
        if job_kinds_by_id.get(job_id).copied() == Some(RECORD_PROVISIONAL_KIND) {
            local_provisional_ranks.insert(job_id.clone(), provisional_seen);
            provisional_seen += 1;
        }
    }
    let stale_after = TimeDelta::from_std(queue.stale_after()).unwrap_or(TimeDelta::MAX);
    // Sessions that already have a non-revoked final recording job supersede
    // any failed mid-recording draft (`record-provisional`) jobs.
    let final_sessions: HashSet<String> = snapshot
        .jobs
        .iter()
        .filter(|job| job.kind == RECORD_FINAL_KIND && job.error.as_deref() != Some(REVOKED))
        .filter_map(recording_session_id)
        .map(str::to_owned)
        .collect();
    let mut next_lease_check = local_pending.next_due_at;
    let mut meetings = HashMap::new();
    let mut items = Vec::new();
    let mut generation_failures = HashMap::new();
    let mut job_details = HashMap::new();
    let mut cleanup_details = HashMap::new();
    let mut suppressed_failures = HashMap::new();
    let mut suppressed_import_paths: HashMap<PathBuf, DateTime<FixedOffset>> = HashMap::new();
    let mut session_meetings: HashMap<String, MeetingId> = HashMap::new();
    let mut session_meetings_from_final: HashSet<String> = HashSet::new();
    for job in snapshot.jobs {
        let local = lib.can_run_job(&job);
        let session_id = recording_session_id(&job).map(str::to_owned);
        let is_recording = matches!(
            job.kind.as_str(),
            RECORD_FINAL_KIND | RECORD_PROVISIONAL_KIND
        );
        let can_contribute_session_link =
            local && is_recording && job.error.as_deref() != Some(REVOKED) && session_id.is_some();
        let mut meeting_id = job.meeting_id();
        let mut sidecar_checked = false;
        if meeting_id.is_none() && can_contribute_session_link {
            sidecar_checked = true;
            meeting_id = queue.recorded_meeting_id(&job.id).ok().flatten();
        }
        if can_contribute_session_link
            && let (Some(session), Some(mid)) = (session_id.as_deref(), meeting_id.as_ref())
        {
            if job.kind == RECORD_FINAL_KIND {
                session_meetings.insert(session.to_owned(), mid.clone());
                session_meetings_from_final.insert(session.to_owned());
            } else if !session_meetings_from_final.contains(session) {
                session_meetings
                    .entry(session.to_owned())
                    .or_insert_with(|| mid.clone());
            }
        }
        let holder = queue.holder(&job, probe, at);
        let held = holder.running();
        let live_recording_recovery: Vec<_> = if job.kind == RECORD_FINAL_KIND {
            job.recording_recovery
                .iter()
                .filter(|item| crate::cleanup::present_or_unknown(&item.path))
                .cloned()
                .collect()
        } else {
            Vec::new()
        };
        let has_recording_recovery = !live_recording_recovery.is_empty();
        let state = match state(&job, held) {
            ActivityState::DoneRecently if has_recording_recovery => {
                ActivityState::DoneWithProblems
            }
            other => other,
        };
        if state == ActivityState::Failed && job.failure_dismissed() {
            suppressed_failures.insert(job.id.to_string(), job.failure_attempt());
            if is_import_kind(&job.kind)
                && let Some(path) = job.input["path"].as_str().map(PathBuf::from)
            {
                let started_at = job.started_at.unwrap_or(job.created_at);
                suppressed_import_paths
                    .entry(path)
                    .and_modify(|existing| *existing = (*existing).max(started_at))
                    .or_insert(started_at);
            }
            continue;
        }
        let recent_only = matches!(
            job.kind.as_str(),
            VECTORS_KIND | CONFIRM_KIND | RECORD_PROVISIONAL_KIND
        );
        let expires_at = matches!(state, ActivityState::Stopped | ActivityState::DoneRecently)
            .then(|| {
                if recent_only {
                    job.updated_at.checked_add_signed(RECENT_FOR)
                } else {
                    Some(done_today_expiry(job.updated_at))
                }
            })
            .flatten();
        if expires_at.is_some_and(|expires| expires <= at) {
            continue;
        }
        let holds_only_copy = state == ActivityState::Failed && queue.holds_only_copy(&job);
        if job.kind == RECORD_PROVISIONAL_KIND
            && state == ActivityState::Failed
            && !holds_only_copy
            && session_id
                .as_deref()
                .is_some_and(|session| final_sessions.contains(session))
        {
            suppressed_failures.insert(job.id.to_string(), job.failure_attempt());
            continue;
        }
        if let Some(check) = job
            .lease
            .as_ref()
            .and_then(|lease| holder.next_check(lease, stale_after))
        {
            next_lease_check = Some(next_lease_check.map_or(check, |next| check.min(next)));
        }
        if meeting_id.is_none() && is_recording && !sidecar_checked {
            meeting_id = queue.recorded_meeting_id(&job.id).ok().flatten();
        }
        let meeting = meeting_id.as_ref().and_then(|id| {
            meetings
                .entry(id.clone())
                .or_insert_with(|| {
                    lookup
                        .get_or_insert_with(|| lib.meeting_lookup_tolerant().ok())
                        .as_ref()
                        .and_then(|lookup| lookup.load_without_segments(id).ok())
                })
                .as_ref()
        });
        if job.kind == RECORD_PROVISIONAL_KIND
            && state == ActivityState::Failed
            && !holds_only_copy
            && meeting.is_some_and(|m| m.processing.status == ProcessingStatus::Done)
        {
            suppressed_failures.insert(job.id.to_string(), job.failure_attempt());
            continue;
        }
        let session_lookup = if job.kind == RECORD_FINAL_KIND && state == ActivityState::Failed {
            session_id
                .as_deref()
                .map(&mut recording_session)
                .unwrap_or(RecordingSessionLookup::Unavailable)
        } else {
            RecordingSessionLookup::Unavailable
        };
        let session_gone = matches!(session_lookup, RecordingSessionLookup::Gone);
        if job.kind == RECORD_FINAL_KIND
            && state == ActivityState::Failed
            && !holds_only_copy
            && session_gone
            && is_partial_upgrade_refusal(job.error.as_deref())
            && session_id.as_deref().is_some_and(|session| {
                meeting.is_some_and(|m| {
                    m.processing.status == ProcessingStatus::Done
                        && !m.processing.missing_audio_gaps.is_empty()
                        && m.processing.partial_rescue_token.is_none()
                        && crate::cleanup::recording_session(m) == Some(session)
                })
            })
        {
            suppressed_failures.insert(job.id.to_string(), job.failure_attempt());
            continue;
        }
        let session_info = match session_lookup {
            RecordingSessionLookup::Stopped(info) => Some(info),
            RecordingSessionLookup::Unavailable | RecordingSessionLookup::Gone => None,
        };
        let mut generated_title = meeting
            .filter(|m| m.title.is_none())
            .map(|_| GeneratedTitle::Meeting);
        let target = if meeting.is_none() {
            session_info
                .as_ref()
                .and_then(|info| info.title.as_deref())
                .map(str::trim)
                .filter(|title| !title.is_empty())
                .map(str::to_owned)
                .or_else(|| {
                    matches!(
                        job.kind.as_str(),
                        RECORD_FINAL_KIND | RECORD_PROVISIONAL_KIND
                    )
                    .then(|| {
                        session_id.as_deref().map(|session| {
                            let started = recording_start(session);
                            generated_title = Some(GeneratedTitle::Recording(started));
                            unnamed_recording(started)
                        })
                    })
                    .flatten()
                })
        } else {
            None
        };
        let mut actions = Vec::new();
        if local
            && matches!(state, ActivityState::Queued | ActivityState::Running)
            && matches!(
                job.kind.as_str(),
                ENRICH_KIND | TEMPLATE_KIND | TRANSLATE_KIND
            )
            && let Some(run) = job.generation_run.as_deref()
            && !meeting.is_some_and(|m| job.generation_published(m))
        {
            actions.push(ActivityAction::cli(
                ActivityVerb::Cancel,
                ["queue", "cancel", job.id.as_str(), "--run", run],
            ));
        }
        if !held
            && let Some(action) = retry(lib, &job, meeting, lookup, state, session_info.as_ref())
        {
            actions.push(action);
        }
        if let Some(meeting) = meeting {
            actions.push(ActivityAction::cli(
                ActivityVerb::Open,
                ["show", meeting.id.as_str()],
            ));
        }
        if local
            && !held
            && job.kind == RECORD_FINAL_KIND
            && state == ActivityState::Failed
            && !meeting.is_some_and(|m| m.processing.status == ProcessingStatus::Done)
            && session_info.as_ref().is_some_and(|info| info.discardable)
            && let Some(session) = session_id.as_deref()
        {
            actions.push(ActivityAction::cli(
                ActivityVerb::Discard,
                ["record", "discard", "--session", session],
            ));
        }
        let failure_attempt = job.failure_attempt();
        if local
            && !held
            && state == ActivityState::Failed
            && !holds_only_copy
            && let Some(attempt) = failure_attempt.as_deref()
        {
            actions.push(ActivityAction::cli(
                ActivityVerb::Dismiss,
                ["queue", "dismiss", job.id.as_str(), "--attempt", attempt],
            ));
        }
        let learning = (job.kind == REIDENTIFY_KIND)
            .then(|| ReidentifyInput::of(&job))
            .flatten()
            .and_then(|input| input.report);
        let recheck = learning.as_ref().map(|report| Box::new(report.counts()));
        let fraction = match state {
            ActivityState::Running => job.progress.filter(|f| (0.0..=1.0).contains(f)),
            ActivityState::DoneRecently => Some(1.0),
            _ => None,
        };
        let final_save = (job.kind == RECORD_FINAL_KIND)
            .then(|| final_save_recovery(job.error.as_deref()))
            .flatten();
        let mut missing_capture = false;
        let words = match state {
            ActivityState::Running => fraction.map_or_else(
                || "In progress".to_owned(),
                |f| format!("{:.0}% complete", f * 100.0),
            ),
            ActivityState::Queued if holder == Holder::Stalled => {
                "Waiting for the previous worker to release the job".into()
            }
            ActivityState::Queued if job.state == JobState::Failed => "Waiting to retry".to_owned(),
            ActivityState::Queued => match ranks.get(&job.id).copied() {
                Some(1) => "Queued · 1 job ahead".into(),
                Some(n) if n > 1 => format!("Queued · {n} jobs ahead"),
                _ => "Queued".into(),
            },
            ActivityState::Failed => {
                if final_save.is_some() {
                    FAILED_PLACEHOLDER.into()
                } else if holds_only_copy {
                    "BroScribe kept the moved file in the library folder so nothing was lost. Move it out of the library folder before dismissing this item.".into()
                } else if let Some(issue) = session_info.as_ref().and_then(journal_issue_cause) {
                    issue.to_owned()
                } else {
                    let base = failed_job_cause(&job.kind, job.error.as_deref());
                    missing_capture = local && job.kind == RECORD_FINAL_KIND && session_gone;
                    match (base, missing_capture) {
                        (Some(cause), true) => format!(
                            "{cause} The original recording capture is no longer available to retry."
                        ),
                        (None, true) => {
                            "The original recording capture is no longer available to retry.".into()
                        }
                        (Some(cause), false) => cause.to_owned(),
                        (None, false) => FAILED_PLACEHOLDER.into(),
                    }
                }
            }
            ActivityState::DoneWithProblems => {
                if has_recording_recovery {
                    "Saved with recovery files left in place. See Copy details.".into()
                } else {
                    "Finished with problems".into()
                }
            }
            ActivityState::Stopped => "Stopped".into(),
            ActivityState::DoneRecently => "Done".into(),
        };
        let words = match &learning {
            Some(report) => {
                let mut lines = report.result_lines(None, state != ActivityState::DoneRecently);
                match report.deferred {
                    0 => {}
                    1 => lines.push("1 meeting waits until its other jobs finish.".into()),
                    count => lines.push(format!(
                        "{count} meetings wait until their other jobs finish."
                    )),
                }
                if lines.is_empty() {
                    words
                } else {
                    let prefix = if words.ends_with(['.', '!', '?']) {
                        words
                    } else {
                        format!("{words}.")
                    };
                    format!("{prefix} {}", lines.join(" "))
                }
            }
            None => words,
        };
        let profile_explanation =
            (!local).then_some("This job belongs to another or unconfirmed BroScribe profile.");
        let words = if local && let Some((prefix, cause)) = final_save {
            format!("{words}. {prefix} {cause}")
        } else if let Some(explanation) = profile_explanation {
            let prefix = if words.ends_with(['.', '!', '?']) {
                words
            } else {
                format!("{words}.")
            };
            format!("{prefix} {explanation}")
        } else {
            words
        };
        let words = if state == ActivityState::Failed && has_recording_recovery {
            let suffix =
                "Previous encoded audio or original files stayed in place. See Copy details.";
            if words.contains("Copy details") {
                words
            } else if words.ends_with(['.', '!', '?']) {
                format!("{words} {suffix}")
            } else {
                format!("{words}. {suffix}")
            }
        } else {
            words
        };
        if state == ActivityState::Failed
            && matches!(
                job.kind.as_str(),
                ENRICH_KIND | TEMPLATE_KIND | TRANSLATE_KIND
            )
            && let Some(error) = &job.error
        {
            generation_failures.insert(job.id.to_string(), error.clone());
        }
        let needs_model = state == ActivityState::Failed && error_needs_model(job.error.as_deref());
        let missing_model_id = if needs_model {
            job.error
                .as_deref()
                .and_then(model_missing_id)
                .map(str::to_owned)
        } else {
            None
        };
        let cause = (state == ActivityState::Failed)
            .then(|| {
                if let Some((_, recovery)) = final_save {
                    recovery.to_owned()
                } else if let Some(issue) = session_info.as_ref().and_then(journal_issue_cause) {
                    issue.to_owned()
                } else {
                    failed_job_cause(&job.kind, job.error.as_deref())
                        .map(str::to_owned)
                        .unwrap_or_default()
                }
            })
            .filter(|c| !c.is_empty());
        let local_runnable_rank = local_runnable_ranks.get(&job.id).copied();
        let local_provisional_rank = local_provisional_ranks.get(&job.id).copied();
        if state == ActivityState::Failed {
            let discard_name = meeting
                .and_then(|m| m.title.clone())
                .or_else(|| target.clone());
            let frozen = session_info
                .as_ref()
                .and_then(|info| info.frozen_journal_folder.clone());
            let kept_file_name = holds_only_copy
                .then(|| match queue.only_copy_of(&job).ok().flatten() {
                    Some(crate::queue::OnlyCopy::File(path)) => path
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned()),
                    Some(crate::queue::OnlyCopy::Journal(_)) | None => job
                        .keeps
                        .as_deref()
                        .and_then(std::path::Path::file_name)
                        .map(|name| name.to_string_lossy().into_owned()),
                })
                .flatten();
            job_details.insert(
                job.id.to_string(),
                job_failure_details(
                    &job,
                    meeting_id.as_ref(),
                    session_id.as_deref(),
                    &words,
                    kept_file_name.as_deref(),
                    discard_name,
                    frozen,
                ),
            );
        }
        if has_recording_recovery {
            cleanup_details.insert(
                job.id.to_string(),
                CleanupDetails {
                    text: crate::cleanup::LeftItem::details(&live_recording_recovery),
                    target_name: meeting
                        .and_then(|m| m.title.clone())
                        .or_else(|| target.clone()),
                    target: None,
                    interruption_warning: None,
                    folder: None,
                },
            );
        }
        let import_path = is_import_kind(&job.kind)
            .then(|| job.input["path"].as_str().map(PathBuf::from))
            .flatten();
        let mut label = kind_label(&job.kind, &job.input);
        if let Some(name) = import_path.as_deref().and_then(std::path::Path::file_name) {
            label = format!("Importing {}", name.to_string_lossy());
        }
        let kind = ActivityKind::for_job(&job.kind);
        let label = match state {
            ActivityState::DoneRecently => kind.completed_label(&label),
            ActivityState::Failed if final_save.is_some() => FINAL_SAVE_FAILED.into(),
            ActivityState::Failed => kind.failed_label_for_job(&job.kind, &label),
            _ => label,
        };
        items.push(ActivityItem {
            id: job.id.to_string(),
            kind,
            label,
            meeting: meeting.map(|m| ActivityMeeting {
                id: m.id.clone(),
                title: m.title.clone().unwrap_or_else(|| "Untitled meeting".into()),
            }),
            target,
            state,
            confirmation: None,
            progress: ActivityProgress { fraction, words },
            started_at: job.started_at.unwrap_or(if job.state == JobState::Queued {
                job.updated_at
            } else {
                job.created_at
            }),
            failure_attempt,
            needs_model,
            holds_only_copy,
            actions,
            expires_at,
            related_meetings: learning.map_or_else(Vec::new, |r| {
                r.meetings.into_iter().map(|m| m.meeting_id).collect()
            }),
            import_path,
            session_id: (job.kind == RECORD_FINAL_KIND)
                .then_some(session_id)
                .flatten(),
            missing_model_id,
            copy_meta: Some(ActivityCopyMeta {
                template_name: if kind == ActivityKind::Template {
                    job.input["template_name"]
                        .as_str()
                        .filter(|name| !name.trim().is_empty())
                        .map(str::to_owned)
                } else {
                    None
                },
                template_run: if kind == ActivityKind::Template {
                    job.generation_run
                } else {
                    None
                },
                job_kind: Some(job.kind),
                generated_title,
                recheck,
                cause,
                final_save: if local { final_save } else { None },
                missing_capture,
                import_failure_run: None,
                profile_explanation,
                updated_at: Some(job.updated_at),
                local_runnable_rank,
                local_provisional_rank,
                recording_remains: false,
                daemon_managed_non_dismissible: false,
            }),
        });
    }
    ActivitySnapshot {
        items,
        next_lease_check,
        generation_failures,
        job_details,
        cleanup_details,
        suppressed_failures,
        suppressed_import_paths,
        queue_unreadable: false,
        unreadable_job_ids,
        session_meetings,
    }
}

/// One row per pending removal ([`crate::cleanup::PENDING_FILE`]):
/// what is waiting or needs attention, the meeting or person, the reasons
/// in plain words and Try again (`cleanup retry <target>`). The row goes
/// when the operation finishes or the pending entry is dismissed. Its
/// actions carry the entry receipt. Copy details shows the items and paths.
fn pending_removals<'a>(
    lib: &'a Library,
    probe: &dyn ProcessProbe,
    lookup: &mut Option<Option<TolerantMeetingLookup<'a>>>,
    items: &mut Vec<ActivityItem>,
    details: &mut HashMap<String, CleanupDetails>,
) {
    let entries = match crate::cleanup::pending_entries(lib.root()) {
        Ok(entries) => entries,
        Err(e) => {
            tracing::warn!(code = e.code(), "the pending removals could not be read");
            let file = crate::cleanup::PENDING_FILE;
            let (problem, advice) = if e.code() == "schema" {
                (
                    "The pending removal list is damaged",
                    "Restore a readable backup or move the damaged file aside, then choose Try again. If you move it aside, BroScribe loses track of the requests it contains.",
                )
            } else {
                (
                    "Couldn't read the pending removal list",
                    "Restore access to the pending removal list, then choose Try again.",
                )
            };
            details.insert(
                UNREADABLE_CLEANUP_LIST_ROW.into(),
                CleanupDetails {
                    text: format!("{problem}\n{}\n{advice}", lib.root().join(file).display()),
                    target_name: None,
                    target: None,
                    interruption_warning: None,
                    folder: None,
                },
            );
            items.push(ActivityItem {
                id: UNREADABLE_CLEANUP_LIST_ROW.into(),
                kind: ActivityKind::Other,
                label: problem.into(),
                meeting: None,
                target: None,
                state: ActivityState::Failed,
                confirmation: None,
                progress: ActivityProgress {
                    fraction: None,
                    words: format!("BroScribe can’t read pending removal requests. {advice} The file is named {file}."),
                },
                started_at: Default::default(),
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
            });
            return;
        }
    };
    for request in entries {
        let mut entry = request.clone().for_profile(lib);
        crate::lifecycle::check_legacy_holders(probe, &mut entry);
        let id = format!("cleanup-{}", entry.target.key());
        let session_id = match &entry.target {
            crate::cleanup::Target::Session(session) => Some(session.clone()),
            _ => None,
        };
        let owns = entry.check_profile(lib).is_ok();
        let saved = entry
            .target
            .meeting()
            .filter(|_| entry.title.is_none())
            .and_then(|id| {
                lookup
                    .get_or_insert_with(|| lib.meeting_lookup_tolerant().ok())
                    .as_ref()
                    .and_then(|meetings| meetings.load_without_segments(id).ok())
            });
        let meeting_loaded = saved.is_some();
        let mut generated_title = None;
        let meeting = entry.target.meeting().map(|meeting_id| {
            let title = entry.title.clone().or_else(|| saved.and_then(|m| m.title));
            if title.as_deref().is_none_or(|t| t.trim().is_empty()) {
                generated_title = Some(GeneratedTitle::Meeting);
            }
            ActivityMeeting {
                id: meeting_id.clone(),
                title: title.unwrap_or_else(|| "Untitled meeting".into()),
            }
        });
        let saved_name = entry.title.clone().filter(|title| !title.trim().is_empty());
        let target_name = match &entry.target {
            crate::cleanup::Target::Person(id)
            | crate::cleanup::Target::Voice(id)
            | crate::cleanup::Target::Readings(id) => Some(
                saved_name
                    .or_else(|| lib.load_person(id).ok().map(|person| person.name))
                    .unwrap_or_else(|| id.to_string()),
            ),
            crate::cleanup::Target::Session(id) => Some(saved_name.unwrap_or_else(|| {
                let started = recording_start(id);
                generated_title = Some(GeneratedTitle::Recording(started));
                unnamed_recording(started)
            })),
            _ => None,
        };
        let wait = entry.wait_message();
        let owns_confirmation = owns && entry.needs_confirmation();
        let discard_confirmation = owns && entry.needs_discard_confirmation();
        let confirmation = if discard_confirmation {
            Some(ActivityConfirmation::Discard)
        } else if owns_confirmation {
            Some(ActivityConfirmation::RecordingDeletion)
        } else {
            None
        };
        let words = if owns_confirmation {
            entry.advice.clone()
        } else if owns {
            entry.message()
        } else {
            entry.other_profile_message()
        };
        let mut actions = Vec::new();
        if owns {
            if !entry.is_legacy_capture() {
                actions.push(ActivityAction {
                    verb: ActivityVerb::Retry,
                    command: Some(request.retry_args()),
                });
            }
            if entry.can_dismiss()
                && (entry.preview_only
                    || entry.is_meeting_preview()
                    || entry.ledger_repair_meeting_in(lib.root()).is_none())
            {
                actions.push(ActivityAction::cli(
                    ActivityVerb::Cancel,
                    [
                        "cleanup",
                        "dismiss",
                        &entry.target.key(),
                        "--expect-entry",
                        &request.retry_token(),
                    ],
                ));
            }
        }
        if entry.can_dismiss_foreign(lib) {
            actions.push(ActivityAction {
                verb: ActivityVerb::Cancel,
                command: Some(request.dismiss_args()),
            });
        }
        let words = match &target_name {
            Some(name) => format!("{name}: {words}"),
            None => words,
        };
        if let Some(meeting) = &meeting
            && (meeting_loaded
                || lookup
                    .get_or_insert_with(|| lib.meeting_lookup_tolerant().ok())
                    .as_ref()
                    .is_some_and(|meetings| meetings.dir(&meeting.id).is_ok()))
        {
            actions.push(ActivityAction::cli(
                ActivityVerb::Open,
                ["show", meeting.id.as_str()],
            ));
        }
        let folder = if owns {
            entry
                .existing_legacy_capture_folder()
                .map(std::path::Path::to_path_buf)
                .or_else(|| {
                    let meeting_id = entry.ledger_repair_meeting_in(lib.root())?;
                    lookup
                        .get_or_insert_with(|| lib.meeting_lookup_tolerant().ok())
                        .as_ref()
                        .and_then(|meetings| meetings.dir(meeting_id).ok())
                })
        } else {
            None
        };
        details.insert(
            id.clone(),
            CleanupDetails {
                text: entry.details_for_profile(lib),
                target_name,
                target: Some(entry.target.clone()),
                interruption_warning: entry.interruption_warning(),
                folder,
            },
        );
        items.push(ActivityItem {
            id,
            kind: ActivityKind::Other,
            label: if discard_confirmation {
                DISCARD_NEEDS_CONFIRMATION
            } else if wait.is_some() {
                entry.target.waiting_heading()
            } else {
                entry.heading()
            }
            .into(),
            meeting,
            target: None,
            state: if wait.is_some() || confirmation.is_some() {
                ActivityState::Queued
            } else {
                ActivityState::Failed
            },
            confirmation,
            progress: ActivityProgress {
                fraction: None,
                words,
            },
            started_at: entry.at,
            failure_attempt: Some(request.retry_token()),
            needs_model: false,
            holds_only_copy: false,
            actions,
            expires_at: None,
            related_meetings: Vec::new(),
            import_path: None,
            session_id,
            missing_model_id: None,
            copy_meta: generated_title.map(|title| ActivityCopyMeta {
                generated_title: Some(title),
                ..Default::default()
            }),
        });
    }
}

fn recording_start(session: &str) -> Option<chrono::NaiveDateTime> {
    // The daemon includes the recording's local start time in its session ID.
    session
        .strip_prefix("s-")
        .and_then(|id| id.rsplit_once('-'))
        .and_then(|(started, _)| {
            chrono::NaiveDateTime::parse_from_str(started, "%Y%m%d-%H%M%S").ok()
        })
}

fn unnamed_recording(started: Option<chrono::NaiveDateTime>) -> String {
    started.map_or_else(
        || "Untitled recording".into(),
        |started| format!("Recording from {}", started.format("%b %-d, %Y at %H:%M")),
    )
}

#[cfg(test)]
struct Probe(bool);

#[cfg(test)]
impl ProcessProbe for Probe {
    fn is_alive(&self, pid: u32) -> bool {
        self.0 && pid == self.current_pid()
    }

    fn current_pid(&self) -> u32 {
        92
    }
}

#[cfg(test)]
mod tests {
    use crate::cleanup::{self, Doubt, PendingEntry, PendingItem, Target};
    use crate::queue::{IMPORT_KIND, IMPORT_OTHER_AUDIO_KIND};
    use serde_json::json;

    use super::*;
    use crate::schema::{Source, now};

    fn pending_entry(lib: &Library, target: Target) -> PendingEntry {
        PendingEntry {
            target,
            title: None,
            items: vec![PendingItem {
                path: lib.root().join("synthetic"),
                reason: Doubt::Unreadable,
            }],
            advice: cleanup::ADVICE.into(),
            at: now(),
            profile: None,
            origin_profile: None,
            dismissed_at: None,
            identity: Default::default(),
            capture_files: None,
            delete_now: false,
            untouched: false,
            preview_only: false,
        }
    }

    #[test]
    fn r31_foreign_discard_names_and_interruption_are_visible() {
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path()).unwrap();
        let origin = lib.clone().with_cleanup_profile(&dir.path().join("other"));
        let session = "s-20260101-100500-abcd";
        let mut entry = pending_entry(&lib, Target::Session(session.into()));
        for (untouched, title) in [(true, Some("Synthetic recording")), (false, None)] {
            entry.untouched = untouched;
            entry.title = title.map(str::to_owned);
            origin.write(|tx| cleanup::put_pending(tx, &entry)).unwrap();
            let snap = snapshot(&lib, &Probe(false), now()).unwrap();
            let row = &snap.items[0];
            let details = &snap.cleanup_details[&row.id];
            let name = details.target_name.as_deref().unwrap();
            assert!(
                name.starts_with(title.unwrap_or("Recording from ")),
                "{name}"
            );
            assert!(!row.progress.words.contains(session));
            for words in [&row.progress.words, &details.text] {
                assert!(words.contains(cleanup::OTHER_PROFILE), "{words}");
                assert!(
                    words.contains("You can only dismiss this request here."),
                    "{words}"
                );
                assert!(!words.contains("Try again"), "{words}");
                assert_eq!(
                    words.contains("Some items may already have been removed."),
                    !untouched,
                    "{words}"
                );
            }
        }
    }

    #[test]
    fn r43_retained_capture_explains_how_to_save_it() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("profile");
        let lib = Library::open(dir.path())
            .unwrap()
            .with_cleanup_profile(&profile);
        let session = "s-20260101-100500-abcd";
        crate::lifecycle::write_discard_intent(&crate::lifecycle::journal_root(&profile), session)
            .unwrap();
        let mut entry = pending_entry(&lib, Target::Session(session.into()));
        entry.title = Some("Synthetic recording".into());
        entry.items[0].reason = Doubt::RetainedCapture;
        entry.advice = "Restore the original capture records and choose Try again, or choose Keep recording to allow it to be saved.".into();
        entry.untouched = true;
        lib.write(|tx| cleanup::put_pending(tx, &entry)).unwrap();
        let snap = snapshot(&lib, &Probe(false), now()).unwrap();
        let row = &snap.items[0];
        assert_eq!(
            row.progress.words,
            "Synthetic recording: BroScribe left this recording in place because it couldn’t verify the recording matched the discard request. Choose Keep recording to save it as a meeting."
        );
        assert!(row.actions.iter().any(ActivityAction::keeps_discard));
    }

    #[test]
    fn r43_unreadable_cleanup_list_leads_with_the_unavailable_operation() {
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path()).unwrap();
        let queue = Queue::open(lib.root()).unwrap();
        let job = lib
            .write(|tx| queue.enqueue(tx, IMPORT_KIND, "synthetic", json!({})))
            .unwrap();
        let mut entry = pending_entry(
            &lib,
            Target::Person(crate::PersonId::parse("p-000001").unwrap()),
        );
        entry.title = Some("Ana Lindqvist".into());
        lib.write(|tx| cleanup::put_pending(tx, &entry)).unwrap();
        let read = || snapshot(&lib, &Probe(false), now()).unwrap();
        let path = lib.root().join(cleanup::PENDING_FILE);
        let valid = std::fs::read(&path).unwrap();
        let healthy = read();
        assert_eq!(healthy.items.len(), 2);

        std::fs::write(&path, "damaged list").unwrap();
        let broken = read();
        assert_eq!(broken.items.len(), 2);
        assert!(broken.items.iter().any(|item| item.id == job.as_str()));
        let row = broken
            .items
            .iter()
            .find(|item| item.id != job.as_str())
            .unwrap();
        assert_eq!(row.label, "The pending removal list is damaged");
        assert!(
            row.progress
                .words
                .starts_with("BroScribe can’t read pending removal requests.")
        );
        assert!(row.progress.words.contains(cleanup::PENDING_FILE));
        assert!(row.progress.words.contains("Restore a readable backup"));
        assert!(row.progress.words.contains("requests it contains"));
        assert!(
            row.actions
                .iter()
                .any(|action| action.verb == ActivityVerb::Retry)
        );
        assert!(
            broken.cleanup_details[&row.id]
                .text
                .contains(path.to_str().unwrap())
        );

        std::fs::write(&path, valid).unwrap();
        assert_eq!(read().items, healthy.items);

        let queue_dir = lib.root().join(crate::paths::QUEUE_DIR);
        let backed_up_queue = lib.root().join("queue-backup");
        std::fs::rename(&queue_dir, &backed_up_queue).unwrap();
        std::fs::write(&queue_dir, b"not a directory").unwrap();
        let broken = read();
        assert_eq!(broken.items.len(), 2);
        assert!(
            broken
                .items
                .iter()
                .any(|item| item.label == "Couldn't read the job queue")
        );
        let removal = "cleanup-person:p-000001";
        assert_eq!(
            broken.cleanup_details[removal].text,
            healthy.cleanup_details[removal].text
        );
        std::fs::remove_file(queue_dir).unwrap();
        std::fs::rename(backed_up_queue, lib.root().join(crate::paths::QUEUE_DIR)).unwrap();
        assert_eq!(read().items, healthy.items);
    }

    #[test]
    fn a_stalled_job_waits_for_the_previous_worker_through_the_grace_period() {
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path()).unwrap();
        let queue = Queue::open(lib.root()).unwrap();
        let probe = Probe(true);
        let id = lib
            .write(|tx| queue.enqueue(tx, IMPORT_KIND, "synthetic", json!({})))
            .unwrap();
        let lease = queue.claim(&lib, &id, &probe).unwrap().unwrap();
        let renewed = lease.claimed_job().lease.as_ref().unwrap().renewed_at;
        let grace_end = renewed + TimeDelta::minutes(10);
        let during_grace = snapshot(&lib, &probe, renewed + TimeDelta::seconds(30)).unwrap();
        assert_eq!(during_grace.items[0].state, ActivityState::Queued);
        assert_eq!(
            during_grace.items[0].progress.words,
            "Waiting for the previous worker to release the job"
        );
        assert_eq!(
            during_grace.next_lease_check,
            Some(grace_end + TimeDelta::nanoseconds(1))
        );
        let past_grace = snapshot(&lib, &probe, grace_end + TimeDelta::seconds(1)).unwrap();
        assert_eq!(past_grace.items[0].progress.words, "Queued");
    }

    #[test]
    fn final_recording_retry_requires_authority_for_the_failed_session() {
        let temp = tempfile::tempdir().unwrap();
        let lib = Library::open(temp.path()).unwrap();
        let queue = Queue::open(lib.root()).unwrap();
        let probe = Probe(true);
        let id = lib
            .write(|tx| {
                let id = queue.enqueue(
                    tx,
                    RECORD_FINAL_KIND,
                    "s-synthetic",
                    json!({"session_id": "s-synthetic"}),
                )?;
                queue.keep_file(
                    tx,
                    &id,
                    queue.job_dir(&id).join("synthetic"),
                    "failed".into(),
                    &probe,
                )?;
                Ok(id)
            })
            .unwrap();
        let attempt = queue.get(&id).unwrap().failure_attempt().unwrap();
        let dismiss = ActivityAction::cli(
            ActivityVerb::Dismiss,
            ["queue", "dismiss", id.as_str(), "--attempt", &attempt],
        );
        let items = snapshot(&lib, &probe, now()).unwrap().items;
        assert_eq!(items[0].id, id.as_str());
        assert_eq!(items[0].state, ActivityState::Failed);
        assert_eq!(items[0].actions, std::slice::from_ref(&dismiss));

        let retryable_in = |wanted: &'static str| {
            snapshot_with_recording_sessions(&lib, &probe, now(), |session| {
                if session == wanted {
                    RecordingSessionLookup::Stopped(RecordingSessionState {
                        retryable: true,
                        ..RecordingSessionState::default()
                    })
                } else {
                    RecordingSessionLookup::Unavailable
                }
            })
            .unwrap()
            .items
        };
        let items = retryable_in("s-other");
        assert_eq!(items[0].actions, std::slice::from_ref(&dismiss));

        let items = retryable_in("s-synthetic");
        assert_eq!(
            items[0].actions,
            [
                ActivityAction::cli(
                    ActivityVerb::Retry,
                    ["record", "retry", "--session", "s-synthetic"]
                ),
                dismiss,
            ]
        );
    }

    #[test]
    fn superseded_provisional_failure_is_hidden_and_standalone_draft_names_cause_and_target() {
        let temp = tempfile::tempdir().unwrap();
        let lib = Library::open(temp.path()).unwrap();
        let queue = Queue::open(lib.root()).unwrap();
        let probe = Probe(true);
        let session = "s-20260110-100000-cafe";
        let draft = lib
            .write(|tx| {
                queue.enqueue(
                    tx,
                    RECORD_PROVISIONAL_KIND,
                    &format!("{session}@mic10.system10"),
                    json!({"session_id": session}),
                )
            })
            .unwrap();
        let lease = queue.claim(&lib, &draft, &probe).unwrap().unwrap();
        lease
            .fail_terminal(&lib, "worker exited without completing the job")
            .unwrap();
        lease.release(&lib).unwrap();

        // While no final job exists, the failed draft surfaces with its target
        // timestamp, plain cause, diagnostic details and durable Dismiss action.
        let snap = snapshot(&lib, &probe, now()).unwrap();
        assert_eq!(snap.items.len(), 1);
        let row = &snap.items[0];
        assert_eq!(row.id, draft.as_str());
        assert_eq!(row.label, "Draft transcript failed");
        assert_eq!(
            row.target.as_deref(),
            Some("Recording from Jan 10, 2026 at 10:00")
        );
        assert_eq!(
            row.progress.words,
            "The background worker stopped unexpectedly."
        );
        assert!(row.actions.iter().any(|a| a.verb == ActivityVerb::Dismiss));
        let details = &snap.job_details[&row.id];
        assert!(details.text.contains(draft.as_str()));
        assert!(
            details
                .text
                .contains("Cause: The background worker stopped unexpectedly.")
        );

        // Once the final recording job exists for the same session (and succeeds),
        // the superseded failed draft no longer appears in Activity and is
        // recorded in suppressed_failures so live events don't resurrect it.
        let final_id = lib
            .write(|tx| {
                queue.enqueue(
                    tx,
                    RECORD_FINAL_KIND,
                    session,
                    json!({"session_id": session}),
                )
            })
            .unwrap();
        let final_lease = queue.claim(&lib, &final_id, &probe).unwrap().unwrap();
        final_lease
            .commit(&lib, JobState::Done, |_, _| Ok(()))
            .unwrap();
        final_lease.release(&lib).unwrap();

        let after = snapshot(&lib, &probe, done_today_expiry(now())).unwrap();
        assert!(
            after.items.is_empty(),
            "superseded failed provisional must not linger: {:?}",
            after.items
        );
        assert!(after.suppressed_failures.contains_key(draft.as_str()));
    }

    #[test]
    fn durable_dismiss_hides_failed_job_until_restarted_and_protects_only_copy() {
        let temp = tempfile::tempdir().unwrap();
        let lib = Library::open(temp.path()).unwrap();
        let queue = Queue::open(lib.root()).unwrap();
        let probe = Probe(true);
        let session = "s-20260101-093000-abcd";
        let job = lib
            .write(|tx| {
                queue.enqueue(
                    tx,
                    RECORD_FINAL_KIND,
                    session,
                    json!({"session_id": session}),
                )
            })
            .unwrap();
        let lease = queue.claim(&lib, &job, &probe).unwrap().unwrap();
        lease
            .fail_terminal(&lib, "model missing: parakeet-tdt")
            .unwrap();
        lease.release(&lib).unwrap();

        // When the matching agent reports the session gone, Activity explains
        // that capture is no longer available and flags needs_model.
        let snap =
            snapshot_with_recording_sessions(&lib, &probe, now(), |_| RecordingSessionLookup::Gone)
                .unwrap();
        assert_eq!(snap.items.len(), 1);
        assert!(snap.items[0].needs_model);
        assert_eq!(
            snap.items[0].target.as_deref(),
            Some("Recording from Jan 1, 2026 at 09:30")
        );
        assert_eq!(
            snap.items[0].progress.words,
            "A speech model it needs isn't installed. The original recording capture is no longer available to retry."
        );
        let attempt = snap.items[0].failure_attempt.clone().unwrap();

        // Stale attempt token is refused.
        let stale = lib.write(|tx| queue.dismiss_failed(tx, &job, Some("queue:stale"), &probe));
        assert_eq!(stale.unwrap_err().code(), "job_changed");

        // Exact attempt token durably hides the job from subsequent snapshots.
        let outcome = lib
            .write(|tx| queue.dismiss_failed(tx, &job, Some(&attempt), &probe))
            .unwrap();
        assert!(outcome.dismissed && outcome.changed);
        let dismissed_snap = snapshot(&lib, &probe, now()).unwrap();
        assert!(dismissed_snap.items.is_empty());
        assert_eq!(
            dismissed_snap.suppressed_failures.get(job.as_str()),
            Some(&Some(attempt.clone()))
        );

        // Second dismiss with the same attempt is idempotent.
        let again = lib
            .write(|tx| queue.dismiss_failed(tx, &job, Some(&attempt), &probe))
            .unwrap();
        assert!(again.dismissed && !again.changed);

        // Restarting the job clears the dismissal so a new failure surfaces again,
        // and Copy details stays path-free even when job.error carries a path.
        lib.write(|tx| {
            queue.restart_finished(
                tx,
                RECORD_FINAL_KIND,
                session,
                json!({"session_id": session}),
            )
        })
        .unwrap();
        let lease2 = queue.claim(&lib, &job, &probe).unwrap().unwrap();
        lease2
            .fail_terminal(&lib, "schema error: /synthetic/private/chunk_0001.wav")
            .unwrap();
        lease2.release(&lib).unwrap();
        let resurfaced = snapshot(&lib, &probe, now()).unwrap();
        assert_eq!(resurfaced.items.len(), 1);
        assert_eq!(
            resurfaced.items[0].progress.words,
            "Its saved data couldn't be read."
        );
        let details = &resurfaced.job_details[job.as_str()];
        assert!(!details.text.contains("/synthetic/private"));
        assert!(
            details
                .text
                .contains("Cause: Its saved data couldn't be read.")
        );

        // A job holding the user's only copy of a moved file cannot be dismissed
        // and names the kept file (basename only) in Copy details.
        let moved = lib
            .write(|tx| queue.enqueue(tx, IMPORT_KIND, "only-copy", json!({"path": "a.wav"})))
            .unwrap();
        let kept = queue.job_dir(&moved).join("source.wav");
        std::fs::write(&kept, b"audio").unwrap();
        let move_lease = queue.claim(&lib, &moved, &probe).unwrap().unwrap();
        move_lease
            .fail_keeping(&lib, "decode error: bad audio", kept)
            .unwrap();
        move_lease.release(&lib).unwrap();
        let only_copy_snap = snapshot(&lib, &probe, now()).unwrap();
        let row = only_copy_snap
            .items
            .iter()
            .find(|i| i.id == moved.as_str())
            .unwrap();
        assert!(row.holds_only_copy);
        assert!(!row.actions.iter().any(|a| a.verb == ActivityVerb::Dismiss));
        assert!(
            row.progress
                .words
                .contains("Move it out of the library folder")
        );
        let kept_details = &only_copy_snap.job_details[moved.as_str()];
        assert!(kept_details.text.contains("Kept file: source.wav"));
        assert!(
            !kept_details
                .text
                .contains(&temp.path().display().to_string())
        );
        let refused = lib.write(|tx| queue.dismiss_failed(tx, &moved, None, &probe));
        assert_eq!(refused.unwrap_err().code(), "holds_only_copy");
    }

    #[test]
    fn failed_final_recording_with_stopped_session_exposes_title_retry_and_discard() {
        let temp = tempfile::tempdir().unwrap();
        let lib = Library::open(temp.path()).unwrap();
        let queue = Queue::open(lib.root()).unwrap();
        let probe = Probe(true);
        let session = "s-20260105-110000-beef";
        let job = lib
            .write(|tx| {
                queue.enqueue(
                    tx,
                    RECORD_FINAL_KIND,
                    session,
                    json!({"session_id": session}),
                )
            })
            .unwrap();
        let lease = queue.claim(&lib, &job, &probe).unwrap().unwrap();
        lease.fail_terminal(&lib, "worker crashed").unwrap();
        lease.release(&lib).unwrap();

        let snap = snapshot_with_recording_sessions(&lib, &probe, now(), |s| {
            if s == session {
                RecordingSessionLookup::Stopped(RecordingSessionState {
                    retryable: true,
                    discardable: true,
                    title: Some("Synthetic sprint review".into()),
                    issue_code: None,
                    issue_corrupt: false,
                    frozen_journal_folder: None,
                })
            } else {
                RecordingSessionLookup::Gone
            }
        })
        .unwrap();
        let row = &snap.items[0];
        assert_eq!(row.target.as_deref(), Some("Synthetic sprint review"));
        assert_eq!(
            row.progress.words,
            "The background worker stopped unexpectedly."
        );
        let verbs: Vec<_> = row.actions.iter().map(|a| a.verb).collect();
        assert_eq!(
            verbs,
            [
                ActivityVerb::Retry,
                ActivityVerb::Discard,
                ActivityVerb::Dismiss
            ]
        );
        let discard = row
            .actions
            .iter()
            .find(|a| a.verb == ActivityVerb::Discard)
            .unwrap();
        assert_eq!(
            discard.command.as_deref(),
            Some(
                &[
                    "record".to_owned(),
                    "discard".to_owned(),
                    "--session".to_owned(),
                    session.to_owned(),
                ][..]
            ),
            "published discard action must not pre-fill --yes"
        );

        // Once the meeting is already published (ProcessingStatus::Done),
        // Discard must not be offered even if the stopped lookup still reports discardable.
        let meeting_id = MeetingId::parse("m-123abc").unwrap();
        let mut published = Meeting::new(meeting_id.clone(), Source::Recording, now());
        published.title = Some("Synthetic sprint review".into());
        published.processing.status = ProcessingStatus::Done;
        lib.write(|tx| {
            tx.create_meeting_dir(&published)?;
            tx.save_meeting(&published)
        })
        .unwrap();
        std::fs::write(
            queue.job_dir(&job).join(RECORD_MEETING_ID_FILE),
            meeting_id.as_str(),
        )
        .unwrap();
        let snap_done = snapshot_with_recording_sessions(&lib, &probe, now(), |_| {
            RecordingSessionLookup::Stopped(RecordingSessionState {
                retryable: true,
                discardable: true,
                title: Some("Synthetic sprint review".into()),
                issue_code: None,
                issue_corrupt: false,
                frozen_journal_folder: None,
            })
        })
        .unwrap();
        let done_verbs: Vec<_> = snap_done.items[0].actions.iter().map(|a| a.verb).collect();
        assert!(!done_verbs.contains(&ActivityVerb::Discard));
        assert!(done_verbs.contains(&ActivityVerb::Open));

        // Wrapped worker model-loading errors still flag needs_model and map cleanly.
        assert!(error_needs_model(Some(
            "loading the models failed: model missing: parakeet-tdt"
        )));
        assert_eq!(
            failed_job_cause(
                IMPORT_KIND,
                Some("loading the models failed: model missing: /synthetic/private/model")
            ),
            Some("A speech model it needs isn't installed.")
        );
        for path in [
            "/synthetic/Private call.wav",
            r"C:\synthetic\Private call.wav",
        ] {
            let stored = crate::ops::recording_changed(std::path::Path::new(path)).to_string();
            assert_eq!(
                failed_job_cause(crate::queue::CONFIRM_KIND, Some(&stored)),
                Some(RECORDING_REPLACED)
            );
        }
    }

    #[test]
    fn activity_titles_follow_each_durable_job_through_running_done_and_failed() {
        let temp = tempfile::tempdir().unwrap();
        let lib = Library::open(temp.path()).unwrap();
        let queue = Queue::open(lib.root()).unwrap();
        let probe = Probe(true);
        for (kind, input, running, done, failed) in [
            (
                RECORD_FINAL_KIND,
                json!({}),
                "Transcribing a recording",
                "Transcription complete",
                "Transcription failed",
            ),
            (
                RECORD_PROVISIONAL_KIND,
                json!({}),
                "Making a draft transcript",
                "Transcription complete",
                "Draft transcript failed",
            ),
            (
                REPROCESS_KIND,
                json!({}),
                "Transcribing again",
                "Transcription complete",
                "Transcription failed",
            ),
            (
                IMPORT_KIND,
                json!({"path": "fixtures/synthetic.wav"}),
                "Importing synthetic.wav",
                "Import complete · synthetic.wav",
                "Import failed · synthetic.wav",
            ),
            (
                IMPORT_OTHER_AUDIO_KIND,
                json!({"path": "fixtures/story.wav"}),
                "Importing story.wav",
                "Import complete · story.wav",
                "Import failed · story.wav",
            ),
            (
                MANIFEST_KIND,
                json!({}),
                "Importing meetings",
                "Meeting import complete",
                "Import failed",
            ),
            (
                ENRICH_KIND,
                json!({}),
                "Generating summary",
                "Summary generated",
                "Summary failed",
            ),
            (
                TEMPLATE_KIND,
                json!({"template_name": "Telescope plan"}),
                "Running Telescope plan",
                "Template complete · Telescope plan",
                "Template failed · Telescope plan",
            ),
            (
                REIDENTIFY_KIND,
                json!({}),
                "Checking other speakers",
                "Speaker recheck complete",
                "Speaker recheck failed",
            ),
            (
                PLAYBACK_KIND,
                json!({}),
                "Preparing playback",
                "Playback ready",
                "Playback preparation failed",
            ),
            (
                CONFIRM_KIND,
                json!({}),
                "Learning a voice",
                "Voice learning complete",
                "Voice learning failed",
            ),
            (
                VECTORS_KIND,
                json!({}),
                "Refreshing search",
                "Search refreshed",
                "Search refresh failed",
            ),
            (
                "unknown",
                json!({}),
                "Background job",
                "Background job complete",
                "Background job failed",
            ),
        ] {
            let assert_title = |id: &crate::queue::JobId, state, title| {
                let snapshot = snapshot(&lib, &probe, now()).unwrap();
                let row = snapshot
                    .items
                    .iter()
                    .find(|row| row.id == id.as_str())
                    .unwrap();
                assert_eq!((row.state, row.label.as_str()), (state, title), "{kind}");
            };
            for (key, state, title) in [
                ("done", ActivityState::DoneRecently, done),
                ("failed", ActivityState::Failed, failed),
            ] {
                let id = lib
                    .write(|tx| {
                        if kind == VECTORS_KIND {
                            let id = if key == "done" {
                                "m-000001"
                            } else {
                                "m-000002"
                            };
                            let meeting =
                                Meeting::new(MeetingId::parse(id)?, Source::Import, now());
                            tx.create_meeting_dir(&meeting)?;
                            tx.save_meeting(&meeting)?;
                            crate::index::Index::rebuild(tx)?;
                            crate::queue::request_vectors(tx, &meeting.id, None)
                        } else {
                            queue.enqueue(tx, kind, key, input.clone())
                        }
                    })
                    .unwrap();
                let lease = queue.claim(&lib, &id, &probe).unwrap().unwrap();
                assert_title(&id, ActivityState::Running, running);
                if state == ActivityState::DoneRecently {
                    lease.commit(&lib, JobState::Done, |_, _| Ok(())).unwrap();
                } else {
                    lease.fail_terminal(&lib, "Synthetic failure").unwrap();
                }
                assert_title(&id, state, title);
                lease.release(&lib).unwrap();
            }
        }
    }

    #[test]
    fn failed_reprocess_retry_keeps_the_chosen_language() {
        let temp = tempfile::tempdir().unwrap();
        let lib = Library::open(temp.path()).unwrap();
        let queue = Queue::open(lib.root()).unwrap();
        let id = MeetingId::parse("m-123abc").unwrap();
        let meeting = Meeting::new(id, Source::Recording, now());
        for (language, flag) in [
            (json!("pt-BR"), Some("--lang=pt-BR")),
            (json!("auto"), Some("--lang=auto")),
            (json!(null), None),
        ] {
            let input = json!({"meeting_id": meeting.id, "asr_only": true, "language": language});
            let job = lib
                .write(|tx| {
                    let id = queue.enqueue(tx, REPROCESS_KIND, meeting.id.as_str(), input)?;
                    queue.set_state(tx, &id, JobState::Failed, Some("synthetic".into()))?;
                    queue.get(&id)
                })
                .unwrap();
            let failed = ActivityState::Failed;
            let action = retry(&lib, &job, Some(&meeting), &mut None, failed, None).unwrap();
            let mut expected = vec!["reprocess", "m-123abc", "--queue", "--asr-only"];
            expected.extend(flag);
            assert_eq!(action.command.unwrap(), expected);
        }
    }

    #[test]
    fn failed_summary_retry_keeps_its_template_choice() {
        let temp = tempfile::tempdir().unwrap();
        let lib = Library::open(temp.path()).unwrap();
        let queue = Queue::open(lib.root()).unwrap();
        let meeting = Meeting::new(
            MeetingId::parse("m-123abc").unwrap(),
            Source::Recording,
            now(),
        );
        let retry_args = |template: Option<&str>| {
            let mut input = json!({"meeting_id": meeting.id});
            if let Some(template) = template {
                input["template"] = template.into();
            }
            let id = lib
                .write(|tx| {
                    let id = queue.enqueue(tx, ENRICH_KIND, meeting.id.as_str(), input.clone())?;
                    queue.set_state(tx, &id, JobState::Failed, Some("provider failed".into()))?;
                    Ok(id)
                })
                .unwrap();
            let job = queue.get(&id).unwrap();
            let action = retry(
                &lib,
                &job,
                Some(&meeting),
                &mut None,
                ActivityState::Failed,
                None,
            )
            .unwrap();
            action.command.unwrap()
        };
        let base = ["enrich", "m-123abc", "--queue"];
        assert_eq!(retry_args(None), base);
        assert_eq!(
            retry_args(Some("")),
            [base.as_slice(), &["--no-template"]].concat()
        );
        assert_eq!(
            retry_args(Some("bant")),
            [base.as_slice(), &["--retry-template=bant"]].concat()
        );
        assert_eq!(
            retry_args(Some("-weekly")),
            [base.as_slice(), &["--retry-template=-weekly"]].concat()
        );
        assert_eq!(
            retry_args(Some("--help")),
            [base.as_slice(), &["--retry-template=--help"]].concat()
        );
        // Invalid stored template IDs are omitted safely rather than injecting flags.
        assert_eq!(retry_args(Some("Bad Id")), base);
        assert_eq!(retry_args(Some("../escape")), base);
    }

    #[test]
    fn activity_retries_preserve_the_confirmed_generation_destination() {
        let temp = tempfile::tempdir().unwrap();
        let lib = Library::open(temp.path()).unwrap();
        let queue = Queue::open(lib.root()).unwrap();
        let meeting = Meeting::new(MeetingId::parse("m-123abc").unwrap(), Source::Import, now());
        for kind in [ENRICH_KIND, TEMPLATE_KIND] {
            let mut input = json!({
                "meeting_id": meeting.id,
                "provider": "-synthetic",
                "provider_confirmation": "original-destination@0123456789abcdef",
            });
            if kind == TEMPLATE_KIND {
                input["template_id"] = "--instructions-stdin".into();
            }
            let id = lib
                .write(|tx| queue.enqueue(tx, kind, kind, input.clone()))
                .unwrap();
            let job = queue.get(&id).unwrap();
            let command = retry(
                &lib,
                &job,
                Some(&meeting),
                &mut None,
                ActivityState::Failed,
                None,
            )
            .unwrap()
            .command
            .unwrap();
            let (options, values) = command.split_at(
                command
                    .iter()
                    .position(|a| a == "--")
                    .unwrap_or(command.len()),
            );
            assert!(
                options
                    .iter()
                    .any(|a| a == "--expect-providers=original-destination")
            );
            assert!(options.iter().any(|a| a == "--provider=-synthetic"));
            assert!(!options.iter().any(|a| a == "--instructions-stdin"));
            if kind == TEMPLATE_KIND {
                assert_eq!(values, ["--", "--instructions-stdin"]);
            }
        }
    }

    #[test]
    fn a_failed_translation_retries_with_its_language_as_one_argument() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join(crate::paths::PEOPLE_DIR)).unwrap();
        let lib = Library::open_existing(temp.path()).unwrap();
        let queue = Queue::open(lib.root()).unwrap();
        let meeting = Meeting::new(MeetingId::parse("m-123abc").unwrap(), Source::Import, now());
        let probe = Probe(true);
        let job = lib
            .write(|tx| {
                tx.create_meeting_dir(&meeting)?;
                tx.save_meeting(&meeting)?;
                queue.enqueue(
                    tx,
                    TRANSLATE_KIND,
                    &crate::queue::translate_job_key(&meeting.id, "pt-BR"),
                    json!({
                        "meeting_id": meeting.id,
                        "lang": "pt-BR",
                        "provider": "synthetic",
                        "provider_confirmation": "synthetic-confirm"
                    }),
                )
            })
            .unwrap();
        // Queued: it can be cancelled with its run token.
        let items = snapshot(&lib, &probe, now()).unwrap().items;
        let row = items.iter().find(|i| i.id == job.as_str()).unwrap();
        assert_eq!(row.kind, ActivityKind::Translation);
        assert_eq!(row.label, "Translating to pt-BR");
        assert_eq!(row.actions[0].verb, ActivityVerb::Cancel);
        let lease = queue.claim(&lib, &job, &probe).unwrap().unwrap();
        lease
            .fail_terminal(&lib, crate::publication::TRANSCRIPT_CHANGED)
            .unwrap();
        lease.release(&lib).unwrap();
        let snap = snapshot(&lib, &probe, now()).unwrap();
        let row = snap.items.iter().find(|i| i.id == job.as_str()).unwrap();
        assert_eq!(row.state, ActivityState::Failed);
        assert_eq!(row.label, "Translation failed");
        let retry = row
            .actions
            .iter()
            .find(|a| a.verb == ActivityVerb::Retry)
            .unwrap();
        assert_eq!(
            retry.command.as_deref().unwrap(),
            [
                "transcript",
                "translate",
                "m-123abc",
                "--to=pt-BR",
                "--queue",
                "--provider=synthetic",
                "--expect-providers=synthetic-confirm",
            ]
        );
        assert!(snap.generation_failures.contains_key(job.as_str()));
    }

    #[test]
    fn queue_sources_share_states_progress_meetings_and_commands() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join(crate::paths::PEOPLE_DIR)).unwrap();
        let lib = Library::open_existing(temp.path()).unwrap();
        assert!(
            snapshot(&lib, &Probe(true), now())
                .unwrap()
                .items
                .is_empty()
        );
        assert!(Queue::open_existing(lib.root()).unwrap().is_none());
        let queue = Queue::open(lib.root()).unwrap();
        let mut meeting = Meeting::new(
            MeetingId::parse("m-123abc").unwrap(),
            Source::Recording,
            now(),
        );
        meeting.title = Some("Synthetic workshop".into());
        let jobs = lib
            .write(|tx| {
                tx.create_meeting_dir(&meeting)?;
                tx.save_meeting(&meeting)?;
                let inputs = [
                    (RECORD_FINAL_KIND, json!({"session_id": "s-fake"})),
                    (
                        IMPORT_KIND,
                        json!({"path": "invented/private/synthetic.wav"}),
                    ),
                    (MANIFEST_KIND, json!({})),
                    (ENRICH_KIND, json!({"meeting_id": meeting.id})),
                    (
                        TEMPLATE_KIND,
                        json!({"meeting_id": meeting.id, "template_id": "demo", "template_name": "template"}),
                    ),
                    (
                        REIDENTIFY_KIND,
                        json!({"model": "synthetic", "report": crate::learning::LearningReport {
                            newly_named: 2,
                            meetings: vec![crate::learning::AffectedMeeting {
                                meeting_id: meeting.id.clone(),
                                source: false,
                                newly_named: 2,
                                replaced: 0,
                                demoted: 0,
                                suggested: 0,
                                cleared: 0,
                                changes: Vec::new(),
                            }],
                            ..Default::default()
                        }}),
                    ),
                    (PLAYBACK_KIND, json!({"meeting_id": meeting.id})),
                ];
                inputs
                    .into_iter()
                    .map(|(kind, input)| queue.enqueue(tx, kind, kind, input))
                    .collect::<Result<Vec<_>>>()
            })
            .unwrap();
        let [
            record,
            import,
            manifest,
            summary,
            template,
            recheck,
            playback,
        ] = jobs.as_slice()
        else {
            panic!("missing fixture jobs");
        };
        let probe = Probe(true);
        let running = queue
            .clone()
            .with_heartbeat(std::time::Duration::from_millis(5))
            .claim(&lib, record, &probe)
            .unwrap()
            .unwrap();
        let (sender, stored) = std::sync::mpsc::channel();
        let listener = std::sync::Arc::new(sender);
        running.report_to(&listener);
        running.advance(41);
        stored
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap();
        std::fs::write(
            queue.job_dir(record).join(RECORD_MEETING_ID_FILE),
            meeting.id.as_str(),
        )
        .unwrap();
        let run = queue.get(template).unwrap().generation_run.unwrap();
        lib.write(|tx| {
            queue.cancel_generation(tx, template, &run)?;
            queue.set_state(tx, recheck, JobState::Done, None)
        })
        .unwrap();

        let items = snapshot(&lib, &probe, now()).unwrap().items;
        let get = |id: &crate::queue::JobId| items.iter().find(|i| i.id == id.as_str()).unwrap();
        let record_item = get(record);
        assert_eq!(record_item.kind, ActivityKind::Transcription);
        assert_eq!(record_item.state, ActivityState::Running);
        assert_eq!(record_item.started_at, running.claimed_job().updated_at);
        assert_eq!(record_item.progress.fraction, Some(0.41));
        assert_eq!(record_item.progress.words, "41% complete");
        assert_eq!(
            record_item.meeting.as_ref().unwrap().title,
            "Synthetic workshop"
        );
        assert_eq!(get(import).label, "Importing synthetic.wav");
        assert_eq!(get(import).kind, ActivityKind::Import);
        assert_eq!(get(manifest).kind, ActivityKind::Import);
        assert_eq!(get(summary).kind, ActivityKind::Summary);
        assert_eq!(get(summary).actions[0].verb, ActivityVerb::Cancel);
        assert_eq!(get(template).kind, ActivityKind::Template);
        assert_eq!(get(template).state, ActivityState::Stopped);
        let meta = get(template).copy_meta.as_ref().unwrap();
        assert_eq!(meta.template_run.as_deref(), Some(run.as_str()));
        assert_eq!(meta.template_name.as_deref(), Some("template"));
        assert_eq!(get(template).actions[0].verb, ActivityVerb::Retry);
        assert_eq!(get(recheck).kind, ActivityKind::SpeakerRecheck);
        assert_eq!(get(recheck).state, ActivityState::DoneRecently);
        assert_eq!(get(recheck).label, "Speaker recheck complete");
        assert_eq!(
            get(recheck).progress.words,
            "Done. Other meetings: 2 named automatically."
        );
        assert_eq!(get(playback).kind, ActivityKind::PlaybackPreparation);
        assert_eq!(get(playback).state, ActivityState::Queued);
        assert_eq!(get(playback).actions[0].verb, ActivityVerb::Open);
        let wire = serde_json::to_string(&items).unwrap();
        assert!(!wire.contains(&run));
        assert!(!wire.contains("invented/private"));

        let later = snapshot(&lib, &Probe(false), done_today_expiry(now()))
            .unwrap()
            .items;
        assert_eq!(later.len(), jobs.len() - 2, "finished activity expires");
        let stale = later.iter().find(|i| i.id == record.as_str()).unwrap();
        assert_eq!(stale.state, ActivityState::Queued);
        assert_eq!(
            stale.progress.fraction, None,
            "a dead lease has no live progress"
        );
    }
}

#[test]
fn r58_problem_storage_receipt_survives_a_clean_pass() {
    let tmp = tempfile::tempdir().unwrap();
    for interrupted in [true, false] {
        let lib = Library::open(tmp.path().join(format!("library-{interrupted}")))
            .unwrap()
            .with_cleanup_profile(&tmp.path().join("data"));
        let publish = |words: &str, details: &str, stopped| {
            CleanupReceipt::publish_scheduled_storage(
                &lib,
                words.into(),
                details.into(),
                stopped,
                &(),
            )
            .unwrap();
        };
        let receipt = CleanupReceipt::ScheduledStorage;
        let before = if interrupted {
            publish("Attention needed", "", true);
            receipt.read_record(&lib).unwrap().0
        } else {
            publish("An earlier clean pass", "", false);
            let old = receipt.legacy_path(&lib);
            CleanupReceipt::write_path(
                &old,
                &(
                    crate::schema::now(),
                    "Attention needed",
                    "Synthetic details",
                    false,
                    (),
                ),
            )
            .unwrap();
            receipt.read_path(&old).unwrap().0
        };
        publish("Clean pass", "", false);
        let mut snapshot = ActivitySnapshot::default();
        CleanupReceipt::ScheduledStorage.add(
            &lib,
            crate::schema::now() + RECENT_FOR,
            &mut snapshot,
        );
        let [row] = snapshot.items.as_slice() else {
            panic!("expected the outstanding receipt")
        };
        assert_eq!(row.started_at, before.at);
        assert_eq!(row.progress.words, before.words);
        assert_eq!(
            snapshot
                .cleanup_details
                .get(&row.id)
                .map(|detail| detail.text.as_str()),
            (!before.details.is_empty()).then_some(before.details.as_str()),
        );
        CleanupReceipt::dismiss_scheduled(&lib, Some(&before.at.to_rfc3339())).unwrap();
        assert!(CleanupReceipt::ScheduledStorage.read_record(&lib).is_none());
        publish("New clean pass", "", false);
        assert_eq!(
            CleanupReceipt::ScheduledStorage
                .read_record(&lib)
                .unwrap()
                .0
                .words,
            "New clean pass"
        );
    }
}

#[test]
fn r57_scheduled_stop_has_no_expiry() {
    let tmp = tempfile::tempdir().unwrap();
    let lib = Library::open(tmp.path().join("library"))
        .unwrap()
        .with_cleanup_profile(&tmp.path().join("data"));
    CleanupReceipt::publish_scheduled_storage(&lib, "Stopped".into(), "Details".into(), true, &())
        .unwrap();
    let mut snapshot = ActivitySnapshot::default();
    CleanupReceipt::ScheduledStorage.add(&lib, crate::schema::now() + RECENT_FOR, &mut snapshot);
    assert_eq!(snapshot.items[0].state, ActivityState::DoneWithProblems);
    assert_eq!(snapshot.items[0].expires_at, None);
    assert_eq!(
        snapshot.cleanup_details["scheduled-storage"].text,
        "Details"
    );
    let stamp = snapshot.items[0].started_at.to_rfc3339();
    let manual = CleanupReceipt::ManualFolder;
    manual
        .publish(&lib, "Synthetic manual receipt".into(), &[])
        .unwrap();
    assert!(CleanupReceipt::dismiss_scheduled(&lib, Some("earlier")).is_err());
    CleanupReceipt::dismiss_scheduled(&lib, Some(&stamp)).unwrap();
    assert!(CleanupReceipt::ScheduledStorage.read_record(&lib).is_none());
    assert_eq!(
        manual.read_record(&lib).unwrap().0.words,
        "Synthetic manual receipt"
    );
}

#[test]
fn r93_restored_interrupted_recording_removal_uses_interrupted_heading() {
    use crate::cleanup::{self, Doubt, OTHER_PROFILE, PendingEntry, PendingItem, Target};

    let tmp = tempfile::tempdir().unwrap();
    let other_profile = tmp.path().join("other-profile");
    let local_profile = tmp.path().join("local-profile");
    let lib_root = tmp.path().join("library");
    let other_lib = Library::open(&lib_root)
        .unwrap()
        .with_cleanup_profile(&other_profile);
    let meeting_id = MeetingId::parse("m-930001").unwrap();
    let entry = PendingEntry {
        target: Target::Recording(meeting_id.clone()),
        title: Some("Observatory Night run of show".into()),
        items: vec![PendingItem {
            path: lib_root.join("2026/12/synthetic/audio.m4a"),
            reason: Doubt::InUse,
        }],
        advice: "Try again when it finishes.".into(),
        at: crate::schema::now(),
        profile: None,
        origin_profile: None,
        dismissed_at: None,
        identity: Default::default(),
        capture_files: None,
        delete_now: true,
        untouched: false,
        preview_only: false,
    };
    other_lib
        .write(|tx| cleanup::put_pending(tx, &entry))
        .unwrap();

    let local_lib = Library::open(&lib_root)
        .unwrap()
        .with_cleanup_profile(&local_profile);
    let snap = snapshot(&local_lib, &Probe(false), crate::schema::now()).unwrap();
    let row = snap
        .items
        .iter()
        .find(|item| item.id == format!("cleanup-{}", entry.target.key()))
        .expect("restored recording removal row");
    assert_eq!(row.label, "Recording deletion interrupted");
    assert_eq!(row.state, ActivityState::Failed);
    assert!(
        row.progress.words.contains(OTHER_PROFILE),
        "{}",
        row.progress.words
    );
    assert!(
        row.progress
            .words
            .contains("Some items may already have been removed."),
        "{}",
        row.progress.words
    );
    assert!(
        !row.progress.words.to_ascii_lowercase().contains("waiting"),
        "{}",
        row.progress.words
    );
    let details = &snap.cleanup_details[&row.id].text;
    assert!(details.contains(OTHER_PROFILE), "{details}");
    assert!(
        details.contains("Some items may already have been removed."),
        "{details}"
    );
    assert!(
        !details.to_ascii_lowercase().contains("waiting"),
        "{details}"
    );

    // Same-profile interrupted entry also uses the interrupted heading and no "waiting".
    let own_snap = snapshot(&other_lib, &Probe(false), crate::schema::now()).unwrap();
    let own_row = own_snap
        .items
        .iter()
        .find(|item| item.id == format!("cleanup-{}", entry.target.key()))
        .expect("own interrupted recording removal row");
    assert_eq!(own_row.label, "Recording deletion interrupted");
    assert_eq!(own_row.state, ActivityState::Failed);
    assert!(
        own_row
            .progress
            .words
            .contains("Some items may already have been removed."),
        "{}",
        own_row.progress.words
    );
    assert!(
        !own_row
            .progress
            .words
            .to_ascii_lowercase()
            .contains("waiting"),
        "{}",
        own_row.progress.words
    );
    let own_details = &own_snap.cleanup_details[&own_row.id].text;
    assert!(
        own_details.contains("audio.m4a — may still be in use"),
        "{own_details}"
    );
    assert!(
        !own_details.to_ascii_lowercase().contains("waiting"),
        "{own_details}"
    );
}

#[test]
fn cleanup_rows_emit_structured_confirmations_only_when_owned() {
    use crate::cleanup;
    use crate::cleanup::{Doubt, PendingEntry, PendingItem, Target};

    let temp = tempfile::tempdir().unwrap();
    let lib_root = temp.path().join("library");
    Library::open(&lib_root).unwrap();
    let owner = temp.path().join("profiles").join("owner");
    let other = temp.path().join("profiles").join("other");
    let owner_lib = Library::open(&lib_root)
        .unwrap()
        .with_cleanup_profile(&owner);
    let foreign_lib = Library::open(&lib_root)
        .unwrap()
        .with_cleanup_profile(&other);

    let recording_deletion = PendingEntry {
        target: Target::Recording(MeetingId::parse("m-22bc01").unwrap()),
        title: Some("Synthetic recording deletion".into()),
        items: Vec::new(),
        advice: "Confirm recording deletion.".into(),
        at: crate::schema::now(),
        profile: None,
        origin_profile: None,
        dismissed_at: None,
        identity: Default::default(),
        capture_files: None,
        delete_now: false,
        untouched: true,
        preview_only: true,
    };
    let waiting_recording_deletion = PendingEntry {
        target: Target::Meeting(MeetingId::parse("m-22bc02").unwrap()),
        title: Some("Synthetic waiting confirmation".into()),
        items: vec![PendingItem {
            path: lib_root.join("m-22bc02/waiting.m4a"),
            reason: Doubt::RecordingInUse,
        }],
        advice: "Confirm meeting deletion.".into(),
        at: crate::schema::now(),
        profile: None,
        origin_profile: None,
        dismissed_at: None,
        identity: Default::default(),
        capture_files: None,
        delete_now: false,
        untouched: true,
        preview_only: true,
    };
    let discard_confirmation = PendingEntry {
        target: Target::Session("s-20260101-090000-conf".into()),
        title: Some("Synthetic discard confirmation".into()),
        items: vec![PendingItem {
            path: temp.path().join("journal/audio.caf"),
            reason: Doubt::ConfirmDiscard,
        }],
        advice: cleanup::DISCARD_CONFIRM_ADVICE.into(),
        at: crate::schema::now(),
        profile: None,
        origin_profile: None,
        dismissed_at: None,
        identity: Default::default(),
        capture_files: None,
        delete_now: false,
        untouched: true,
        preview_only: false,
    };
    owner_lib
        .write(|tx| {
            cleanup::put_pending(tx, &recording_deletion)?;
            cleanup::put_pending(tx, &waiting_recording_deletion)?;
            cleanup::put_pending(tx, &discard_confirmation)
        })
        .unwrap();

    let own = snapshot(&owner_lib, &Probe(false), crate::schema::now()).unwrap();
    let owned_rec = own
        .items
        .iter()
        .find(|item| item.id == "cleanup-recording:m-22bc01")
        .unwrap();
    assert_eq!(
        owned_rec.confirmation,
        Some(ActivityConfirmation::RecordingDeletion)
    );
    assert_eq!(owned_rec.state, ActivityState::Queued);

    // Waiting item overrides `label` with `waiting_heading()` — `confirmation` must remain unset
    // because `needs_confirmation()` requires `items.is_empty()`.
    let waiting_row = own
        .items
        .iter()
        .find(|item| item.id == "cleanup-meeting:m-22bc02")
        .unwrap();
    assert_eq!(waiting_row.confirmation, None);
    assert_eq!(waiting_row.state, ActivityState::Queued);

    let owned_discard = own
        .items
        .iter()
        .find(|item| item.id == "cleanup-session:s-20260101-090000-conf")
        .unwrap();
    assert_eq!(
        owned_discard.confirmation,
        Some(ActivityConfirmation::Discard)
    );
    assert_eq!(owned_discard.state, ActivityState::Queued);

    // Another profile cannot confirm a preview-only deletion: `confirmation` is None and state is Failed.
    let foreign = snapshot(&foreign_lib, &Probe(false), crate::schema::now()).unwrap();
    let foreign_rec = foreign
        .items
        .iter()
        .find(|item| item.id == "cleanup-recording:m-22bc01")
        .unwrap();
    assert_eq!(foreign_rec.confirmation, None);
    assert_eq!(foreign_rec.state, ActivityState::Failed);
}

#[test]
fn p3a_model_missing_id_covers_all_seven_raise_sites_and_rejects_paths() {
    // All 6 shapes across the 7 raise sites (sherpa.rs:80,85,324,355,
    // text_embedding.rs:148,154, registry.rs:297), wrapped and unwrapped.
    assert_eq!(
        model_missing_id("model missing: parakeet-tdt-0.6b-v3: not installed"),
        Some("parakeet-tdt-0.6b-v3")
    );
    assert_eq!(
        model_missing_id(
            "loading the models failed: model missing: parakeet-tdt-0.6b-v3: missing encoder.onnx"
        ),
        Some("parakeet-tdt-0.6b-v3")
    );
    assert_eq!(
        model_missing_id("model missing: model whisper-large-v3 is not installed"),
        Some("whisper-large-v3")
    );
    assert_eq!(
        model_missing_id("model missing: wespeaker-en-voxceleb-resnet34 is not installed"),
        Some("wespeaker-en-voxceleb-resnet34")
    );
    assert_eq!(
        model_missing_id("model missing: potion-multilingual-128m: missing tokenizer.json"),
        Some("potion-multilingual-128m")
    );
    assert_eq!(
        model_missing_id("model missing: model silero_vad_v5 missing files"),
        Some("silero_vad_v5")
    );
    // Folder paths (e.g. sherpa.rs:355 raw path) and invalid tokens must return None.
    assert_eq!(
        model_missing_id("model missing: /synthetic/private/parakeet-tdt"),
        None
    );
    assert_eq!(
        model_missing_id(r"model missing: \synthetic\private\parakeet-tdt"),
        None
    );
    assert_eq!(model_missing_id("model missing: <id>"), None);
    assert_eq!(
        model_missing_id("model missing: model c:/models/file"),
        None
    );
    assert_eq!(
        model_missing_id(r"model missing: model c:\models\file"),
        None
    );
    assert_eq!(model_missing_id("model missing: ."), None);
    assert_eq!(model_missing_id("model missing: .."), None);
    assert_eq!(model_missing_id("model missing: off"), None);
    assert_eq!(model_missing_id("model missing: UpperCase"), None);
    assert_eq!(model_missing_id("inference error: parakeet-tdt"), None);
}

#[test]
fn done_today_expiry_handles_utc_and_local_date_limits() {
    let end = DateTime::<chrono::Utc>::MAX_UTC.fixed_offset();
    let east = FixedOffset::east_opt(3600).unwrap();
    assert_eq!(
        done_today_expiry_in(end - TimeDelta::minutes(1), &east),
        end
    );
    let late = end - TimeDelta::minutes(30);
    assert_eq!(done_today_expiry_in(late, &east), late + RECENT_FOR);
    let start = DateTime::<chrono::Utc>::MIN_UTC.fixed_offset();
    let west = FixedOffset::west_opt(3600).unwrap();
    assert_eq!(done_today_expiry_in(start, &west), start + RECENT_FOR);
}

#[test]
fn p3a_done_today_expiry_is_calendar_day_anchored_and_dst_safe() {
    use chrono::FixedOffset as Tz;

    let tz = Tz::east_opt(0).unwrap();
    // Yesterday 14:00 -> expires at today 00:00.
    let yesterday_14 = DateTime::parse_from_rfc3339("2026-11-10T14:00:00+00:00").unwrap();
    let today_00 = DateTime::parse_from_rfc3339("2026-11-11T00:00:00+00:00").unwrap();
    assert_eq!(done_today_expiry_in(yesterday_14, &tz), today_00);

    // 23:55 -> max(23:55 + RECENT_FOR, 00:00 next day) = 00:05 next day.
    let late = DateTime::parse_from_rfc3339("2026-11-10T23:55:00+00:00").unwrap();
    let exp_late = done_today_expiry_in(late, &tz);
    assert_eq!(exp_late, late + RECENT_FOR);
    assert!(exp_late > today_00);

    // Non-UTC timezone offset (-03:00): 22:00 UTC is 19:00 local, so expires at
    // next local midnight = 03:00 UTC next day.
    let brt = Tz::west_opt(3 * 3600).unwrap();
    let at_utc = DateTime::parse_from_rfc3339("2026-11-10T22:00:00+00:00").unwrap();
    let exp_brt = done_today_expiry_in(at_utc, &brt);
    assert_eq!(
        exp_brt,
        DateTime::parse_from_rfc3339("2026-11-11T00:00:00-03:00").unwrap()
    );

    // When an entire following calendar date is skipped (e.g. Samoa 2011-12-30),
    // `local_day_start_in` stays strictly bounded to that day (`None`), while
    // `done_today_expiry_in` falls back to minute 1440 (the midnight after it)
    // instead of expiring `RECENT_FOR` later on the same afternoon.
    #[derive(Clone, Copy)]
    struct SkippedCalendarDayTz(NaiveDate);
    impl TimeZone for SkippedCalendarDayTz {
        type Offset = Tz;
        fn from_offset(_: &Self::Offset) -> Self {
            Self(NaiveDate::from_ymd_opt(2011, 12, 30).unwrap())
        }
        fn offset_from_local_date(&self, local: &NaiveDate) -> chrono::MappedLocalTime<Tz> {
            if *local == self.0 {
                chrono::MappedLocalTime::None
            } else {
                chrono::MappedLocalTime::Single(Tz::east_opt(0).unwrap())
            }
        }
        fn offset_from_local_datetime(
            &self,
            local: &chrono::NaiveDateTime,
        ) -> chrono::MappedLocalTime<Tz> {
            self.offset_from_local_date(&local.date())
        }
        fn offset_from_utc_date(&self, _: &NaiveDate) -> Tz {
            Tz::east_opt(0).unwrap()
        }
        fn offset_from_utc_datetime(&self, _: &chrono::NaiveDateTime) -> Tz {
            Tz::east_opt(0).unwrap()
        }
    }
    let skipped_day = NaiveDate::from_ymd_opt(2011, 12, 30).unwrap();
    let skip_tz = SkippedCalendarDayTz(skipped_day);
    assert_eq!(local_day_start_in(skipped_day, &skip_tz), None);
    let noon_before = DateTime::parse_from_rfc3339("2011-12-29T12:00:00+00:00").unwrap();
    assert_eq!(
        done_today_expiry_in(noon_before, &skip_tz),
        DateTime::parse_from_rfc3339("2011-12-31T00:00:00+00:00").unwrap()
    );
}

#[test]
fn p3a_snapshot_and_cleanup_batch_operations_are_o1_scans_and_linear_visits() {
    use crate::cleanup::{self, PendingEntry, Target};
    use crate::library;
    use crate::queue::{MAX_ATTEMPTS, PLAYBACK_KIND};
    use crate::schema::{Handling, Meeting, Recording, RecordingSource, RecordingState, Source};

    struct DeadProbe;
    impl ProcessProbe for DeadProbe {
        fn is_alive(&self, _pid: u32) -> bool {
            false
        }
        fn current_pid(&self) -> u32 {
            1
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path()).unwrap();
    let queue = Queue::open(lib.root()).unwrap();
    let probe = DeadProbe;

    // Create 60 meetings with relative/absolute/multi-source playback failures +
    // 60 title-less pending meeting removals to verify <= 1 meeting-folder scan.
    let mut targets = Vec::new();
    let mut entries = Vec::new();
    for i in 0..60u32 {
        let id = MeetingId::parse(&format!("m-{i:06x}")).unwrap();
        let mut meeting = Meeting::new(id.clone(), Source::Import, crate::schema::now());
        meeting.title = Some(format!("Synthetic meeting {i}"));
        meeting.segments = vec![
            serde_json::from_value(serde_json::json!({
                "id": 0, "track": "t0", "start": 0.0, "end": 1.0, "text": "synthetic",
                "words": [{ "text": "synthetic", "start": 0.0, "end": 1.0 }]
            }))
            .unwrap(),
        ];
        let rel_path = PathBuf::from("recording.wav");
        let abs_file = dir.path().join(format!("abs-{i}.wav"));
        if i % 3 == 1 {
            std::fs::write(&abs_file, b"audio").unwrap();
        }
        let multi_file = dir.path().join(format!("multi-{i}.wav"));
        if i % 3 == 2 {
            std::fs::write(&multi_file, b"audio").unwrap();
        }
        meeting.recording = Some(Recording {
            state: RecordingState::Available,
            handling: if i % 3 == 0 {
                Handling::Copy
            } else {
                Handling::Reference
            },
            path: if i % 3 == 1 {
                abs_file
            } else {
                rel_path.clone()
            },
            original_path: None,
            sha256: format!("{i:064x}"),
            bytes: 5,
            source_sha256: None,
            sources: if i % 3 == 2 {
                vec![RecordingSource {
                    path: multi_file,
                    track_index: 0,
                    offset_s: 0.0,
                    sha256: format!("{i:064x}"),
                }]
            } else {
                Vec::new()
            },
            retention_override: None,
            delete_after: None,
        });
        let mdir = lib
            .write(|tx| {
                let d = tx.create_meeting_dir(&meeting)?;
                tx.save_meeting(&meeting)?;
                Ok(d)
            })
            .unwrap();
        if i % 3 == 0 {
            std::fs::write(mdir.join("recording.wav"), b"audio").unwrap();
        }
        let job_id = lib
            .write(|tx| {
                queue.enqueue(
                    tx,
                    PLAYBACK_KIND,
                    &format!("{id}:{i:064x}"),
                    serde_json::json!({ "meeting_id": id.as_str(), "sha256": format!("{i:064x}") }),
                )
            })
            .unwrap();
        for _ in 0..MAX_ATTEMPTS {
            let lease = queue.claim(&lib, &job_id, &probe).unwrap().unwrap();
            lease.fail(&lib, "decode error: synthetic").unwrap();
            lease.release(&lib).unwrap();
        }

        let target = Target::Meeting(id);
        targets.push(target.clone());
        entries.push(PendingEntry {
            target,
            title: None,
            items: Vec::new(),
            advice: "Retry deletion.".into(),
            at: crate::schema::now(),
            profile: None,
            origin_profile: None,
            dismissed_at: None,
            identity: Default::default(),
            capture_files: None,
            delete_now: false,
            untouched: true,
            preview_only: false,
        });
    }

    cleanup::reset_pending_counters();
    lib.write(|tx| cleanup::put_pending_batch(tx, &entries))
        .unwrap();
    assert_eq!(cleanup::read_pending_count(), 1);
    assert_eq!(cleanup::write_pending_count(), 1);

    library::reset_read_counters();
    let snap = snapshot(&lib, &probe, crate::schema::now()).unwrap();
    assert!(
        library::scan_meeting_folders_count() <= 1,
        "expected <= 1 scan_meeting_folders per Activity snapshot, got {}",
        library::scan_meeting_folders_count()
    );
    assert_eq!(
        library::transcript_reads(),
        (0, 0),
        "a title and a state need no transcript"
    );
    // Verify relative, absolute, and multi-source playback failures all keep Retry.
    let playback_retries = snap
        .items
        .iter()
        .filter(|i| {
            i.kind == ActivityKind::PlaybackPreparation
                && i.actions.iter().any(|a| a.verb == ActivityVerb::Retry)
        })
        .count();
    assert_eq!(playback_retries, 60);

    // Verify O(P + R) clear_pending visits.
    cleanup::reset_pending_counters();
    lib.write(|tx| cleanup::clear_pending(tx, &targets))
        .unwrap();
    assert!(
        cleanup::clear_pending_visits_count() <= targets.len() * 2,
        "expected linear clear_pending visits, got {}",
        cleanup::clear_pending_visits_count()
    );
}

#[test]
fn p3a_discard_status_batch_unreadable_pending_falls_back_conservatively() {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path()).unwrap();
    let journal_root = dir.path().join("journals");
    std::fs::create_dir_all(&journal_root).unwrap();
    // Corrupt .cleanup-pending.json so read_pending fails.
    std::fs::write(lib.root().join(crate::cleanup::PENDING_FILE), b"{ corrupt").unwrap();

    let batch = crate::lifecycle::DiscardStatusBatch::load(lib.root(), &journal_root);
    assert!(batch.discard_requested("s-unknown").is_err());
    // Without a physical discard intent, discard_fenced preserves the
    // discard_from_status(..., false, Vec::new()) fallback (false).
    assert!(!batch.discard_fenced("s-unknown"));
}

#[cfg(unix)]
#[test]
fn recording_recovery_receipt_preserves_non_utf8_paths_without_serialization_failure() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt as _;

    let tmp = tempfile::tempdir().unwrap();
    let lib = Library::open(tmp.path().join("library"))
        .unwrap()
        .with_cleanup_profile(&tmp.path().join("data"));
    let non_utf8 = tmp.path().join(OsStr::from_bytes(b"kept-\xff.wav"));
    let absent = tmp.path().join("removed-journal");
    CleanupReceipt::RecordingRecovery
        .publish_for_job(
            &lib,
            "record-final:s-non-utf8",
            "Saved the recording without audio that could not be verified.".into(),
            &[
                crate::cleanup::LeftItem {
                    path: absent.clone(),
                    reason: crate::cleanup::Left::UnverifiedChunk,
                },
                crate::cleanup::LeftItem {
                    path: non_utf8,
                    reason: crate::cleanup::Left::Changed,
                },
            ],
        )
        .unwrap();
    struct DeadProbe;
    impl ProcessProbe for DeadProbe {
        fn is_alive(&self, _pid: u32) -> bool {
            false
        }
        fn current_pid(&self) -> u32 {
            1
        }
    }

    let snap = snapshot(&lib, &DeadProbe, crate::schema::now()).unwrap();
    let row = snap
        .items
        .iter()
        .find(|item| item.id == "recording-recovery")
        .expect("non-UTF-8 path must stay conservatively reported");
    assert_eq!(row.state, ActivityState::DoneWithProblems);
    let details = &snap.cleanup_details["recording-recovery"].text;
    assert!(!details.contains(&absent.display().to_string()));
    assert!(details.contains("kept-"));
}
