//! Profile-local dictation history. The OS lock in this store is a leaf:
//! code holding it never acquires a library or config lock. It does read the
//! config, which takes no lock, so a retention policy is never an old one.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fmt;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::time::{Duration as StdDuration, Instant};

use chrono::{DateTime, FixedOffset};
use serde::{Deserialize, Serialize};
use unicode_normalization::UnicodeNormalization as _;
use unicode_normalization::char::is_combining_mark;

use crate::cleanup::StoreRoot;
use crate::config::{Config, ConfigLock};
use crate::confirmation;
use crate::dictation_config::{DictationAudioRetention, DictationConfig};
use crate::{Error, Result, fsutil};

mod recording;
mod rewrite;
mod spelling;
mod spelling_review;
pub use recording::{DictationRecognition, DictationRecording, MAX_CAPTURE_SECONDS};
pub use rewrite::{RewriteReview, RewriteWarning, rewrite_warning};
pub use spelling::{GlossaryPreview, GlossaryRow, GlossaryStatus, SavedSpelling, Spelling};
pub use spelling_review::{SpellingReview, SpellingSelection};

const RECENTS: &str = "recents.json";
const AUDIO: &str = "audio";
const PRIVATE_FILE_MODE: u32 = 0o600;
pub const DICTATION_BUSY: &str = "dictation_busy";
/// Also the stable saved-only reason when live processing stops at the field check.
pub const DICTATION_TARGET_BLOCKED: &str = "dictation_target_blocked";
/// The history was emptied, but some of its audio could not be deleted.
pub const DICTATION_AUDIO_LEFT: &str = "dictation_audio_left";
const LOCK_TIMEOUT: StdDuration = StdDuration::from_secs(5);
const LOCK_POLL: StdDuration = StdDuration::from_millis(15);
pub const MAX_TEXT_BYTES: usize = 64 * 1024;
/// Try it and a shortcut with our window in front must stay distinct even
/// after a confirmed retry clears the previous delivery reason.
pub const TEST_TARGET: &str = "BroScribe";
pub const INTERNAL_TARGET: &str = "broscribe-app";

struct DictationLock(File);

impl Drop for DictationLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// A dictation ID consists of `d-` followed by 16 lowercase hex digits.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct DictationId(String);

impl DictationId {
    pub fn generate() -> Self {
        Self(format!("d-{:016x}", rand::random::<u64>()))
    }

    pub fn parse(id: &str) -> Result<Self> {
        if id.strip_prefix("d-").is_some_and(|hex| {
            hex.len() == 16 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        }) {
            Ok(Self(id.into()))
        } else {
            Err(Error::InvalidInput(
                "Expected a dictation ID with d- and 16 lowercase hex digits".into(),
            ))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    fn audio_name(&self) -> String {
        format!("{self}.wav")
    }
}

impl TryFrom<String> for DictationId {
    type Error = Error;

    fn try_from(id: String) -> Result<Self> {
        Self::parse(&id)
    }
}

impl From<DictationId> for String {
    fn from(id: DictationId) -> Self {
        id.0
    }
}

impl fmt::Display for DictationId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DictationDeliveryRecord {
    /// The paste shortcut was sent. The destination may still reject it.
    Pasted,
    Copied {
        reason: Option<String>,
    },
    SavedOnly {
        reason: Option<String>,
    },
}

/// What the saved text represents, independent of delivery or its failure.
/// Only the two awaiting states carry complete input for a text transform.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DictationStage {
    Preview,
    AwaitingTranslation {
        target_language: String,
        rewrite_after: bool,
    },
    /// If translation succeeded, the entry's text is already in target_language.
    AwaitingRewrite,
    Finished,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DictationEntry {
    pub schema_version: u32,
    pub id: DictationId,
    pub created_at: DateTime<FixedOffset>,
    pub target_app: Option<String>,
    pub text: String,
    pub original_text: Option<String>,
    pub source_language: Option<String>,
    pub target_language: Option<String>,
    pub ai_rewritten: bool,
    /// A completed provider call held for local review. The primary text
    /// stays at the input to the rewrite until the user applies it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rewrite_review: Option<RewriteReview>,
    /// Absent for older entries. Never infer a stage from the delivery reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage: Option<DictationStage>,
    pub audio_file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_sha256: Option<String>,
    pub audio_expires_at: Option<DateTime<FixedOffset>>,
    pub outcome: DictationDeliveryRecord,
}

impl DictationEntry {
    pub const SCHEMA_VERSION: u32 = 1;

    pub fn can_draft(&self) -> bool {
        self.stage == Some(DictationStage::Finished) && !self.text.trim().is_empty()
    }

    /// A separate editable copy. Dictation has no transcript time or speaker.
    pub fn action_draft(&self, meeting: crate::MeetingId) -> crate::manual_actions::Create {
        crate::manual_actions::Create {
            text: self.text.split_whitespace().collect::<Vec<_>>().join(" "),
            meeting_id: Some(meeting),
            ..Default::default()
        }
    }

    /// Only a completed delivery to a known app proves that this is a
    /// shortcut result. In particular SavedOnly also covers secure fields,
    /// interrupted delivery and the interval before delivery has settled.
    pub fn last_delivered(entries: &[Self], history_max: u16) -> Option<&Self> {
        entries.iter().take(history_max.into()).find(|entry| {
            entry.stage == Some(DictationStage::Finished)
                && entry.delivered_to_external_app()
                && !entry.text.trim().is_empty()
        })
    }

    fn delivered_to_external_app(&self) -> bool {
        let delivered = match &self.outcome {
            DictationDeliveryRecord::SavedOnly { .. } => false,
            DictationDeliveryRecord::Pasted => true,
            DictationDeliveryRecord::Copied { reason } => !matches!(
                reason.as_deref(),
                Some("internal_target" | "target_unknown")
            ),
        };
        // Native fallbacks and older copies made inside our own executable
        // can have a nonempty label even without an identified external app.
        let app = self.target_app.as_deref().unwrap_or_default().trim();
        delivered
            && !app.is_empty()
            && ![
                TEST_TARGET,
                INTERNAL_TARGET,
                "broscribe-app.exe",
                "Unknown app",
            ]
            .iter()
            .any(|name| app.eq_ignore_ascii_case(name))
            && !app
                .strip_prefix("Process ")
                .is_some_and(|pid| pid.parse::<u32>().is_ok())
    }

    pub fn can_retry_text(&self) -> bool {
        matches!(
            self.stage,
            Some(DictationStage::AwaitingTranslation { .. } | DictationStage::AwaitingRewrite)
        )
    }

    fn audio_name(&self) -> Result<Option<&str>> {
        if let Some(name) = self.audio_file.as_deref()
            && name != self.id.audio_name()
        {
            return Err(Error::InvalidInput(
                "Dictation audio filename must match the entry ID".into(),
            ));
        }
        Ok(self.audio_file.as_deref())
    }

    fn validate(&self) -> Result<()> {
        if self.schema_version != Self::SCHEMA_VERSION {
            return Err(Error::Schema(format!(
                "Unsupported dictation schema version {}",
                self.schema_version
            )));
        }
        validate_dictation_text(&self.text, self.original_text.as_deref())?;
        if let Some(review) = &self.rewrite_review {
            review.validate_for(&self.text)?;
            if self.stage != Some(DictationStage::AwaitingRewrite) {
                return Err(Error::InvalidInput(
                    "Invalid dictation rewrite review".into(),
                ));
            }
        }
        if let Some(stage) = &self.stage {
            let saved = matches!(
                self.outcome,
                DictationDeliveryRecord::SavedOnly { reason: Some(_) }
            );
            let valid = match stage {
                DictationStage::Finished => true,
                DictationStage::Preview => {
                    saved && !self.ai_rewritten && self.target_language.is_none()
                }
                DictationStage::AwaitingTranslation {
                    target_language, ..
                } => {
                    saved
                        && !self.ai_rewritten
                        && self.target_language.is_none()
                        && valid_translation_target(target_language)
                }
                DictationStage::AwaitingRewrite => {
                    saved
                        && !self.ai_rewritten
                        && self
                            .target_language
                            .as_deref()
                            .is_none_or(valid_translation_target)
                }
            };
            if !valid || self.text.trim().is_empty() {
                return Err(Error::InvalidInput("Invalid dictation stage".into()));
            }
        }
        self.audio_name()?;
        Ok(())
    }
}

fn valid_translation_target(tag: &str) -> bool {
    tag.len() <= MAX_TEXT_BYTES
        && crate::dictation_config::normalize_translate_language(tag).as_deref() == Some(tag)
}

/// Apply the same text limits to private replies and saved history.
pub fn validate_dictation_text(text: &str, original: Option<&str>) -> Result<()> {
    if text.len() > MAX_TEXT_BYTES || original.is_some_and(|s| s.len() > MAX_TEXT_BYTES) {
        return Err(Error::InvalidInput(format!(
            "Dictation text must be at most {MAX_TEXT_BYTES} bytes"
        )));
    }
    Ok(())
}

/// What a retention policy removes: the one plan that is announced and applied.
struct RetentionPlan {
    entries: Vec<DictationEntry>,
    /// Whether `entries` differs from the saved list.
    changed: bool,
    dropped: usize,
    files: Vec<PathBuf>,
}

impl RetentionPlan {
    fn removes(&self) -> (usize, usize) {
        let audio = |path: &&PathBuf| {
            path.file_name()
                .and_then(OsStr::to_str)
                .is_some_and(is_audio_name)
        };
        (self.dropped, self.files.iter().filter(audio).count())
    }
}

/// What [`DictationStore::set_retention`] did.
#[derive(Debug)]
pub enum RetentionChange {
    /// Nothing was written: the change would remove this many dictations and
    /// audio files, or `None` when that cannot be told.
    Unconfirmed(DictationConfig, Option<(usize, usize)>),
    /// The settings now in effect, whether they changed, and their cleanup.
    Saved(DictationConfig, bool, Result<usize>),
}

#[derive(Clone, Debug)]
pub struct DictationStore {
    root: PathBuf,
}

/// Local disclosure before a manual retry. Neither fingerprint contains
/// plaintext. Only the displayed providers can receive the saved step.
#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct DictationRetryPlan {
    pub revision: String,
    pub providers: Vec<String>,
    pub confirmation: String,
}

/// Keep deletion and replacement serialized with the short clipboard handoff.
/// Drop before any further I/O, UI notifications or other locks.
pub struct DictationCopy {
    pub entry: DictationEntry,
    _lock: DictationLock,
}

/// Returned only to the caller. The confirmation covers the profile, the
/// complete saved entry (including the pending step), and the proposed text.
#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct DictationRetryPreview {
    pub id: DictationId,
    pub before: String,
    pub after: String,
    pub confirmation: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recognition: Option<DictationRecognition>,
}

impl DictationStore {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            root: data_dir.join("dictation"),
        }
    }

    /// Count valid saved records without creating any files.
    pub fn recents_count(&self) -> Result<usize> {
        Ok(self.list()?.len())
    }

    /// Read the atomically published snapshot without creating any files.
    pub fn list(&self) -> Result<Vec<DictationEntry>> {
        if !self.root_exists()? {
            return Ok(Vec::new());
        }
        let path = self.root.join(RECENTS);
        let Some(file) = open_regular(&path, OpenOptions::new().read(true))? else {
            return Ok(Vec::new());
        };
        read_entries(io::BufReader::new(file), &path)
    }

    pub fn get(&self, id: &DictationId) -> Result<Option<DictationEntry>> {
        Ok(self.list()?.into_iter().find(|entry| &entry.id == id))
    }

    /// Re-read both the history and its current cap, even before a sweep.
    pub fn last_delivered(&self) -> Result<Option<DictationCopy>> {
        if !self.root_exists()? {
            return Ok(None);
        }
        let lock = self.lock()?;
        let entries = self.list()?;
        Ok(
            DictationEntry::last_delivered(&entries, self.policy()?.history_max).map(|entry| {
                DictationCopy {
                    entry: entry.clone(),
                    _lock: lock,
                }
            }),
        )
    }

    /// Honor the current history cap even if the next sweep has not run.
    fn retry_index(&self, entries: &[DictationEntry], id: &DictationId) -> Result<Option<usize>> {
        Ok(entries
            .iter()
            .take(self.policy()?.history_max.into())
            .position(|entry| &entry.id == id))
    }

    pub fn retry_input(&self, id: &DictationId) -> Result<DictationEntry> {
        self.retry_input_at(id, None)
    }

    pub fn retry_input_at(
        &self,
        id: &DictationId,
        expected_revision: Option<&[u8]>,
    ) -> Result<DictationEntry> {
        let entry = self.recent_input(id, expected_revision)?;
        if !entry.can_retry_text() {
            return Err(Error::InvalidInput(
                "This dictation has no pending text transformation.".into(),
            ));
        }
        Ok(entry)
    }

    /// Read the destination first, then recheck the selected row under
    /// the history lock. Creating a draft writes neither file.
    pub fn meeting_draft(
        &self,
        lib: &crate::Library,
        meeting: &crate::MeetingId,
        id: &DictationId,
        shown: Option<&DictationEntry>,
    ) -> Result<(crate::schema::Meeting, DictationEntry)> {
        let target = lib.load_meeting_without_segments(meeting)?;
        if target.id != *meeting
            || target.processing.status == crate::schema::ProcessingStatus::Provisional
            || crate::lifecycle::deletion_pending(lib, meeting)?
        {
            return Err(Error::InvalidInput(
                "Choose a saved meeting that is not pending deletion.".into(),
            ));
        }
        if !self.root_exists()? {
            return Err(Error::NotFound("No recent dictation is available.".into()));
        }
        let _lock = self.lock()?;
        let entry = self.recent_input(id, None)?;
        if shown.is_some_and(|expected| *expected != entry) {
            return Err(confirmation::changed());
        }
        if !entry.can_draft() {
            return Err(Error::InvalidInput("Choose a finished dictation.".into()));
        }
        Ok((target, entry))
    }

    fn recent_input(
        &self,
        id: &DictationId,
        expected_revision: Option<&[u8]>,
    ) -> Result<DictationEntry> {
        let mut entries = self.list()?;
        let Some(index) = self.retry_index(&entries, id)? else {
            return Err(if expected_revision.is_some() {
                confirmation::changed()
            } else {
                Error::NotFound(format!("saved dictation {id}"))
            });
        };
        let entry = entries.swap_remove(index);
        if let Some(expected) = expected_revision
            && expected != self.retry_revision(&entry)?.as_bytes()
        {
            return Err(confirmation::changed());
        }
        Ok(entry)
    }

    /// Bind a retry request to the exact row shown by the desktop app.
    /// Another client may have advanced the same ID to a different step.
    pub fn retry_revision(&self, input: &DictationEntry) -> Result<String> {
        confirmation::digest(&(
            "dictation-input-v1",
            self.root.as_os_str().as_encoded_bytes(),
            input,
        ))
    }

    /// Recheck before each provider dispatch and after inference. Never hold
    /// the history lock while a provider is processing the request.
    pub fn check_retry_input(&self, input: &DictationEntry) -> Result<()> {
        if !input.can_retry_text() || !self.root_exists()? {
            return Err(confirmation::changed());
        }
        // Wait for any deletion or retention change already in progress.
        let _lock = self.lock()?;
        let entries = self.list()?;
        let index = self
            .retry_index(&entries, &input.id)?
            .ok_or_else(confirmation::changed)?;
        if entries[index] != *input {
            return Err(confirmation::changed());
        }
        Ok(())
    }

    fn proposal(&self, input: &DictationEntry, text: &str) -> Result<DictationRetryPreview> {
        if input
            .rewrite_review
            .as_ref()
            .is_some_and(|r| r.suggestion != text)
        {
            return Err(confirmation::changed());
        }
        validate_dictation_text(text, None)?;
        if text.trim().is_empty() {
            return Err(Error::InvalidInput(
                "The proposed dictation is empty.".into(),
            ));
        }
        Ok(DictationRetryPreview {
            id: input.id.clone(),
            before: input.text.clone(),
            recognition: None,
            after: text.to_owned(),
            confirmation: confirmation::digest(&(
                "dictation-retry-v1",
                self.root.as_os_str().as_encoded_bytes(),
                input,
                text,
            ))?,
        })
    }

    pub fn preview_retry(
        &self,
        input: &DictationEntry,
        text: &str,
    ) -> Result<DictationRetryPreview> {
        self.check_retry_input(input)?;
        self.proposal(input, text)
    }

    /// Replace only the text and its processing state, in place. The other
    /// entries, creation date, retained audio and its expiry are untouched.
    pub fn apply_retry(
        &self,
        id: &DictationId,
        preview: &DictationRetryPreview,
    ) -> Result<DictationEntry> {
        if !self.root_exists()? {
            return Err(confirmation::changed());
        }
        let _lock = self.lock()?;
        let mut entries = self.list()?;
        let index = self
            .retry_index(&entries, id)?
            .ok_or_else(confirmation::changed)?;
        let entry = &mut entries[index];
        let rewrite_pending = if let Some(recognition) = &preview.recognition {
            self.check_recognition(entry, preview, recognition)?;
            // This is the literal recognition from the current model. A
            // translation or rewrite of the old text no longer describes it.
            entry
                .source_language
                .clone_from(&recognition.source_language);
            entry.target_language = None;
            entry.ai_rewritten = false;
            false
        } else {
            if self.proposal(entry, &preview.after)? != *preview {
                return Err(confirmation::changed());
            }
            match entry.stage.take() {
                Some(DictationStage::AwaitingTranslation {
                    target_language,
                    rewrite_after,
                }) => {
                    entry.target_language = Some(target_language);
                    rewrite_after
                }
                Some(DictationStage::AwaitingRewrite) => {
                    entry.rewrite_review = None;
                    entry.ai_rewritten = true;
                    false
                }
                _ => return Err(confirmation::changed()),
            }
        };
        // Cleanup or translation can fit even when the recognition did not.
        // Never reconstruct a missing original from the input to this step.
        entry.text.clone_from(&preview.after);
        if !rewrite_pending && entry.original_text.as_ref() == Some(&entry.text) {
            entry.original_text = None;
        }
        entry.stage = Some(if rewrite_pending {
            DictationStage::AwaitingRewrite
        } else {
            DictationStage::Finished
        });
        // None is reserved for an unsettled delivery. A late shortcut
        // receipt must not attach to a reviewed version, even with equal text.
        entry.outcome = DictationDeliveryRecord::SavedOnly {
            reason: Some(if rewrite_pending {
                "Rewriting is still pending.".into()
            } else {
                "reviewed".into()
            }),
        };
        entry.validate()?;
        self.save(&entries)?;
        Ok(entries.swap_remove(index))
    }

    /// Return a checked path if the named audio file still exists.
    pub fn audio_path(&self, entry: &DictationEntry) -> Result<Option<PathBuf>> {
        let Some(name) = entry.audio_name()? else {
            return Ok(None);
        };
        let dir = self.root.join(AUDIO);
        if !self.root_exists()? || !check_path(&dir, fs::Metadata::is_dir)? {
            return Ok(None);
        }
        let path = dir.join(name);
        Ok(check_path(&path, fs::Metadata::is_file)?.then_some(path))
    }

    fn begin_append(
        &self,
        mut entry: DictationEntry,
    ) -> Result<(DictationLock, DictationEntry, Vec<DictationEntry>)> {
        entry.validate()?;
        // The store owns the audio metadata; it never adopts a caller's filename.
        entry.audio_file = None;
        entry.audio_expires_at = None;
        entry.audio_sha256 = None;

        let lock = self.lock()?;
        let mut entries = self.list()?;
        if entries.iter().any(|saved| saved.id == entry.id) {
            return Err(Error::AlreadyExists(entry.id.to_string()));
        }
        entries.insert(0, entry.clone());
        Ok((lock, entry, entries))
    }

    /// Saves a dictation under the saved policy. When that cannot be read, the
    /// text is saved without audio and nothing older is removed.
    pub fn append(
        &self,
        entry: DictationEntry,
        wav_bytes: Option<&[u8]>,
        now: DateTime<FixedOffset>,
    ) -> Result<DictationEntry> {
        let (_lock, mut entry, mut entries) = self.begin_append(entry)?;
        let Ok(policy) = self.policy() else {
            self.save(&entries)?;
            return Ok(entry);
        };
        self.apply_retention(&mut entries, now, &policy, true)?;

        if let Some(saved) = entries.iter_mut().find(|saved| saved.id == entry.id)
            && let Some(wav) = wav_bytes
            && let Some(expiry) = retention_expiry(entry.created_at.min(now), policy.keep_audio)?
            && expiry > now
        {
            let name = entry.id.audio_name();
            let dir = self.root.join(AUDIO);
            match create_private_dir(&dir).and_then(|()| write_private(&dir.join(&name), wav)) {
                Ok(()) => {
                    entry.audio_file = Some(name);
                    entry.audio_sha256 = Some(crate::schema::sha256_hex(wav));
                    saved.audio_sha256.clone_from(&entry.audio_sha256);
                    entry.audio_expires_at = Some(expiry);
                    saved.audio_file.clone_from(&entry.audio_file);
                    saved.audio_expires_at = entry.audio_expires_at;
                }
                Err(error) => {
                    tracing::warn!(code = error.code(), "dictation audio could not be saved")
                }
            }
        }

        // Publish the finished text once, even if the optional WAV failed.
        self.save(&entries)?;
        if let Err(error) = self
            .sweep_files(&entries)
            .and_then(|files| self.delete_files(files))
        {
            tracing::warn!(%error, "dictation audio cleanup left an orphan after commit");
        }
        Ok(entry)
    }

    /// Delivery happens in the app after the agent has published the text.
    /// Never reinsert an entry removed by the user or retention in the meantime.
    pub fn record_delivery(
        &self,
        id: &DictationId,
        outcome: DictationDeliveryRecord,
    ) -> Result<()> {
        if !self.root_exists()? {
            return Ok(());
        }
        let _lock = self.lock()?;
        let mut entries = self.list()?;
        let Some(entry) = entries.iter_mut().find(|saved| &saved.id == id) else {
            return Ok(());
        };
        if matches!(
            entry.outcome,
            DictationDeliveryRecord::SavedOnly { reason: None }
        ) {
            entry.outcome = outcome;
            self.save(&entries)?;
        }
        Ok(())
    }

    pub fn remove(&self, id: &DictationId) -> Result<bool> {
        if !self.root_exists()? {
            return Ok(false);
        }
        let _lock = self.lock()?;
        let mut entries = self.list()?;
        let before = entries.len();
        entries.retain(|entry| &entry.id != id);
        let removed = entries.len() != before;
        let name = id.audio_name();
        let audio = self.audio_files(|candidate| candidate == OsStr::new(&name))?;
        if removed {
            self.save(&entries)?;
        }
        self.delete_files(audio)?;
        Ok(removed)
    }

    pub fn clear(&self) -> Result<usize> {
        if !self.root_exists()? {
            return Ok(0);
        }
        let _lock = self.lock()?;
        let (count, must_reset) = match self.list() {
            Ok(entries) => (entries.len(), !entries.is_empty()),
            Err(Error::Schema(_)) => (0, true),
            Err(error) => return Err(error),
        };
        self.empty(must_reset)?;
        Ok(count)
    }

    /// Clears a history that is damaged or from a newer version. `false` when
    /// it can be read after all: then nothing is removed.
    pub fn clear_damaged(&self) -> Result<bool> {
        if !self.root_exists()? {
            return Ok(false);
        }
        let _lock = self.lock()?;
        match self.list() {
            Ok(_) => Ok(false),
            Err(Error::Schema(_)) => self.empty(true).map(|()| true),
            Err(error) => Err(error),
        }
    }

    /// Publishes an empty list, then deletes the audio nothing names any more.
    fn empty(&self, reset: bool) -> Result<()> {
        let audio = self.sweep_files(&[])?;
        // A write can fail after the empty list is in place: then go on.
        if reset
            && let Err(error) = self.save(&[])
            && !self.list().is_ok_and(|entries| entries.is_empty())
        {
            return Err(error);
        }
        self.delete_files(audio).map(drop).map_err(|error| {
            tracing::warn!(
                code = error.code(),
                "kept dictation audio could not be deleted"
            );
            Error::Service {
                code: DICTATION_AUDIO_LEFT,
                message:
                    "The dictation history is empty, but some of its audio could not be deleted"
                        .into(),
            }
        })
    }

    /// Deletes audio that no saved dictation names; no dictation is removed.
    pub fn sweep_orphans(&self) -> Result<usize> {
        if !self.root_exists()? {
            return Ok(0);
        }
        let _lock = self.lock()?;
        self.delete_files(self.sweep_files(&self.list()?)?)
    }

    /// Apply the current policy and return the number of audio and temporary files removed.
    /// The profile owner must have no in-flight scratch WAV when running this.
    pub fn sweep(&self, now: DateTime<FixedOffset>) -> Result<usize> {
        if !self.root_exists()? {
            return Ok(0);
        }
        let _lock = self.lock()?;
        let removed_scratch = self.delete_files(self.scratch_files()?)?;
        Ok(removed_scratch + self.retain_locked(now)?)
    }

    /// Applies the Recents limit and audio retention to committed entries
    /// only, under the store lock. Unlike [`Self::sweep`] it never touches
    /// `.scratch-*.wav` files, so any process may run it while the profile
    /// owner is capturing; returns the number of files removed.
    pub fn prune_retained(&self, now: DateTime<FixedOffset>) -> Result<usize> {
        if !self.root_exists()? {
            return Ok(0);
        }
        let _lock = self.lock()?;
        self.retain_locked(now)
    }

    /// Changes the retention settings and applies them at once. Both locks are
    /// held from reading the settings and the history to the end of the
    /// cleanup, so without `confirmed` nothing is removed, and what is
    /// announced is what a confirmed change would remove then.
    pub fn set_retention(
        &self,
        now: DateTime<FixedOffset>,
        confirmed: bool,
        edit: impl FnOnce(&mut DictationConfig) -> Result<()>,
    ) -> Result<RetentionChange> {
        let _config_lock = ConfigLock::acquire(self.data_dir())?;
        let _lock = self.lock()?;
        let saved = Config::load(self.data_dir())?;
        let mut config = saved.clone();
        edit(&mut config.dictation)?;
        config.dictation.validate()?;
        let plan = self.plan(now, &config.dictation);
        let removes = plan.as_ref().ok().map(RetentionPlan::removes);
        if !confirmed && removes != Some((0, 0)) {
            return Ok(RetentionChange::Unconfirmed(saved.dictation, removes));
        }
        let changed = config != saved;
        if changed {
            config.write_locked(self.data_dir())?;
        }
        let cleanup = self.apply(plan, config.dictation.keep_audio);
        Ok(RetentionChange::Saved(config.dictation, changed, cleanup))
    }

    /// The saved policy. Callers hold the store lock, so an older policy never
    /// runs after a newer one.
    fn policy(&self) -> Result<DictationConfig> {
        Ok(Config::load(self.data_dir())?.dictation)
    }

    /// The retention pass shared by [`Self::sweep`] and
    /// [`Self::prune_retained`]; the caller holds the store lock.
    fn retain_locked(&self, now: DateTime<FixedOffset>) -> Result<usize> {
        let policy = self.policy()?;
        self.apply(self.plan(now, &policy), policy.keep_audio)
    }

    fn plan(&self, now: DateTime<FixedOffset>, policy: &DictationConfig) -> Result<RetentionPlan> {
        let mut entries = self.list()?;
        let saved = entries.len();
        let changed = self.apply_retention(&mut entries, now, policy, false)?;
        Ok(RetentionPlan {
            dropped: saved - entries.len(),
            files: self.sweep_files(&entries)?,
            entries,
            changed,
        })
    }

    fn apply(
        &self,
        plan: Result<RetentionPlan>,
        keep_audio: DictationAudioRetention,
    ) -> Result<usize> {
        let plan = match plan {
            Err(error @ Error::Schema(_)) if keep_audio == DictationAudioRetention::Never => {
                self.delete_files(self.sweep_files(&[])?)?;
                return Err(error);
            }
            plan => plan?,
        };
        if plan.changed {
            self.save(&plan.entries)?;
        }
        self.delete_files(plan.files)
    }

    /// Removes scratch WAVs when the profile owner has no in-flight audio request.
    pub fn sweep_scratch(&self) -> Result<usize> {
        if !self.root_exists()? {
            return Ok(0);
        }
        let _lock = self.lock()?;
        self.delete_files(self.scratch_files()?)
    }

    fn scratch_files(&self) -> Result<Vec<PathBuf>> {
        matching_files(&self.root, |name| {
            name.to_str()
                .and_then(|name| name.strip_prefix(".scratch-"))
                .and_then(|name| name.strip_suffix(".wav"))
                .is_some_and(|id| {
                    id.len() == 16 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                })
        })
    }

    fn apply_retention(
        &self,
        entries: &mut Vec<DictationEntry>,
        now: DateTime<FixedOffset>,
        policy: &DictationConfig,
        allow_audio_unavailable: bool,
    ) -> Result<bool> {
        let mut changed = entries.len() > usize::from(policy.history_max);
        entries.truncate(policy.history_max.into());
        for entry in entries {
            let (expiry, has_audio) = if entry.audio_file.is_some() {
                let expiry = entry.recording_expiry(policy.keep_audio, now)?;
                match self.audio_path(entry) {
                    Ok(path) => {
                        let has_audio = path.is_some() && expiry.is_some();
                        (expiry.filter(|_| has_audio), has_audio)
                    }
                    Err(error) if allow_audio_unavailable => {
                        let name = entry.audio_name()?;
                        let dir = self.root.join(AUDIO);
                        let unsafe_dir = fs::symlink_metadata(&dir)
                            .is_ok_and(|meta| is_symlink_or_reparse(&meta));
                        let unsafe_file = !unsafe_dir
                            && name.is_some_and(|name| {
                                fs::symlink_metadata(dir.join(name))
                                    .is_ok_and(|meta| is_symlink_or_reparse(&meta))
                            });
                        if unsafe_dir || unsafe_file {
                            return Err(error);
                        }
                        tracing::warn!(
                            code = error.code(),
                            "dictation audio could not be checked during append"
                        );
                        (expiry, expiry.is_some())
                    }
                    Err(error) => return Err(error),
                }
            } else {
                (None, false)
            };
            changed |=
                entry.audio_expires_at != expiry || (entry.audio_file.is_some() && !has_audio);
            entry.audio_expires_at = expiry;
            if !has_audio {
                entry.audio_file = None;
                entry.audio_sha256 = None;
            }
        }
        Ok(changed)
    }

    fn data_dir(&self) -> &Path {
        self.root.parent().expect("dictation root has a parent")
    }

    fn root_exists(&self) -> Result<bool> {
        let data = self.data_dir();
        let data = if data.as_os_str().is_empty() {
            Path::new(".")
        } else {
            data
        };
        match fs::metadata(data) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => {
                return Err(Error::InvalidInput(format!(
                    "Unexpected file type at {}",
                    data.display()
                )));
            }
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(Error::io_at(data, error)),
        }
        check_path(&self.root, fs::Metadata::is_dir)
    }

    fn lock(&self) -> Result<DictationLock> {
        self.lock_with_timeout(LOCK_TIMEOUT)
    }

    fn lock_with_timeout(&self, timeout: StdDuration) -> Result<DictationLock> {
        if let Some(data) = self.root.parent().filter(|p| !p.as_os_str().is_empty()) {
            fsutil::create_dir_durable(data)?;
        }
        create_private_dir(&self.root)?;
        let path = self.root.join(".lock");
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(PRIVATE_FILE_MODE);
        }
        let file = open_regular(&path, &mut options)?
            .ok_or_else(|| Error::NotFound(path.display().to_string()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            file.set_permissions(fs::Permissions::from_mode(PRIVATE_FILE_MODE))
                .map_err(|error| Error::io_at(&path, error))?;
        }
        let deadline = Instant::now() + timeout;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(DictationLock(file)),
                Err(TryLockError::WouldBlock) => {
                    let now = Instant::now();
                    if now >= deadline {
                        return Err(Error::Service {
                            code: DICTATION_BUSY,
                            message: format!(
                                "Another dictation operation is updating {}",
                                self.root.display()
                            ),
                        });
                    }
                    std::thread::sleep(LOCK_POLL.min(deadline - now));
                }
                Err(TryLockError::Error(error)) => return Err(Error::io_at(&path, error)),
            }
        }
    }

    fn save(&self, entries: &[DictationEntry]) -> Result<()> {
        let path = self.root.join(RECENTS);
        write_private(&path, &fsutil::json_bytes(&path, entries)?)
    }

    fn recents_temps(&self) -> Result<Vec<PathBuf>> {
        // Every writer holds the same lock, so recognized temps are abandoned.
        matching_files(&self.root, |name| {
            name.to_str()
                .and_then(fsutil::atomic_temp_target)
                .is_some_and(|(target, _)| target == RECENTS)
        })
    }

    fn audio_files(&self, matches: impl Fn(&OsStr) -> bool) -> Result<Vec<PathBuf>> {
        matching_files(&self.root.join(AUDIO), matches)
    }

    fn sweep_files(&self, entries: &[DictationEntry]) -> Result<Vec<PathBuf>> {
        let kept: HashSet<_> = entries
            .iter()
            .filter_map(|e| e.audio_file.as_deref())
            .collect();
        let mut cleanup = self.audio_files(|name| {
            name.to_str().is_some_and(|name| {
                (is_audio_name(name) && !kept.contains(name))
                    || fsutil::atomic_temp_target(name)
                        .is_some_and(|(target, _)| is_audio_name(target))
            })
        })?;
        cleanup.extend(self.recents_temps()?);
        Ok(cleanup)
    }

    fn delete_files(&self, paths: Vec<PathBuf>) -> Result<usize> {
        // The snapshot is already published. A failed or interrupted unlink
        // leaves an orphan the next sweep can retry.
        if paths.is_empty() {
            return Ok(0);
        }
        let root = std::path::absolute(&self.root).map_err(|e| Error::io_at(&self.root, e))?;
        let data_dir = root.parent().expect("dictation root has a parent");
        let Some(store) = StoreRoot::open(data_dir)? else {
            return Ok(0);
        };
        let mut removed = 0;
        for path in paths {
            let absolute = root.join(path.strip_prefix(&self.root).expect("file is in dictation"));
            removed += usize::from(store.remove_regular_file(&absolute)?);
        }
        Ok(removed)
    }
}

fn read_entries(reader: impl io::Read, path: &Path) -> Result<Vec<DictationEntry>> {
    let entries: Vec<DictationEntry> = serde_json::from_reader(reader).map_err(|error| {
        if error.is_io() {
            // A failed read says nothing about the file: it is not damaged.
            Error::io_at(path, error.into())
        } else {
            Error::Schema(format!("{}: {error}", path.display()))
        }
    })?;
    let mut ids = HashSet::new();
    for entry in &entries {
        entry.validate().map_err(|error| match error {
            Error::Schema(_) => error,
            other => Error::Schema(format!("{}: {other}", path.display())),
        })?;
        if !ids.insert(&entry.id) {
            return Err(Error::Schema("Duplicate dictation ID in Recents".into()));
        }
    }
    Ok(entries)
}

fn is_audio_name(name: &str) -> bool {
    name.strip_suffix(".wav")
        .is_some_and(|id| DictationId::parse(id).is_ok())
}

fn retention_expiry(
    created_at: DateTime<FixedOffset>,
    keep_audio: DictationAudioRetention,
) -> Result<Option<DateTime<FixedOffset>>> {
    keep_audio
        .duration()
        .map(|duration| {
            created_at.checked_add_signed(duration).ok_or_else(|| {
                Error::InvalidInput("Dictation audio expiration is out of range".into())
            })
        })
        .transpose()
}

fn create_private_dir(path: &Path) -> Result<()> {
    let builder = {
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt as _;
            let mut builder = fs::DirBuilder::new();
            builder.mode(0o700);
            builder
        }
        #[cfg(not(unix))]
        {
            fs::DirBuilder::new()
        }
    };
    match builder.create(path) {
        Ok(()) => {
            let parent = path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            fsutil::sync_dir(parent)
        }
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {
            check_path(path, fs::Metadata::is_dir)?;
            #[cfg(unix)]
            fsutil::make_private_dir(path).map_err(|e| Error::io_at(path, e))?;
            Ok(())
        }
        Err(error) => Err(Error::io_at(path, error)),
    }
}

fn is_symlink_or_reparse(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        if meta.file_attributes() & 0x400 != 0 {
            return true;
        }
    }
    meta.is_symlink()
}

fn matches_kind(meta: &fs::Metadata, accepts: fn(&fs::Metadata) -> bool) -> bool {
    !is_symlink_or_reparse(meta) && accepts(meta)
}

fn check_path(path: &Path, accepts: fn(&fs::Metadata) -> bool) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) if matches_kind(&meta, accepts) => Ok(true),
        Ok(_) => Err(Error::InvalidInput(format!(
            "Unexpected file type at {}",
            path.display()
        ))),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(Error::io_at(path, error)),
    }
}

fn open_regular(path: &Path, options: &mut OpenOptions) -> Result<Option<File>> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(Error::io_at(path, error)),
    };
    let meta = file.metadata().map_err(|error| Error::io_at(path, error))?;
    if !matches_kind(&meta, fs::Metadata::is_file) {
        return Err(Error::InvalidInput(format!(
            "Expected a regular file at {}",
            path.display()
        )));
    }
    Ok(Some(file))
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    check_path(path, fs::Metadata::is_file)?;
    fsutil::write_atomic_checked_with_mode(path, bytes, Some(PRIVATE_FILE_MODE), || {
        check_path(path, fs::Metadata::is_file)
    })
}

fn matching_files(dir: &Path, matches: impl Fn(&OsStr) -> bool) -> Result<Vec<PathBuf>> {
    if !check_path(dir, fs::Metadata::is_dir)? {
        return Ok(Vec::new());
    }
    let mut paths = Vec::new();
    for entry in fs::read_dir(dir).map_err(|error| Error::io_at(dir, error))? {
        let entry = entry.map_err(|error| Error::io_at(dir, error))?;
        let path = entry.path();
        if matches(&entry.file_name()) && check_path(&path, fs::Metadata::is_file)? {
            paths.push(path);
        }
    }
    Ok(paths)
}

fn strip_pause_markers(mut suffix: &str) -> &str {
    loop {
        if let Some(rest) = suffix.strip_prefix("...") {
            suffix = rest;
        } else if let Some(rest) = suffix.strip_prefix(['…', ',', ';', ':', '-', '–', '—']) {
            suffix = rest;
        } else {
            return suffix;
        }
    }
}

fn is_closing_punct(c: char) -> bool {
    matches!(c, '"' | '\'' | '”' | '’' | '»' | ')' | ']' | '}')
}

fn update_sentence_end(current: bool, appended: &str) -> bool {
    let trimmed = appended.trim_end_matches(is_closing_punct);
    if trimmed.is_empty() {
        current
    } else {
        trimmed.ends_with(['!', '?']) || (trimmed.ends_with('.') && !trimmed.ends_with("..."))
    }
}

/// Remove spoken fillers and likely stutters. Pass the language used by
/// the recognizer, or `None` if it is unknown or varies across the text.
pub fn clean_dictation_text(text: &str, language: Option<&str>) -> String {
    clean_before_spelling(text, language, None)
}

fn clean_before_spelling(
    text: &str,
    language: Option<&str>,
    mut initials: Option<&mut Vec<usize>>,
) -> String {
    let language = language
        .and_then(|tag| tag.split('-').next())
        .map(str::to_ascii_lowercase);
    let mut out = String::with_capacity(text.len());
    for (n, line) in text.split('\n').enumerate() {
        if n > 0 {
            out.push('\n');
        }
        out.push_str(&clean_dictation_line(
            line,
            language.as_deref(),
            out.len(),
            initials.as_deref_mut(),
        ));
    }
    out
}

fn clean_dictation_line(
    text: &str,
    language: Option<&str>,
    base: usize,
    mut initials: Option<&mut Vec<usize>>,
) -> String {
    let is_word = |c: char| c.is_alphanumeric() || is_combining_mark(c);
    let word_key = |word: &str| word.nfc().collect::<String>().to_lowercase();
    let mut cleaned = String::with_capacity(text.len());
    let mut previous: Option<(String, bool)> = None;
    let mut restart = false;
    let mut capitalize = true;
    let mut sentence_end = false;

    let mut chunks = text.split_whitespace().peekable();
    while let Some(chunk) = chunks.next() {
        let rest = chunk.trim_start_matches(|c| !is_word(c));
        let word = rest.trim_end_matches(|c| !is_word(c));
        let prefix = &chunk[..chunk.len() - rest.len()];
        let suffix = &rest[word.len()..];
        if word.is_empty() {
            if cleaned.is_empty()
                && matches!(chunk, "," | ";" | ":" | "-" | "–" | "—" | "..." | "…")
            {
                continue;
            }
            if chunk == "," && cleaned.ends_with(',') {
                continue;
            }
        }

        let lower = word_key(word);
        let filler = match language {
            // Even English decodes can contain a Portuguese article or a
            // German preposition. Require a pause or a restart ("go um go").
            Some("en") if lower == "um" => {
                let next = chunks.peek().copied();
                let pause =
                    |s: &str| s.starts_with([',', ';', ':', '.', '…', '!', '?', '-', '–', '—']);
                pause(suffix)
                    || suffix.starts_with(is_closing_punct)
                    || next.is_some_and(pause)
                    || (next.is_none() && cleaned.is_empty())
                    || previous.as_ref().is_some_and(|(prev, _)| {
                        next.is_some_and(|s| word_key(s.trim_end_matches(|c| !is_word(c))) == *prev)
                    })
            }
            Some("en") => matches!(lower.as_str(), "uh" | "erm" | "hmm"),
            Some("pt") => {
                matches!(lower.as_str(), "hum" | "ãh")
                    || (lower == "é" && (suffix.starts_with("...") || suffix.starts_with('…')))
            }
            Some("fr") => matches!(lower.as_str(), "euh" | "hum"),
            None => matches!(lower.as_str(), "uh" | "erm" | "euh" | "ãh"),
            Some(_) => false,
        };
        if filler && prefix.is_empty() {
            if !cleaned.is_empty() {
                let kept_suffix = strip_pause_markers(suffix);
                if !kept_suffix.is_empty() {
                    if kept_suffix.starts_with(['.', '!', '?']) {
                        while cleaned.ends_with([',', ';']) {
                            cleaned.pop();
                        }
                    }
                    cleaned.push_str(kept_suffix);
                    sentence_end = update_sentence_end(sentence_end, kept_suffix);
                    previous = None;
                    if sentence_end {
                        capitalize = true;
                    }
                }
            }
            // A discarded comma or ellipsis can also separate a restart.
            // Retained punctuation has already cleared the previous word.
            restart = previous.is_some();
            continue;
        }

        let single_word =
            !word.is_empty() && word.chars().all(is_word) && !word.chars().any(char::is_numeric);
        let is_title_case = word.chars().next().is_some_and(char::is_uppercase)
            && word.chars().skip(1).any(char::is_lowercase);
        // Most repetitions can be intentional, including emphasis ("muito
        // muito") and grammatical pairs ("that that", "nous nous").
        let stutter = (restart && !matches!(lower.as_str(), "that" | "had" | "nous" | "vous"))
            || matches!(
                (language, lower.as_str()),
                (Some("en"), "the" | "i") | (Some("pt"), "eu") | (Some("fr"), "je")
            );
        restart = false;
        let same_word = previous
            .as_ref()
            .is_some_and(|(prev, prev_title)| prev == &lower && !(is_title_case && *prev_title));
        if single_word && prefix.is_empty() && stutter && same_word {
            cleaned.push_str(suffix);
            sentence_end = update_sentence_end(sentence_end, suffix);
        } else {
            if !cleaned.is_empty()
                && !chunk.starts_with([',', '.', '!', '?', ':', ';', ')', ']', '}', '”', '»', '…'])
                && !cleaned.ends_with(['(', '[', '{', '“', '«'])
            {
                cleaned.push(' ');
            }
            cleaned.push_str(prefix);
            if capitalize
                && !word.chars().any(char::is_uppercase)
                && let Some(first) = word.chars().next()
            {
                if let Some(positions) = initials.as_deref_mut() {
                    // Plain dictation matches the recognizer's case first.
                    positions.push(base + cleaned.len());
                    cleaned.push_str(word);
                } else {
                    cleaned.extend(first.to_uppercase());
                    cleaned.push_str(&word[first.len_utf8()..]);
                }
            } else {
                cleaned.push_str(word);
            }
            cleaned.push_str(suffix);
            sentence_end = update_sentence_end(sentence_end, prefix);
            sentence_end = update_sentence_end(sentence_end, word);
            sentence_end = update_sentence_end(sentence_end, suffix);
        }
        if !word.is_empty() {
            capitalize = false;
        }
        if sentence_end {
            capitalize = true;
        }
        previous = (single_word && prefix.is_empty() && suffix.is_empty())
            .then_some((lower, is_title_case));
    }
    cleaned
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    fn now() -> DateTime<FixedOffset> {
        DateTime::parse_from_rfc3339("2026-12-01T12:00:00+01:00").unwrap()
    }

    /// Saves the policy, as Settings does.
    fn policy(store: &DictationStore, max: u16, keep: DictationAudioRetention) -> &DictationStore {
        Config::update(store.data_dir(), |config| {
            config.dictation.history_max = max;
            config.dictation.keep_audio = keep;
            Ok(())
        })
        .unwrap();
        store
    }

    fn entry(created_at: DateTime<FixedOffset>) -> DictationEntry {
        DictationEntry {
            schema_version: DictationEntry::SCHEMA_VERSION,
            id: DictationId::generate(),
            created_at,
            target_app: None,
            text: "Synthetic test.".into(),
            original_text: None,
            source_language: Some("en".into()),
            target_language: None,
            ai_rewritten: false,
            stage: None,
            audio_file: None,
            audio_expires_at: None,
            rewrite_review: None,
            audio_sha256: None,
            outcome: DictationDeliveryRecord::Pasted,
        }
    }

    #[test]
    fn last_delivered_requires_a_finished_shortcut_inside_the_current_cap() {
        let mut delivered = entry(now());
        delivered.stage = Some(DictationStage::Finished);
        delivered.target_app = Some("Example Editor".into());
        let mut newer = delivered.clone();
        newer.id = DictationId::generate();
        let last = |candidate: &DictationEntry| {
            DictationEntry::last_delivered(&[candidate.clone(), delivered.clone()], 5)
                .unwrap()
                .id
                .clone()
        };
        assert_eq!(last(&newer), newer.id);
        newer.outcome = DictationDeliveryRecord::Copied {
            reason: Some("copy_only".into()),
        };
        assert_eq!(last(&newer), newer.id);
        for target in [
            None,
            Some(TEST_TARGET),
            Some(" "),
            Some("broscribe-app"),
            Some("BroScribe-App.EXE"),
            Some("Unknown app"),
            Some("Process 4242"),
        ] {
            newer.target_app = target.map(str::to_owned);
            assert_eq!(last(&newer), delivered.id, "{target:?}");
        }
        newer.target_app.clone_from(&delivered.target_app);
        for reason in ["internal_target", "target_unknown"] {
            newer.outcome = DictationDeliveryRecord::Copied {
                reason: Some(reason.into()),
            };
            assert_eq!(last(&newer), delivered.id);
        }
        newer.outcome = DictationDeliveryRecord::Pasted;
        newer.stage = None;
        assert_eq!(last(&newer), delivered.id);
        newer.outcome = DictationDeliveryRecord::SavedOnly {
            reason: Some("Interrupted".into()),
        };
        newer.stage = Some(DictationStage::Finished);
        assert_eq!(last(&newer), delivered.id);
        let mut rows = vec![newer; 5];
        rows.push(delivered);
        assert!(DictationEntry::last_delivered(&rows, 5).is_none());
    }

    #[test]
    fn retry_confirms_one_step_without_reordering_or_replacing_a_newer_result() {
        let dir = tempfile::tempdir().unwrap();
        let store = DictationStore::new(dir.path());
        let mut input = entry(now());
        input.original_text = Some(input.text.clone());
        input.stage = Some(DictationStage::AwaitingTranslation {
            target_language: "fr".into(),
            rewrite_after: true,
        });
        input.outcome = DictationDeliveryRecord::SavedOnly {
            reason: Some("Interrupted".into()),
        };
        let id = input.id.clone();
        store.append(input.clone(), None, now()).unwrap();
        let first = store.preview_retry(&input, "Essai.").unwrap();
        let mut second = store.preview_retry(&input, "Test.").unwrap();
        second.after = "Edited.".into();
        assert!(store.apply_retry(&id, &second).is_err());
        second.after = "Test.".into();
        let newer = store.append(entry(now()), None, now()).unwrap();
        assert_eq!(store.get(&id).unwrap(), Some(input.clone()));
        let translated = store.apply_retry(&id, &first).unwrap();
        assert_eq!(translated.stage, Some(DictationStage::AwaitingRewrite));
        assert_eq!(translated.target_language.as_deref(), Some("fr"));
        assert_eq!(translated.text, "Essai.");
        assert!(store.apply_retry(&id, &second).is_err());
        assert!(store.preview_retry(&input, "Late.").is_err());
        let rewrite = store.preview_retry(&translated, "Un essai.").unwrap();
        let saved = store.apply_retry(&id, &rewrite).unwrap();
        assert_eq!(saved.stage, Some(DictationStage::Finished));
        assert!(saved.ai_rewritten);
        assert_eq!(saved.text, rewrite.after);
        assert_eq!(saved.original_text, Some(input.text));
        assert!(store.retry_input(&id).is_err());
        assert_eq!(store.list().unwrap(), vec![newer, saved]);
    }

    #[test]
    fn retry_never_labels_cleaned_or_translated_text_as_the_missing_original() {
        let dir = tempfile::tempdir().unwrap();
        let store = DictationStore::new(dir.path());
        let mut input = entry(now());
        input.stage = Some(DictationStage::AwaitingRewrite);
        input.outcome = DictationDeliveryRecord::SavedOnly {
            reason: Some("Interrupted".into()),
        };
        for language in [None, Some("fr".into())] {
            input.id = DictationId::generate();
            input.target_language = language;
            store.append(input.clone(), None, now()).unwrap();
            let rewrite = store.preview_retry(&input, "Rewritten.").unwrap();
            let saved = store.apply_retry(&input.id, &rewrite).unwrap();
            assert!(saved.original_text.is_none());
        }
    }

    #[test]
    fn retry_respects_removal_and_a_lower_cap_before_the_next_sweep() {
        let dir = tempfile::tempdir().unwrap();
        let store = DictationStore::new(dir.path());
        let mut input = entry(now());
        input.stage = Some(DictationStage::AwaitingRewrite);
        input.outcome = DictationDeliveryRecord::SavedOnly {
            reason: Some("Interrupted".into()),
        };
        store.append(input.clone(), None, now()).unwrap();
        let preview = store.preview_retry(&input, "Rewritten.").unwrap();
        for stage in [
            None,
            Some(DictationStage::Preview),
            Some(DictationStage::Finished),
            None,
            None,
        ] {
            let mut other = entry(now());
            other.stage = stage;
            other.outcome = input.outcome.clone();
            let other = store.append(other, None, now()).unwrap();
            assert!(store.retry_input(&other.id).is_err());
        }
        policy(&store, 5, DictationAudioRetention::Never);
        assert!(store.get(&input.id).unwrap().is_some());
        assert!(store.check_retry_input(&input).is_err());
        assert!(store.apply_retry(&input.id, &preview).is_err());
        policy(&store, 10, DictationAudioRetention::Never);
        assert!(store.remove(&input.id).unwrap());
        assert!(matches!(
            store.retry_input(&input.id),
            Err(Error::NotFound(_))
        ));
        assert!(store.preview_retry(&input, "Late.").is_err());
        assert!(store.apply_retry(&input.id, &preview).is_err());
        assert!(store.get(&input.id).unwrap().is_none());
    }

    #[test]
    fn replay_binds_the_audio_and_rechecks_retention_before_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let store = DictationStore::new(dir.path());
        let today = crate::schema::now();
        policy(&store, 5, DictationAudioRetention::Days3);
        let mut wav = crate::audio::float_wav_header(4, 16_000).to_vec();
        wav.extend_from_slice(&0.25f32.to_le_bytes());
        let mut input = entry(today);
        input.text = "Literal.".into();
        input.outcome = DictationDeliveryRecord::SavedOnly { reason: None };
        input.ai_rewritten = true;
        input.target_language = Some("fr".into());
        input.original_text = Some("Original.".into());
        input.stage = Some(DictationStage::Finished);
        let saved = store.append(input, Some(&wav), today).unwrap();
        let id = &saved.id;
        let path = store.audio_path(&saved).unwrap().unwrap();
        let mut preview = store
            .preview_recognition(id, "Literal.", Some("pt".into()))
            .unwrap();
        assert_eq!(store.get(id).unwrap().as_ref(), Some(&saved));
        fs::write(&path, &wav[..47]).unwrap();
        assert!(
            !store
                .replay_candidates(std::slice::from_ref(&saved))
                .contains(id)
        );
        assert!(store.recording(id).is_err());
        let mut swapped = wav.clone();
        swapped[47] ^= 128;
        fs::write(&path, swapped).unwrap();
        assert!(store.apply_retry(id, &preview).is_err());
        fs::write(&path, wav).unwrap();
        policy(&store, 5, DictationAudioRetention::Never);
        assert!(store.apply_retry(id, &preview).is_err());
        policy(&store, 5, DictationAudioRetention::Days3);
        preview.after.push('!');
        assert!(store.apply_retry(id, &preview).is_err());
        preview.after.pop();
        let updated = store.apply_retry(id, &preview).unwrap();
        store
            .record_delivery(id, DictationDeliveryRecord::Pasted)
            .unwrap();
        assert_eq!(store.get(id).unwrap().unwrap(), updated);
        assert_eq!(updated.created_at, saved.created_at);
        assert_eq!(updated.audio_expires_at, saved.audio_expires_at);
        assert_eq!(updated.original_text, saved.original_text);
        assert_eq!(updated.source_language.as_deref(), Some("pt"));
        assert!(!updated.ai_rewritten && updated.target_language.is_none());
        assert_eq!(updated.text, "Literal.");
        let again = store.preview_recognition(id, "Second.", None).unwrap();
        store.remove(id).unwrap();
        assert!(store.apply_retry(id, &again).is_err());
        assert!(store.list().unwrap().is_empty());
    }

    #[test]
    fn replay_rejects_expired_or_malformed_recordings_before_the_next_sweep() {
        let dir = tempfile::tempdir().unwrap();
        let store = DictationStore::new(dir.path());
        policy(&store, 5, DictationAudioRetention::Days3);
        let today = crate::schema::now();
        for (age, rate, sample) in [(4, 16_000, 0.1f32), (0, 8_000, 0.1), (0, 16_000, f32::NAN)] {
            let when = today - Duration::days(age);
            let mut wav = crate::audio::float_wav_header(4, rate).to_vec();
            wav.extend_from_slice(&sample.to_le_bytes());
            let saved = store.append(entry(when), Some(&wav), when).unwrap();
            assert!(store.audio_path(&saved).unwrap().is_some());
            assert!(store.recording(&saved.id).is_err());
        }
    }

    #[test]
    fn late_delivery_updates_only_a_still_saved_dictation() {
        let dir = tempfile::tempdir().unwrap();
        let store = DictationStore::new(dir.path());
        let mut e = entry(now());
        e.outcome = DictationDeliveryRecord::SavedOnly { reason: None };
        let id = e.id.clone();
        store.append(e, None, now()).unwrap();
        store
            .record_delivery(&id, DictationDeliveryRecord::Pasted)
            .unwrap();
        assert_eq!(
            store.get(&id).unwrap().unwrap().outcome,
            DictationDeliveryRecord::Pasted
        );
        store.remove(&id).unwrap();
        store
            .record_delivery(&id, DictationDeliveryRecord::Pasted)
            .unwrap();
        assert!(store.get(&id).unwrap().is_none());
    }

    #[test]
    fn empty_store_reads_without_creating_files_and_ids_are_strict() {
        let dir = tempfile::tempdir().unwrap();
        let store = DictationStore::new(dir.path());
        assert!(store.list().unwrap().is_empty());
        assert_eq!(store.recents_count().unwrap(), 0);
        assert_eq!(store.clear().unwrap(), 0);
        assert_eq!(
            policy(&store, 10, DictationAudioRetention::Never)
                .sweep(now())
                .unwrap(),
            0
        );
        assert!(!store.root.exists());

        let id = DictationId::generate();
        assert_eq!(DictationId::parse(id.as_str()).unwrap(), id);
        for bad in [
            "../d-0123456789abcdef",
            "d-0123456789ABCDEf",
            "d-0123456789abcdeg",
            "d-01234",
            "d-0123456789abcdef/",
        ] {
            assert!(DictationId::parse(bad).is_err(), "{bad}");
        }
        assert!(serde_json::from_str::<DictationId>(r#""d-0123456789ABCDEf""#).is_err());

        std::fs::create_dir_all(&store.root).unwrap();
        std::fs::write(store.root.join(RECENTS), br#"[{"text":"incomplete"}]"#).unwrap();
        assert!(matches!(store.recents_count(), Err(Error::Schema(_))));
        std::fs::write(store.root.join(RECENTS), b"{not json").unwrap();
        assert!(matches!(store.recents_count(), Err(Error::Schema(_))));
    }

    #[test]
    fn append_caps_recents_and_sweep_tightens_retention_from_creation() {
        let dir = tempfile::tempdir().unwrap();
        let store = DictationStore::new(dir.path());
        let now = now();
        let mut saved = Vec::new();
        for minute in 0..6 {
            let created = now + Duration::minutes(minute);
            saved.push(
                policy(&store, 5, DictationAudioRetention::Weeks2)
                    .append(entry(created), Some(b"synthetic audio"), created)
                    .unwrap(),
            );
        }
        let entries = store.list().unwrap();
        assert_eq!(store.recents_count().unwrap(), 5);
        assert_eq!(
            entries,
            saved[1..].iter().rev().cloned().collect::<Vec<_>>()
        );
        assert!(store.audio_path(&saved[0]).unwrap().is_none());
        assert_eq!(store.get(&saved[3].id).unwrap(), Some(saved[3].clone()));

        let three_days = now + Duration::days(3);
        assert_eq!(
            policy(&store, 5, DictationAudioRetention::Days3)
                .sweep(three_days)
                .unwrap(),
            0
        );
        let newest = store.get(&saved[5].id).unwrap().unwrap();
        assert_eq!(
            newest.audio_expires_at,
            Some(three_days + Duration::minutes(5))
        );
        assert_eq!(
            policy(&store, 5, DictationAudioRetention::Weeks2)
                .sweep(three_days + Duration::minutes(5))
                .unwrap(),
            5
        );
        assert!(store.list().unwrap().iter().all(|e| e.audio_file.is_none()));
    }

    #[test]
    fn future_creation_cannot_extend_audio_retention_after_clock_changes() {
        let dir = tempfile::tempdir().unwrap();
        let store = DictationStore::new(dir.path());
        let today = now();
        let future = today + Duration::days(30);
        let saved = policy(&store, 5, DictationAudioRetention::Weeks2)
            .append(entry(future), Some(b"synthetic audio"), today)
            .unwrap();
        assert_eq!(saved.created_at, future);
        assert_eq!(saved.audio_expires_at, Some(today + Duration::days(14)));

        // A clock correction also bounds existing files, without moving that
        // deadline forward on later sweeps or changing the displayed date.
        let corrected = today - Duration::days(1);
        policy(&store, 5, DictationAudioRetention::Days3)
            .prune_retained(corrected)
            .unwrap();
        let deadline = corrected + Duration::days(3);
        assert_eq!(
            store.get(&saved.id).unwrap().unwrap().audio_expires_at,
            Some(deadline)
        );
        policy(&store, 5, DictationAudioRetention::Weeks2)
            .sweep(deadline)
            .unwrap();
        let expired = store.get(&saved.id).unwrap().unwrap();
        assert!(expired.audio_file.is_none());
        assert_eq!(expired.created_at, future);
        assert!(store.audio_path(&saved).unwrap().is_none());
    }

    #[test]
    fn prune_retained_trims_recents_and_audio_but_never_scratch_wavs() {
        let dir = tempfile::tempdir().unwrap();
        let store = DictationStore::new(dir.path());
        let mut saved = Vec::new();
        for minutes in 0..7 {
            let at = now() + Duration::minutes(minutes);
            saved.push(
                policy(&store, 10, DictationAudioRetention::Days3)
                    .append(entry(at), Some(b"RIFF synthetic"), at)
                    .unwrap(),
            );
        }
        let scratch = store.root.join(".scratch-1234abcdef123456.wav");
        fs::write(&scratch, b"in-flight capture").unwrap();
        let later = now() + Duration::days(4);
        // Five entries kept; all kept audio has expired.
        let removed = policy(&store, 5, DictationAudioRetention::Days3)
            .prune_retained(later)
            .unwrap();
        assert_eq!(removed, 7);
        let kept = store.list().unwrap();
        assert_eq!(kept.len(), 5);
        assert_eq!(kept[0].id, saved[6].id);
        assert!(kept.iter().all(|e| e.audio_file.is_none()));
        assert!(scratch.exists(), "an active capture's scratch WAV survives");
        assert_eq!(
            fs::read(&scratch).unwrap(),
            b"in-flight capture",
            "and is left untouched"
        );
    }

    /// A store with `count` saved dictations, each with kept audio.
    fn with_audio(dir: &Path, count: usize) -> (DictationStore, Vec<DictationEntry>) {
        let store = DictationStore::new(dir);
        policy(&store, 10, DictationAudioRetention::Months3);
        for _ in 0..count {
            store
                .append(entry(now()), Some(b"RIFF synthetic"), now())
                .unwrap();
        }
        let entries = store.list().unwrap();
        (store, entries)
    }

    /// `set_retention` without confirmation, as the terminal asks first.
    fn ask(store: &DictationStore, max: u16, keep: DictationAudioRetention) -> RetentionChange {
        store
            .set_retention(now(), false, |config| {
                config.history_max = max;
                config.keep_audio = keep;
                Ok(())
            })
            .unwrap()
    }

    #[test]
    fn a_retention_change_counts_the_history_it_would_cut_not_an_earlier_one() {
        let dir = tempfile::tempdir().unwrap();
        let (store, five) = with_audio(dir.path(), 5);
        let guard = store.lock().unwrap();
        std::thread::scope(|scope| {
            let change = scope.spawn(|| ask(&store, 5, DictationAudioRetention::Months3));
            // The change holds the settings and waits for the history.
            let lock = dir.path().join(crate::config::CONFIG_LOCK_FILE);
            let held = || File::open(&lock).unwrap().try_lock().is_err();
            while !held() {
                std::thread::sleep(LOCK_POLL);
            }
            let mut six = five.clone();
            six.insert(0, entry(now()));
            store.save(&six).unwrap();
            drop(guard);
            assert!(matches!(
                change.join().unwrap(),
                RetentionChange::Unconfirmed(_, Some((1, 1)))
            ));
        });
        assert_eq!(store.list().unwrap().len(), 6);
        assert_eq!(store.policy().unwrap().history_max, 10);
    }

    #[test]
    fn a_dictation_saved_after_audio_was_turned_off_keeps_no_audio() {
        let dir = tempfile::tempdir().unwrap();
        let (store, _) = with_audio(dir.path(), 0);
        let guard = store.lock().unwrap();
        std::thread::scope(|scope| {
            let saved = scope.spawn(|| store.append(entry(now()), Some(b"RIFF synthetic"), now()));
            std::thread::sleep(LOCK_POLL * 4);
            policy(&store, 10, DictationAudioRetention::Never);
            drop(guard);
            assert_eq!(saved.join().unwrap().unwrap().audio_file, None);
        });
    }

    #[test]
    fn a_retention_change_counts_the_audio_files_it_would_delete() {
        let dir = tempfile::tempdir().unwrap();
        let (store, entries) = with_audio(dir.path(), 2);
        let keep = DictationAudioRetention::Months3;
        // Already gone: a dictation still names it, but nothing is deleted.
        let path = |entry| store.audio_path(entry).unwrap().unwrap();
        fs::remove_file(path(&entries[0])).unwrap();
        // The sweep deletes audio no dictation names.
        let orphan = path(&entries[1]).with_file_name(DictationId::generate().audio_name());
        fs::write(&orphan, b"RIFF synthetic").unwrap();
        let removes = |change| match change {
            RetentionChange::Unconfirmed(_, removes) => removes,
            saved => panic!("{saved:?}"),
        };
        assert_eq!(removes(ask(&store, 25, keep)), Some((0, 1)));
        assert!(orphan.exists());
        let never = DictationAudioRetention::Never;
        assert_eq!(removes(ask(&store, 25, never)), Some((0, 2)));
        // Something else under an audio name cannot be deleted: not known.
        fs::remove_file(&orphan).unwrap();
        fs::create_dir(&orphan).unwrap();
        assert_eq!(removes(ask(&store, 25, keep)), None);
        assert_eq!(store.policy().unwrap().history_max, 10);
    }

    #[test]
    fn a_read_that_fails_halfway_is_not_a_damaged_history() {
        struct Fails(&'static [u8]);
        impl io::Read for Fails {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                match self.0.read(buf) {
                    Ok(0) => Err(ErrorKind::TimedOut.into()),
                    read => read,
                }
            }
        }
        let path = Path::new(RECENTS);
        let read = |reader: &mut dyn io::Read| read_entries(reader, path).unwrap_err();
        assert!(matches!(read(&mut Fails(b"[{\"text\":")), Error::Io { .. }));
        assert!(matches!(read(&mut &b"[{\"text\":"[..]), Error::Schema(_)));
    }

    #[test]
    fn clearing_a_damaged_history_keeps_one_that_can_be_read_again() {
        let dir = tempfile::tempdir().unwrap();
        let (store, entries) = with_audio(dir.path(), 1);
        assert!(!store.clear_damaged().unwrap());
        assert_eq!(store.list().unwrap(), entries);
        let audio = store.audio_path(&entries[0]).unwrap().unwrap();
        fs::write(store.root.join(RECENTS), b"[{").unwrap();
        assert!(store.clear_damaged().unwrap());
        assert!(store.list().unwrap().is_empty());
        assert!(!audio.exists());
    }

    #[test]
    fn a_clear_whose_empty_list_is_in_place_goes_on_to_delete_the_audio() {
        let dir = tempfile::tempdir().unwrap();
        let (store, entries) = with_audio(dir.path(), 1);
        let audio = store.audio_path(&entries[0]).unwrap().unwrap();
        fsutil::fail_next_dir_sync_for(Some(RECENTS));
        assert_eq!(store.clear().unwrap(), 1);
        assert!(store.list().unwrap().is_empty());
        assert!(!audio.exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_clear_that_leaves_audio_says_so_and_a_cleanup_finishes_it() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let (store, entries) = with_audio(dir.path(), 6);
        let saved = fs::read(store.root.join(RECENTS)).unwrap();
        let audio = store.audio_path(&entries[0]).unwrap().unwrap();
        let orphan = audio.with_file_name(DictationId::generate().audio_name());
        fs::write(&orphan, b"RIFF synthetic").unwrap();
        let folder = |mode| {
            let permissions = fs::Permissions::from_mode(mode);
            fs::set_permissions(audio.parent().unwrap(), permissions).unwrap();
        };
        folder(0o500);
        assert_eq!(store.clear().unwrap_err().code(), DICTATION_AUDIO_LEFT);
        assert!(store.list().unwrap().is_empty());
        folder(0o700);
        // Six dictations are back, over a limit that is now five.
        fs::write(store.root.join(RECENTS), saved).unwrap();
        policy(&store, 5, DictationAudioRetention::Months3);
        assert!(orphan.exists());
        assert_eq!(store.sweep_orphans().unwrap(), 1);
        assert!(!orphan.exists());
        assert_eq!(store.list().unwrap(), entries);
        for entry in &entries {
            assert!(store.audio_path(entry).unwrap().is_some());
        }
    }

    #[test]
    fn sweeps_remove_only_owned_scratch_wavs() {
        let dir = tempfile::tempdir().unwrap();
        let store = DictationStore::new(dir.path());
        fs::create_dir(&store.root).unwrap();
        let scratch = store.root.join(".scratch-1234abcdef123456.wav");
        let foreign = store.root.join(".scratch-0234ABCDEF123456.wav");
        fs::write(&foreign, b"foreign").unwrap();
        fs::write(&scratch, b"synthetic").unwrap();
        assert_eq!(store.sweep_scratch().unwrap(), 1);
        assert!(!scratch.exists());
        fs::write(&scratch, b"synthetic").unwrap();
        assert_eq!(
            policy(&store, 10, DictationAudioRetention::Never)
                .sweep(now())
                .unwrap(),
            1
        );
        assert!(!scratch.exists());
        assert!(foreign.exists());
    }

    #[test]
    fn sweep_trims_and_removes_orphans_and_temps_and_never_clears_audio() {
        let dir = tempfile::tempdir().unwrap();
        let store = DictationStore::new(dir.path());
        let now = now();
        let mut saved = Vec::new();
        for _ in 0..6 {
            saved.push(
                policy(&store, 10, DictationAudioRetention::Days3)
                    .append(entry(now), Some(b"synthetic audio"), now)
                    .unwrap(),
            );
        }
        let orphan = store
            .root
            .join(AUDIO)
            .join(DictationId::generate().audio_name());
        fs::write(&orphan, b"test").unwrap();
        let audio_temp = store
            .root
            .join(AUDIO)
            .join(".d-0123456789abcdef.wav.tmp-42-1234abcd");
        let recents_temp = store.root.join(".recents.json.tmp-42-1234abcd");
        fs::write(&audio_temp, b"test").unwrap();
        fs::write(&recents_temp, b"test").unwrap();
        assert_eq!(
            policy(&store, 5, DictationAudioRetention::Never)
                .sweep(now)
                .unwrap(),
            9
        );
        assert!(store.get(&saved[0].id).unwrap().is_none());
        assert!(
            store
                .list()
                .unwrap()
                .iter()
                .all(|e| e.audio_file.is_none() && e.audio_expires_at.is_none())
        );
        for path in [orphan, audio_temp, recents_temp] {
            assert!(!path.exists());
        }

        let no_audio = policy(&store, 10, DictationAudioRetention::Never)
            .append(entry(now), Some(b"synthetic audio"), now)
            .unwrap();
        assert!(no_audio.audio_file.is_none());
        let kept = policy(&store, 10, DictationAudioRetention::Days3)
            .append(entry(now), Some(b"synthetic audio"), now)
            .unwrap();
        let audio = store.audio_path(&kept).unwrap().unwrap();
        assert!(store.remove(&kept.id).unwrap());
        assert!(!store.remove(&kept.id).unwrap());
        assert!(!audio.exists());
        let orphan_in_clear = store
            .root
            .join(AUDIO)
            .join(DictationId::generate().audio_name());
        fs::write(&orphan_in_clear, b"test").unwrap();
        let unrelated_file = store.root.join(AUDIO).join("stray.wav");
        let unrelated_dir = store.root.join(AUDIO).join("notes");
        fs::write(&unrelated_file, b"keep").unwrap();
        fs::create_dir(&unrelated_dir).unwrap();
        assert_eq!(store.clear().unwrap(), 6);
        assert!(!orphan_in_clear.exists());
        assert_eq!(fs::read(&unrelated_file).unwrap(), b"keep");
        assert!(unrelated_dir.is_dir());
        assert!(store.list().unwrap().is_empty());
    }

    #[test]
    fn corrupt_recents_blocks_reads_and_allows_explicit_clear_and_never_purge() {
        for (name, bytes) in [
            ("truncated", b"[{" as &[u8]),
            (
                "future_schema",
                br#"[{"schema_version":99,"id":"d-0123456789abcdef","created_at":"2026-12-01T12:00:00+01:00","target_app":null,"text":"Future.","original_text":null,"source_language":"en","target_language":null,"ai_rewritten":false,"audio_file":"d-0123456789abcdef.wav","audio_expires_at":null,"outcome":{"kind":"pasted"}}]"#,
            ),
            (
                "invalid_audio_file",
                br#"[{"schema_version":1,"id":"d-0123456789abcdef","created_at":"2026-12-01T12:00:00+01:00","target_app":null,"text":"Bad audio.","original_text":null,"source_language":"en","target_language":null,"ai_rewritten":false,"audio_file":"wrong.wav","audio_expires_at":null,"outcome":{"kind":"pasted"}}]"#,
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let store = DictationStore::new(dir.path());
            let saved = policy(&store, 10, DictationAudioRetention::Days3).append(entry(now()), Some(b"synthetic audio"), now())
                .unwrap();
            let audio = store.audio_path(&saved).unwrap().unwrap();
            let recents = store.root.join(RECENTS);
            fs::write(&recents, bytes).unwrap();

            assert!(matches!(store.list(), Err(Error::Schema(_))), "{name}");
            assert!(
                matches!(
                    policy(&store, 10, DictationAudioRetention::Never).append(entry(now()), None, now()),
                    Err(Error::Schema(_))
                ),
                "{name}"
            );
            assert!(matches!(store.remove(&saved.id), Err(Error::Schema(_))), "{name}");

            assert!(
                matches!(
                    policy(&store, 10, DictationAudioRetention::Never).sweep(now()),
                    Err(Error::Schema(_))
                ),
                "{name}"
            );
            assert!(!audio.exists(), "{name}: Never sweep purges owned audio");
            assert_eq!(
                fs::read(&recents).unwrap(),
                bytes,
                "{name}: sweep keeps corrupt file intact"
            );

            let second_audio = store.root.join(AUDIO).join(DictationId::generate().audio_name());
            fs::write(&second_audio, b"orphan").unwrap();
            let stray = store.root.join(AUDIO).join("keep.txt");
            fs::write(&stray, b"keep").unwrap();

            assert_eq!(store.clear().unwrap(), 0, "{name}");
            assert!(!second_audio.exists(), "{name}");
            assert_eq!(fs::read(&stray).unwrap(), b"keep");
            assert!(store.list().unwrap().is_empty(), "{name}");
        }
    }

    #[test]
    fn clock_rollback_preserves_newly_appended_entry_at_front() {
        let dir = tempfile::tempdir().unwrap();
        let store = DictationStore::new(dir.path());
        let base = now();
        let mut future_entries = Vec::new();
        for minute in 1..=5 {
            let created = base + Duration::minutes(minute);
            future_entries.push(
                policy(&store, 5, DictationAudioRetention::Days3)
                    .append(entry(created), Some(b"synthetic audio"), created)
                    .unwrap(),
            );
        }

        let older = base - Duration::minutes(10);
        let rolled_back = policy(&store, 5, DictationAudioRetention::Days3)
            .append(entry(older), Some(b"rollback audio"), older)
            .unwrap();
        let entries = store.list().unwrap();
        assert_eq!(entries.len(), 5);
        assert_eq!(entries[0], rolled_back);
        assert!(store.audio_path(&rolled_back).unwrap().is_some());
        assert!(store.get(&future_entries[0].id).unwrap().is_none());
        assert!(store.audio_path(&future_entries[0]).unwrap().is_none());
    }

    #[test]
    fn append_with_unreadable_settings_keeps_the_text_and_every_older_entry() {
        let dir = tempfile::tempdir().unwrap();
        let store = DictationStore::new(dir.path());
        let base = now();
        let mut prior = Vec::new();
        for minute in 0..5 {
            let ts = base + Duration::minutes(minute);
            prior.push(
                policy(&store, 5, DictationAudioRetention::Days3)
                    .append(entry(ts), Some(b"retained audio"), ts)
                    .unwrap(),
            );
        }
        let oldest_audio = store.audio_path(&prior[0]).unwrap().unwrap();
        assert!(oldest_audio.exists());

        let sixth_id = DictationId::generate();
        let mut sixth = entry(base + Duration::minutes(6));
        sixth.id = sixth_id.clone();
        sixth.audio_file = Some(sixth_id.audio_name());
        sixth.audio_expires_at = Some(base + Duration::days(3));

        fs::write(Config::path(dir.path()), "[").unwrap();
        let saved = store
            .append(sixth, Some(b"synthetic audio"), now())
            .unwrap();
        assert!(saved.audio_file.is_none());
        assert!(saved.audio_expires_at.is_none());
        let entries = store.list().unwrap();
        assert_eq!(entries.len(), 6);
        assert_eq!(entries[0].id, sixth_id);
        assert_eq!(entries.last().unwrap().id, prior[0].id);
        assert!(oldest_audio.exists());
    }

    #[test]
    fn lock_timeout_returns_dictation_busy() {
        let dir = tempfile::tempdir().unwrap();
        let store = DictationStore::new(dir.path());
        let _guard = store.lock().unwrap();
        let err = match store.lock_with_timeout(StdDuration::from_millis(30)) {
            Ok(_) => panic!("lock should time out while already held"),
            Err(err) => err,
        };
        assert!(matches!(
            err,
            Error::Service {
                code: DICTATION_BUSY,
                ..
            }
        ));
    }

    #[test]
    fn older_history_has_no_stage_and_incomplete_inputs_are_copy_only() {
        let mut item = entry(now());
        let old = serde_json::to_value(&item).unwrap();
        assert!(old.get("stage").is_none());
        assert_eq!(serde_json::from_value::<DictationEntry>(old).unwrap(), item);
        item.stage = Some(DictationStage::AwaitingTranslation {
            target_language: "fr".into(),
            rewrite_after: true,
        });
        assert!(item.validate().is_err());
        item.outcome = DictationDeliveryRecord::SavedOnly {
            reason: Some("Interrupted".into()),
        };
        item.validate().unwrap();
        item.target_language = Some("fr".into());
        assert!(item.validate().is_err());
        item.stage = Some(DictationStage::AwaitingRewrite);
        item.validate().unwrap();
        item.ai_rewritten = true;
        assert!(item.validate().is_err());
    }

    #[test]
    fn store_rejects_oversized_text_and_mismatched_audio_on_read_and_write() {
        let dir = tempfile::tempdir().unwrap();
        let store = DictationStore::new(dir.path());
        let mut bad = entry(now());
        bad.original_text = Some("é".repeat(MAX_TEXT_BYTES / 2 + 1));
        assert!(
            policy(&store, 10, DictationAudioRetention::Never)
                .append(bad.clone(), None, now())
                .is_err()
        );
        bad.original_text = None;
        for name in [
            "../outside.wav".into(),
            DictationId::generate().audio_name(),
        ] {
            bad.audio_file = Some(name);
            assert!(store.audio_path(&bad).is_err());
            assert!(
                policy(&store, 10, DictationAudioRetention::Never)
                    .append(bad.clone(), None, now())
                    .is_err()
            );
        }

        fs::create_dir(&store.root).unwrap();
        let path = store.root.join(RECENTS);
        fs::write(&path, fsutil::json_bytes(&path, &[bad]).unwrap()).unwrap();
        assert!(store.list().is_err());
    }

    #[test]
    fn concurrent_writers_keep_all_entries_and_reject_duplicate_ids() {
        let dir = tempfile::tempdir().unwrap();
        let store = DictationStore::new(dir.path());
        let now = now();
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    policy(&store, 10, DictationAudioRetention::Never)
                        .append(entry(now), None, now)
                        .unwrap()
                });
            }
        });
        let saved = store.list().unwrap();
        assert_eq!(saved.len(), 8);
        assert!(
            policy(&store, 10, DictationAudioRetention::Never)
                .append(saved[0].clone(), None, now)
                .is_err()
        );
        assert_eq!(store.list().unwrap(), saved);
    }

    #[cfg(unix)]
    #[test]
    fn private_files_and_symlinks_are_handled_at_every_store_level() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};

        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let store = DictationStore::new(dir.path());
        let save = || {
            policy(&store, 10, DictationAudioRetention::Days3).append(
                entry(now()),
                Some(b"synthetic audio"),
                now(),
            )
        };
        symlink(outside.path(), &store.root).unwrap();
        assert!(store.list().is_err());
        assert!(save().is_err());
        fs::remove_file(&store.root).unwrap();

        let saved = save().unwrap();
        let audio = store.audio_path(&saved).unwrap().unwrap();
        let audio_dir = audio.parent().unwrap();
        let lock = store.root.join(".lock");
        let recents = store.root.join(RECENTS);
        for (path, mode) in [
            (store.root.as_path(), 0o700),
            (audio_dir, 0o700),
            (lock.as_path(), 0o600),
            (recents.as_path(), 0o600),
            (audio.as_path(), 0o600),
        ] {
            assert_eq!(
                fs::metadata(path).unwrap().permissions().mode() & 0o777,
                mode
            );
        }

        let foreign = outside.path().join("foreign");
        fs::write(&foreign, b"keep").unwrap();
        for path in [&audio, &recents, &lock] {
            let backup = path.with_extension("backup");
            fs::rename(path, &backup).unwrap();
            symlink(&foreign, path).unwrap();
            assert!(save().is_err());
            fs::remove_file(path).unwrap();
            fs::rename(backup, path).unwrap();
        }
        fs::remove_file(&audio).unwrap();
        fs::remove_dir(audio_dir).unwrap();
        symlink(outside.path(), audio_dir).unwrap();
        assert!(store.audio_path(&saved).is_err());
        assert!(store.clear().is_err());
        assert_eq!(fs::read(&foreign).unwrap(), b"keep");

        let linked_root_dir = tempfile::tempdir().unwrap();
        let symlinked_data = linked_root_dir.path().join("data-link");
        symlink(outside.path(), &symlinked_data).unwrap();
        let linked_store = DictationStore::new(&symlinked_data);
        let linked_entry = policy(&linked_store, 10, DictationAudioRetention::Days3)
            .append(entry(now()), Some(b"linked"), now())
            .unwrap();
        assert_eq!(linked_store.list().unwrap(), vec![linked_entry.clone()]);
        assert!(linked_store.remove(&linked_entry.id).unwrap());

        let permissive_dir = tempfile::tempdir().unwrap();
        let permissive_store = DictationStore::new(permissive_dir.path());
        fs::create_dir(&permissive_store.root).unwrap();
        fs::set_permissions(&permissive_store.root, fs::Permissions::from_mode(0o755)).unwrap();
        let permissive_lock = permissive_store.root.join(".lock");
        fs::write(&permissive_lock, b"").unwrap();
        fs::set_permissions(&permissive_lock, fs::Permissions::from_mode(0o644)).unwrap();
        let audio_dir = permissive_store.root.join(AUDIO);
        fs::create_dir(&audio_dir).unwrap();
        fs::set_permissions(&audio_dir, fs::Permissions::from_mode(0o755)).unwrap();
        policy(&permissive_store, 10, DictationAudioRetention::Days3)
            .append(entry(now()), Some(b"tightened"), now())
            .unwrap();
        for (path, mode) in [
            (permissive_store.root.as_path(), 0o700),
            (audio_dir.as_path(), 0o700),
            (permissive_lock.as_path(), 0o600),
        ] {
            assert_eq!(
                fs::metadata(path).unwrap().permissions().mode() & 0o777,
                mode
            );
        }
    }

    #[test]
    fn append_saves_text_when_existing_audio_dir_is_unavailable_and_rejects_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let store = DictationStore::new(dir.path());
        let first = policy(&store, 10, DictationAudioRetention::Days3)
            .append(entry(now()), Some(b"retained wav"), now())
            .unwrap();
        let audio_dir = store.root.join(AUDIO);
        fs::remove_dir_all(&audio_dir).unwrap();
        fs::write(&audio_dir, b"occupied").unwrap();

        let second = policy(&store, 10, DictationAudioRetention::Days3)
            .append(entry(now()), Some(b"second wav"), now())
            .unwrap();
        assert!(second.audio_file.is_none());
        let list = store.list().unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0], second);
        assert_eq!(list[1], first);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;

            fs::remove_file(&audio_dir).unwrap();
            fs::create_dir(&audio_dir).unwrap();
            fs::set_permissions(&audio_dir, fs::Permissions::from_mode(0o000)).unwrap();
            let third = policy(&store, 10, DictationAudioRetention::Days3)
                .append(entry(now()), None, now())
                .unwrap();
            fs::set_permissions(&audio_dir, fs::Permissions::from_mode(0o700)).unwrap();
            assert_eq!(store.list().unwrap().len(), 3);
            assert_eq!(store.list().unwrap()[0], third);

            let outside = tempfile::tempdir().unwrap();
            fs::remove_dir_all(&audio_dir).unwrap();
            std::os::unix::fs::symlink(outside.path(), &audio_dir).unwrap();
            assert!(
                policy(&store, 10, DictationAudioRetention::Days3)
                    .append(entry(now()), None, now())
                    .is_err()
            );
        }
    }

    #[test]
    fn cleaner_preserves_meaning_and_numbers() {
        for (text, language, expected) in [
            ("já já eu volto", Some("pt-BR"), "Já já eu volto"),
            ("logo logo", Some("pt"), "Logo logo"),
            ("muito muito bom", Some("pt"), "Muito muito bom"),
            ("ja\u{301} já", None, "Ja\u{301} já"),
            ("eu eu quero um café", None, "Eu eu quero um café"),
            ("I said quero um café", Some("en"), "I said quero um café"),
            ("go go go. no no.", Some("en"), "Go go go. No no."),
            (
                "I know that um that works.",
                Some("en"),
                "I know that that works.",
            ),
            ("eu vou hum vou sair", Some("pt"), "Eu vou sair"),
            ("café um cafe\u{301}", Some("en"), "Café"),
            ("Wait um — yes", Some("en"), "Wait — yes"),
            ("eu vou é... vou sair", Some("pt"), "Eu vou sair"),
            ("go uh um, go", Some("en"), "Go"),
            ("the the 4 4", None, "The the 4 4"),
            ("um um dois dois", Some("pt"), "Um um dois dois"),
            (
                "um, the the answer is uh 3.14, 7 7. well, like this.",
                Some("en"),
                "The answer is 3.14, 7 7. Well, like this.",
            ),
            (
                "hum eu EU sei que é isso. é… sim, ãh é.",
                Some("pt-BR"),
                "Eu sei que é isso. Sim, é.",
            ),
            ("eu é... eu falo. é isso", Some("pt"), "Eu falo. É isso"),
            ("e\u{0301}... a\u{0303}h teste", Some("pt"), "Teste"),
            (
                "euh, je je pense que ben oui ! hum, d’accord.",
                Some("fr-FR"),
                "Je pense que ben oui! D’accord.",
            ),
            (
                "Nous nous sommes levés. Vous vous trompez.",
                Some("fr"),
                "Nous nous sommes levés. Vous vous trompez.",
            ),
            (
                "I know that that works. He had had enough.",
                Some("en"),
                "I know that that works. He had had enough.",
            ),
            (
                "Welcome to Bora Bora. I I think.",
                Some("en"),
                "Welcome to Bora Bora. I think.",
            ),
            ("uh erm euh ãh é isso", None, "É isso"),
            (
                "Tenho um plano e um café.",
                None,
                "Tenho um plano e um café.",
            ),
            (
                "Wir treffen uns um 10 Uhr.",
                None,
                "Wir treffen uns um 10 Uhr.",
            ),
            ("Ich komme um 5 Uhr.", Some("de"), "Ich komme um 5 Uhr."),
            ("I hear a low hum.", None, "I hear a low hum."),
            ("It works uh. next step", Some("en"), "It works. Next step"),
            ("I went home, um.", Some("en"), "I went home."),
            ("Are you sure uh?", Some("en"), "Are you sure?"),
            ("Great um! Thanks", Some("en"), "Great! Thanks"),
            ("He said (well um) yes.", Some("en"), "He said (well) yes."),
            ("um , hello", Some("en"), "Hello"),
            ("Hello, um , world", Some("en"), "Hello, world"),
            ("iPhone and eBay work.", Some("en"), "iPhone and eBay work."),
            ("uh, iPhone works.", Some("en"), "iPhone works."),
            (
                "First line.\n\nuh, second line.",
                Some("en"),
                "First line.\n\nSecond line.",
            ),
            (
                "hmm! well ( this ) works.",
                Some("en"),
                "Well (this) works.",
            ),
            ("  uh, um ", Some("en"), ""),
            ("Go um. Go now.", Some("en"), "Go. Go now."),
            ("go um go", Some("en"), "Go"),
            ("Wait um? wait", Some("en"), "Wait? Wait"),
            ("Hello.\" ) next", Some("en"), "Hello.\") Next"),
        ] {
            assert_eq!(clean_dictation_text(text, language), expected, "{text}");
        }
    }
}
