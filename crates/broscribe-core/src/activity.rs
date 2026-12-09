//! Background activity projected from the durable queue and cleanup receipts.

use std::collections::HashMap;
use std::path::PathBuf;

use chrono::{DateTime, FixedOffset, TimeDelta};
use serde::{Deserialize, Serialize};

use crate::cleanup::Holder;
use crate::learning::{REIDENTIFY_KIND, ReidentifyInput};
use crate::lifecycle::RECORD_MEETING_ID_FILE;
use crate::ops::recording_available;
use crate::process::ProcessProbe;
use crate::queue::{
    CONFIRM_KIND, ENRICH_KIND, GENERATION_CANCELLED, IMPORT_KIND, Job, JobState, MANIFEST_KIND,
    MAX_ATTEMPTS, PLAYBACK_KIND, Queue, QueueSnapshot, RECORD_FINAL_KIND, RECORD_PROVISIONAL_KIND,
    REPROCESS_KIND, REVOKED, TEMPLATE_KIND, VECTORS_KIND, kind_label,
};
use crate::schema::Meeting;
use crate::{Library, MeetingId, Result};

pub const SCHEDULED_STORAGE_ROW: &str = "scheduled-storage";
pub const RECENT_FOR: TimeDelta = TimeDelta::minutes(10);
pub const DISCARD_NEEDS_CONFIRMATION: &str = "Discard needs confirmation";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivityKind {
    Transcription,
    Import,
    Summary,
    Template,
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
            IMPORT_KIND | MANIFEST_KIND => Self::Import,
            ENRICH_KIND => Self::Summary,
            TEMPLATE_KIND => Self::Template,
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
            Self::SpeakerRecheck => "Speaker recheck failed".into(),
            Self::ModelDownload => format!("Download failed · {label}"),
            Self::PlaybackPreparation => "Playback preparation failed".into(),
            Self::VoiceLearning => "Voice learning failed".into(),
            Self::SearchRefresh => "Search refresh failed".into(),
            Self::Other => "Background job failed".into(),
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

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActivityItem {
    pub id: String,
    pub kind: ActivityKind,
    pub label: String,
    pub meeting: Option<ActivityMeeting>,
    pub state: ActivityState,
    pub progress: ActivityProgress,
    /// The first claim, or the time the request entered the queue.
    pub started_at: DateTime<FixedOffset>,
    /// The queue failure represented by this row, for in-app dismissal.
    #[serde(skip)]
    pub failure_attempt: Option<String>,
    pub actions: Vec<ActivityAction>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<DateTime<FixedOffset>>,
    /// Additional results of an import or meetings changed by a recheck.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub related_meetings: Vec<MeetingId>,
    /// Used only in the app to recognise imports already visible in the queue.
    #[serde(skip)]
    pub import_path: Option<PathBuf>,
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

fn retry(
    lib: &Library,
    job: &Job,
    meeting: Option<&Meeting>,
    state: ActivityState,
    recording_retryable: &mut impl FnMut(&str) -> bool,
) -> Option<ActivityAction> {
    if !lib.can_run_job(job)
        || !matches!(state, ActivityState::Failed | ActivityState::Stopped)
        || job.error.as_deref() == Some(REVOKED)
    {
        return None;
    }
    let input = |key| job.input.get(key).and_then(serde_json::Value::as_str);
    let id = meeting.map(|m| m.id.as_str());
    let mut args = match job.kind.as_str() {
        RECORD_FINAL_KIND if state == ActivityState::Failed => {
            let session = input("session_id").filter(|session| recording_retryable(session))?;
            vec!["record", "retry", "--session", session]
        }
        PLAYBACK_KIND => {
            meeting.filter(|meeting| recording_available(lib, meeting))?;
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
            args
        }
        ENRICH_KIND => vec!["enrich", id?, "--queue"],
        TEMPLATE_KIND => vec!["templates", "run", id?, input("template_id")?, "--queue"],
        _ => return None,
    };
    if matches!(job.kind.as_str(), ENRICH_KIND | TEMPLATE_KIND) {
        if job.input["instructions"].is_string() {
            // Supply the original instructions over stdin. Their contents
            // stay out of this snapshot and the command's arguments.
            args.push("--instructions-stdin");
        }
        if let Some(provider) = input("provider") {
            args.extend(["--provider", provider]);
            if let Some(model) = input("model") {
                args.extend(["--model", model]);
            }
        }
    }
    Some(ActivityAction::cli(ActivityVerb::Retry, args))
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
struct ReceiptRecord {
    at: DateTime<FixedOffset>,
    words: String,
    #[serde(default)]
    details: String,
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

    fn lock(path: &std::path::Path) -> Result<std::fs::File> {
        lock_activity_dir(path)
    }

    fn write(self, lib: &Library, value: &impl Serialize) -> Result<()> {
        let path = self.path(lib);
        let _lock = lib
            .cleanup_data_dir()
            .map(|_| Self::lock(&path))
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
        let _lock = Self::lock(path)?;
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
        let _lock = Self::lock(&path)?;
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
            },
        )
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
        let _lock = Self::lock(&path)?;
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
                        ReceiptRecord { at, words, details },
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
        record: ReceiptRecord,
        interrupted: bool,
        at: DateTime<FixedOffset>,
        snapshot: &mut ActivitySnapshot,
    ) {
        let started_at = record.at;
        let problem =
            matches!(self, Self::ScheduledStorage) && (interrupted || !record.details.is_empty());
        let expires_at = (!problem).then_some(started_at + RECENT_FOR);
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
            state: if problem {
                ActivityState::DoneWithProblems
            } else {
                ActivityState::DoneRecently
            },
            progress: ActivityProgress {
                fraction: None,
                words: record.words,
            },
            started_at: record.at,
            failure_attempt: None,
            actions: problem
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
    snapshot_with_recording_retries(lib, probe, at, |_| false)
}

/// Final-recording retries require the matching agent's stopped-session state.
/// The caller may lazily consult that state when a failed queue record needs it.
pub fn snapshot_with_recording_retries(
    lib: &Library,
    probe: &dyn ProcessProbe,
    at: DateTime<FixedOffset>,
    recording_retryable: impl FnMut(&str) -> bool,
) -> Result<ActivitySnapshot> {
    let queue = Queue::open_existing(lib.root()).and_then(|queue| {
        queue
            .map(|queue| queue.snapshot().map(|snapshot| (queue, snapshot)))
            .transpose()
    });
    let mut activity = match queue {
        Ok(Some((queue, snapshot))) => {
            queue_activity(lib, &queue, snapshot, probe, at, recording_retryable)
        }
        Ok(None) => ActivitySnapshot::default(),
        Err(error) => {
            tracing::warn!(code = error.code(), "the job queue could not be read");
            ActivitySnapshot {
                items: vec![ActivityItem {
                    id: UNREADABLE_QUEUE_ROW.into(),
                    kind: ActivityKind::Other,
                    label: "Couldn't read the job queue".into(),
                    meeting: None,
                    state: ActivityState::Failed,
                    progress: ActivityProgress {
                        fraction: None,
                        words: "Restore access to the job queue, then choose Try again.".into(),
                    },
                    started_at: Default::default(),
                    failure_attempt: None,
                    actions: vec![ActivityAction::app(ActivityVerb::Retry)],
                    expires_at: None,
                    related_meetings: Vec::new(),
                    import_path: None,
                }],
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
    if let Err(error) = older_storage(lib, &mut activity) {
        tracing::debug!(code = error.code(), "reading the older recordings notice");
    }
    pending_removals(
        lib,
        probe,
        &mut activity.items,
        &mut activity.cleanup_details,
    );
    if lib.profile_claims_error().is_some() {
        activity.items.push(ActivityItem {
            id: "profile-claims-unreadable".into(),
            kind: ActivityKind::Other,
            label: crate::maintenance::CLAIMS_READ_WARNING.into(),
            meeting: None,
            state: ActivityState::Failed,
            progress: ActivityProgress {
                fraction: None,
                words: "This profile is using its existing data folder. Restore access to the profile claims registry, then restart BroScribe.".into(),
            },
            started_at: Default::default(),
            failure_attempt: None,
            actions: Vec::new(),
            expires_at: None,
            related_meetings: Vec::new(),
            import_path: None,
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
            state: ActivityState::DoneRecently,
            progress: ActivityProgress {
                fraction: None,
                words: "New recordings use this profile. Unfinished recordings and cleanup requests stay with the original profile.".into(),
            },
            started_at: copied_at,
            failure_attempt: None,
            actions: Vec::new(),
            expires_at: Some(expires_at),
            related_meetings: Vec::new(),
            import_path: None,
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
        state: ActivityState::DoneWithProblems,
        progress: ActivityProgress {
            fraction: None,
            words: notice.words(),
        },
        started_at: Default::default(),
        failure_attempt: None,
        actions: vec![ActivityAction::cli(
            ActivityVerb::Cancel,
            ["cleanup", "dismiss", older::ROW],
        )],
        expires_at: None,
        related_meetings: Vec::new(),
        import_path: None,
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

fn queue_activity(
    lib: &Library,
    queue: &Queue,
    snapshot: QueueSnapshot,
    probe: &dyn ProcessProbe,
    at: DateTime<FixedOffset>,
    mut recording_retryable: impl FnMut(&str) -> bool,
) -> ActivitySnapshot {
    let ranks = snapshot.ranks();
    let stale_after = TimeDelta::from_std(queue.stale_after()).unwrap_or(TimeDelta::MAX);
    let mut next_lease_check = None;
    let mut lookup = None;
    let mut meetings = HashMap::new();
    let mut items = Vec::new();
    let mut generation_failures = HashMap::new();
    for job in snapshot.jobs {
        let holder = queue.holder(&job, probe, at);
        let held = holder.running();
        let state = state(&job, held);
        let expires_at = matches!(state, ActivityState::Stopped | ActivityState::DoneRecently)
            .then(|| job.updated_at.checked_add_signed(RECENT_FOR))
            .flatten();
        if expires_at.is_some_and(|expires| expires <= at) {
            continue;
        }
        if let Some(check) = job
            .lease
            .as_ref()
            .and_then(|lease| holder.next_check(lease, stale_after))
        {
            next_lease_check = Some(next_lease_check.map_or(check, |next| check.min(next)));
        }
        let meeting_id = job.meeting_id().or_else(|| {
            if !matches!(
                job.kind.as_str(),
                RECORD_FINAL_KIND | RECORD_PROVISIONAL_KIND
            ) {
                return None;
            }
            let path = queue.job_dir(&job.id).join(RECORD_MEETING_ID_FILE);
            MeetingId::parse(std::fs::read_to_string(path).ok()?.trim()).ok()
        });
        let meeting = meeting_id.as_ref().and_then(|id| {
            meetings
                .entry(id.clone())
                .or_insert_with(|| {
                    lookup
                        .get_or_insert_with(|| lib.meeting_lookup().ok())
                        .as_ref()
                        .and_then(|lookup| lookup.load(id).ok())
                })
                .as_ref()
        });
        let mut actions = Vec::new();
        let local = lib.can_run_job(&job);
        if local
            && matches!(state, ActivityState::Queued | ActivityState::Running)
            && matches!(job.kind.as_str(), ENRICH_KIND | TEMPLATE_KIND)
            && let Some(run) = job.generation_run.as_deref()
            && !meeting.is_some_and(|m| {
                m.published_generation_runs
                    .get(job.id.as_str())
                    .is_some_and(|published| published == run)
            })
        {
            actions.push(ActivityAction::cli(
                ActivityVerb::Cancel,
                ["queue", "cancel", job.id.as_str(), "--run", run],
            ));
        }
        if !held && let Some(action) = retry(lib, &job, meeting, state, &mut recording_retryable) {
            actions.push(action);
        }
        if let Some(meeting) = meeting {
            actions.push(ActivityAction::cli(
                ActivityVerb::Open,
                ["show", meeting.id.as_str()],
            ));
        }
        let learning = (job.kind == REIDENTIFY_KIND)
            .then(|| ReidentifyInput::of(&job))
            .flatten()
            .and_then(|input| input.report);
        let fraction = match state {
            ActivityState::Running => job.progress.filter(|f| (0.0..=1.0).contains(f)),
            ActivityState::DoneRecently => Some(1.0),
            _ => None,
        };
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
            ActivityState::Failed => "Failed".into(),
            ActivityState::DoneWithProblems => "Finished with problems".into(),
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
                    format!("{words}. {}", lines.join(" "))
                }
            }
            None => words,
        };
        let final_save = (job.kind == RECORD_FINAL_KIND)
            .then(|| final_save_recovery(job.error.as_deref()))
            .flatten();
        let words = if local && let Some((prefix, cause)) = final_save {
            format!("{words}. {prefix} {cause}")
        } else if local {
            words
        } else {
            format!("{words}. This job belongs to another or unconfirmed BroScribe profile.")
        };
        if state == ActivityState::Failed
            && matches!(job.kind.as_str(), ENRICH_KIND | TEMPLATE_KIND)
            && let Some(error) = &job.error
        {
            generation_failures.insert(job.id.to_string(), error.clone());
        }
        let import_path = (job.kind == IMPORT_KIND)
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
            ActivityState::Failed => kind.failed_label(&label),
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
            state,
            progress: ActivityProgress { fraction, words },
            started_at: job.started_at.unwrap_or(if job.state == JobState::Queued {
                job.updated_at
            } else {
                job.created_at
            }),
            failure_attempt: job.failure_attempt(),
            actions,
            expires_at,
            related_meetings: learning.map_or_else(Vec::new, |r| {
                r.meetings.into_iter().map(|m| m.meeting_id).collect()
            }),
            import_path,
        });
    }
    ActivitySnapshot {
        items,
        next_lease_check,
        generation_failures,
        ..ActivitySnapshot::default()
    }
}

/// One row per pending removal ([`crate::cleanup::PENDING_FILE`]):
/// what is waiting or needs attention, the meeting or person, the reasons
/// in plain words and Try again (`cleanup retry <target>`). The row goes
/// when the operation finishes or the pending entry is dismissed. Its
/// actions carry the entry receipt. Copy details shows the items and paths.
fn pending_removals(
    lib: &Library,
    probe: &dyn ProcessProbe,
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
                state: ActivityState::Failed,
                progress: ActivityProgress {
                    fraction: None,
                    words: format!("BroScribe can’t read pending removal requests. {advice} The file is named {file}."),
                },
                started_at: Default::default(),
                failure_attempt: None,
                actions: vec![ActivityAction::app(ActivityVerb::Retry)],
                expires_at: None,
                related_meetings: Vec::new(),
                import_path: None,
            });
            return;
        }
    };
    for request in entries {
        let mut entry = request.clone().for_profile(lib);
        crate::lifecycle::check_legacy_holders(probe, &mut entry);
        let id = format!("cleanup-{}", entry.target.key());
        let owns = entry.check_profile(lib).is_ok();
        let saved = entry
            .target
            .meeting()
            .filter(|_| entry.title.is_none())
            .and_then(|id| lib.load_meeting(id).ok());
        let meeting_loaded = saved.is_some();
        let meeting = entry.target.meeting().map(|meeting_id| {
            let title = entry
                .title
                .clone()
                .or_else(|| saved.and_then(|m| m.title))
                .unwrap_or_else(|| "Untitled meeting".into());
            ActivityMeeting {
                id: meeting_id.clone(),
                title,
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
            crate::cleanup::Target::Session(id) => {
                Some(saved_name.unwrap_or_else(|| unnamed_recording(id)))
            }
            _ => None,
        };
        let wait = entry.wait_message();
        let confirmation = entry.needs_confirmation();
        let discard_confirmation = owns && entry.needs_discard_confirmation();
        let words = if owns && confirmation {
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
            && (meeting_loaded || lib.meeting_exists(&meeting.id).unwrap_or(false))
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
                    lib.meeting_dir(entry.ledger_repair_meeting_in(lib.root())?)
                        .ok()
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
            state: if wait.is_some() || confirmation || discard_confirmation {
                ActivityState::Queued
            } else {
                ActivityState::Failed
            },
            progress: ActivityProgress {
                fraction: None,
                words,
            },
            started_at: entry.at,
            failure_attempt: Some(request.retry_token()),
            actions,
            expires_at: None,
            related_meetings: Vec::new(),
            import_path: None,
        });
    }
}

fn unnamed_recording(session: &str) -> String {
    // The daemon includes the recording's local start time in its session ID.
    session
        .strip_prefix("s-")
        .and_then(|id| id.rsplit_once('-'))
        .and_then(|(started, _)| {
            chrono::NaiveDateTime::parse_from_str(started, "%Y%m%d-%H%M%S").ok()
        })
        .map_or_else(
            || "Untitled recording".into(),
            |started| format!("Recording from {}", started.format("%b %-d, %Y at %H:%M")),
        )
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::schema::{Source, now};

    struct Probe(bool);

    impl ProcessProbe for Probe {
        fn is_alive(&self, pid: u32) -> bool {
            self.0 && pid == self.current_pid()
        }

        fn current_pid(&self) -> u32 {
            92
        }
    }

    #[test]
    fn r31_foreign_discard_names_and_interruption_are_visible() {
        use crate::cleanup::{self, Doubt, PendingEntry, PendingItem, Target};

        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path()).unwrap();
        let origin = lib.clone().with_cleanup_profile(&dir.path().join("other"));
        let session = "s-20260101-100500-abcd";
        let mut entry = PendingEntry {
            target: Target::Session(session.into()),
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
        };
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
        use crate::cleanup::{self, Doubt, PendingEntry, PendingItem, Target};
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("profile");
        let lib = Library::open(dir.path())
            .unwrap()
            .with_cleanup_profile(&profile);
        let session = "s-20260101-100500-abcd";
        crate::lifecycle::write_discard_intent(&crate::lifecycle::journal_root(&profile), session)
            .unwrap();
        let entry = PendingEntry {
            target: Target::Session(session.into()),
            title: Some("Synthetic recording".into()),
            items: vec![PendingItem {
                path: lib.root().join("synthetic"),
                reason: Doubt::RetainedCapture,
            }],
            advice: "Restore the original capture records and choose Try again, or choose Keep recording to allow it to be saved.".into(),
            at: now(),
            profile: None,
            origin_profile: None,
            dismissed_at: None,
            identity: Default::default(),
            capture_files: None,
            delete_now: false,
            untouched: true,
            preview_only: false,
        };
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
        use crate::cleanup::{self, Doubt, PendingEntry, PendingItem, Target};
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path()).unwrap();
        let queue = Queue::open(lib.root()).unwrap();
        let job = lib
            .write(|tx| queue.enqueue(tx, IMPORT_KIND, "synthetic", json!({})))
            .unwrap();
        let entry = PendingEntry {
            target: Target::Person(crate::PersonId::parse("p-000001").unwrap()),
            title: Some("Ana Lindqvist".into()),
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
        };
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
        let items = snapshot(&lib, &probe, now()).unwrap().items;
        assert_eq!(items[0].id, id.as_str());
        assert_eq!(items[0].state, ActivityState::Failed);
        assert!(items[0].actions.is_empty());

        let items =
            snapshot_with_recording_retries(&lib, &probe, now(), |session| session == "s-other")
                .unwrap()
                .items;
        assert!(items[0].actions.is_empty());

        let items = snapshot_with_recording_retries(&lib, &probe, now(), |session| {
            session == "s-synthetic"
        })
        .unwrap()
        .items;
        assert_eq!(
            items[0].actions,
            [ActivityAction::cli(
                ActivityVerb::Retry,
                ["record", "retry", "--session", "s-synthetic"]
            )]
        );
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
                "Transcription failed",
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
            }
        }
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
                        json!({"meeting_id": meeting.id, "template_id": "demo"}),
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
        let running = queue.claim(&lib, record, &probe).unwrap().unwrap();
        queue.report_progress(record, &probe, 0.41).unwrap();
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
        assert!(!wire.contains("invented/private"));

        let later = snapshot(&lib, &Probe(false), now() + RECENT_FOR)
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

    struct Probe;
    impl ProcessProbe for Probe {
        fn is_alive(&self, _pid: u32) -> bool {
            false
        }
        fn current_pid(&self) -> u32 {
            92
        }
    }

    let local_lib = Library::open(&lib_root)
        .unwrap()
        .with_cleanup_profile(&local_profile);
    let snap = snapshot(&local_lib, &Probe, crate::schema::now()).unwrap();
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
    let own_snap = snapshot(&other_lib, &Probe, crate::schema::now()).unwrap();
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
