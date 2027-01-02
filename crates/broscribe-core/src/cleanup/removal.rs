//! The one removal operation (design.md, "Deletion and cleanup
//! invariants"): deleting a meeting, discarding a recording, retention
//! (scheduled, scoped and Delete recording) and forgetting a person all plan
//! a [`Removal`] and carry it out with [`remove`]; nothing else unlinks a
//! recording-derived or person-derived file.
//!
//! A plan lists every file the operation would remove. Each is either
//! *proven* (there, of an ordinary type, the target's by positive evidence,
//! held by no one) or carries a [`Doubt`]. A removal with any doubt removes
//! nothing and changes nothing: it records one durable [`PendingEntry`]
//! instead, with one plain reason per item and the one instruction
//! ([`ADVICE`]) that lets the next try go on. A proven removal applies the
//! record change and unlinks in the planned order. An unlink failure
//! records what is left as pending. The target is reported `deleted` only
//! when nothing listed remains.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs;
use std::io::{ErrorKind, Read as _, Seek, Write as _};
use std::path::{Component, Path, PathBuf};

#[cfg(any(test, all(debug_assertions, feature = "test-no-fsync")))]
thread_local! {
    static READ_PENDING_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static WRITE_PENDING_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static CLEAR_PENDING_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[doc(hidden)]
#[cfg(any(test, all(debug_assertions, feature = "test-no-fsync")))]
pub fn read_pending_count() -> usize {
    READ_PENDING_COUNT.get()
}

#[doc(hidden)]
#[cfg(any(test, all(debug_assertions, feature = "test-no-fsync")))]
pub fn write_pending_count() -> usize {
    WRITE_PENDING_COUNT.get()
}

#[doc(hidden)]
#[cfg(any(test, all(debug_assertions, feature = "test-no-fsync")))]
pub fn clear_pending_visits_count() -> usize {
    CLEAR_PENDING_VISITS.get()
}

#[doc(hidden)]
#[cfg(any(test, all(debug_assertions, feature = "test-no-fsync")))]
pub fn reset_pending_counters() {
    READ_PENDING_COUNT.set(0);
    WRITE_PENDING_COUNT.set(0);
    CLEAR_PENDING_VISITS.set(0);
}

use chrono::{DateTime, FixedOffset};
use serde::{Deserialize, Serialize};

use super::Planned;
use crate::{Error, MeetingId, PersonId, Result, WriteTx};

/// The code of a removal left pending ([`Removed::Pending`]).
pub const PENDING: &str = "cleanup_pending";
const RECORDING_DELETION_NEEDS_CONFIRMATION: &str = "Recording deletion needs confirmation";

/// The one instruction for a removal that needs attention.
pub const ADVICE: &str =
    "Move the listed items aside (keep them if you're unsure), then choose Try again.";
pub const DISCARD_CONFIRM_ADVICE: &str = "Choose Review discard to see the files and confirm the discard, or choose Keep recording to save it as a meeting.";
pub const LEGACY_AUDIO_LEFT_MESSAGE: &str = "This recording was created by an older version of BroScribe, so it was left in place. Delete it yourself if you no longer need it.";
pub const MEETING_LEDGER_ADVICE: &str = "Restore this meeting’s records from a backup, or delete its folder yourself. After you delete the folder, BroScribe updates the index, cleans up its playback copy automatically, and leaves learned voice samples in People.";
pub const RECORDING_LEDGER_ADVICE: &str = "Restore this meeting’s records from a backup to remove only the recording. Deleting the whole meeting folder also removes the transcript and notes. BroScribe then updates the index, cleans up its playback copy automatically, and leaves learned voice samples in People.";
pub const LEGACY_MEETING_LEDGER_ADVICE: &str = "Some files in this meeting’s folder may belong to older versions of BroScribe. Restore this meeting’s records from a backup, then choose Try again.";
pub const LEGACY_RECORDING_LEDGER_ADVICE: &str = "Some files in this meeting’s folder may belong to older versions of BroScribe. Restore the meeting’s records from a backup to remove the recording, then choose Try again.";
pub const RESTORE_LEDGER_ADVICE: &str =
    "Restore the required records to their original paths with read access, then choose Try again.";

/// The message for a request owned by another profile.
pub const OTHER_PROFILE: &str = "Started from another BroScribe profile.";
pub const DISMISS_ONLY: &str =
    "You can only dismiss this request here. Dismissing this request deletes nothing.";

/// The library file (at its root) holding every pending removal.
pub const PENDING_FILE: &str = ".cleanup-pending.json";
const DAMAGED_LIST: &str =
    "The pending removal list (.cleanup-pending.json) is damaged. See Activity for recovery steps.";

/// What a removal is for: the key of its pending entry, and what Try again
/// runs again.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", content = "id", rename_all = "snake_case")]
pub enum Target {
    /// Deleting a meeting with everything of it.
    Meeting(MeetingId),
    /// Removing a meeting's recording: retention, Delete recording.
    Recording(MeetingId),
    /// Discarding a recording session that was never saved.
    Session(String),
    /// Forgetting a person.
    Person(PersonId),
    /// Forgetting a person's voice (the person stays).
    Voice(PersonId),
    /// Removing a person's kept voice readings (retention).
    Readings(PersonId),
    /// An unreadable cache folder shared by previously deleted recordings.
    PlaybackCache,
}

impl Target {
    pub fn dismissal_consequence(&self, interrupted: bool) -> Option<&'static str> {
        if interrupted {
            Some(if matches!(self, Self::Session(_)) {
                "The starting profile loses Try again. BroScribe can try to save any surviving recording and will no longer track other leftovers."
            } else {
                "BroScribe will no longer track any leftovers from this removal. The starting profile loses Try again."
            })
        } else if matches!(self, Self::Session(_)) {
            Some("The recording will be kept and saved as a meeting.")
        } else {
            None
        }
    }

    /// `meeting:<id>`, `recording:<id>`, `session:<id>`, `person:<id>`,
    /// `voice:<id>`, `readings:<id>` or `playback-cache`.
    pub fn key(&self) -> String {
        match self {
            Self::Meeting(id) => format!("meeting:{id}"),
            Self::Recording(id) => format!("recording:{id}"),
            Self::Session(id) => format!("session:{id}"),
            Self::Person(id) => format!("person:{id}"),
            Self::Voice(id) => format!("voice:{id}"),
            Self::Readings(id) => format!("readings:{id}"),
            Self::PlaybackCache => "playback-cache".into(),
        }
    }

    /// The target a [`Self::key`] names.
    pub fn parse(key: &str) -> Result<Self> {
        let bad = || Error::InvalidInput(format!("not a cleanup target: {key}"));
        let key = key.trim();
        if key == "playback-cache" {
            return Ok(Self::PlaybackCache);
        }
        let (kind, id) = key.split_once(':').ok_or_else(bad)?;
        Ok(match kind {
            "meeting" => Self::Meeting(MeetingId::parse(id)?),
            "recording" => Self::Recording(MeetingId::parse(id)?),
            "session" if crate::lifecycle::is_session_id(id) => Self::Session(id.to_owned()),
            "person" => Self::Person(PersonId::parse(id)?),
            "voice" => Self::Voice(PersonId::parse(id)?),
            "readings" => Self::Readings(PersonId::parse(id)?),
            _ => return Err(bad()),
        })
    }

    /// The meeting it concerns, if any.
    pub fn meeting(&self) -> Option<&MeetingId> {
        match self {
            Self::Meeting(id) | Self::Recording(id) => Some(id),
            Self::Session(_)
            | Self::Person(_)
            | Self::Voice(_)
            | Self::Readings(_)
            | Self::PlaybackCache => None,
        }
    }

    /// The heading of its pending row, in words that hold whatever is left.
    pub fn heading(&self) -> &'static str {
        match self {
            Self::Meeting(_) => "Meeting deletion needs attention",
            Self::Recording(_) => "Recording deletion needs attention",
            Self::Session(_) => "Discarding a recording needs attention",
            Self::Person(_) => "Forgetting a person needs attention",
            Self::Voice(_) => "Forgetting a voice needs attention",
            Self::Readings(_) => "Removing kept voice readings needs attention",
            Self::PlaybackCache => "Playback cache cleanup needs attention",
        }
    }

    pub(crate) fn waiting_heading(&self) -> &'static str {
        match self {
            Self::Meeting(_) => "Meeting deletion waiting",
            Self::Recording(_) => "Recording deletion needs attention",
            Self::Session(_) => "Recording discard waiting",
            Self::Person(_) => "Person removal waiting",
            Self::Voice(_) => "Voice removal waiting",
            Self::Readings(_) => "Kept voice readings removal waiting",
            Self::PlaybackCache => "Playback cache cleanup waiting",
        }
    }
}

impl fmt::Display for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.key())
    }
}

/// Why an item of a removal is not proven, in plain words
/// ([`Self::words`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Doubt {
    /// It could not be looked at or read.
    Unreadable,
    /// It reads, but not as what it should be.
    Damaged,
    /// Nothing proves it belongs to what is being removed.
    OwnerUnknown,
    /// An earlier deletion named a job whose holder may still write.
    LegacyJobInUse,
    /// Background work may still use it.
    InUse,
    /// It has an unexpected file type, such as a directory at a file path.
    NotRegular,
    /// It may be the only copy of an original file.
    OnlyCopy,
    /// Removing it failed.
    NotRemoved,
    /// The record of the removal could not be updated.
    NotUpdated,
    /// Media left in place after the listed files and meeting record were gone.
    UnlistedRecording,
    /// Not removed yet: an earlier item of the same removal failed.
    Waiting,
    /// An earlier deletion named a journal that may still be recording.
    LegacyRecordingInUse,
    /// A capture is live or its final recording has not been saved.
    RecordingInUse,
    RestoreProfile,
    /// The meeting record is needed to find the other copies it owns.
    RestoreMeeting,
    /// Two or more canonical folders hold records for the same meeting.
    DuplicateMeeting,
    /// The record establishes the scope or ownership of an interrupted request.
    RestoreRemovalRecord,
    /// The original file ledger is needed to establish what can go.
    RestoreLedger,
    RestoreVoiceprints,
    Legacy,
    /// The marker was read and its remaining items were recorded.
    LegacyMarkerRead,
    /// The discard cannot prove it may remove the remaining capture.
    RetainedCapture,
    /// The capture journal was created by an older version of BroScribe and stays frozen.
    LegacyCapture,
    /// An older request needs fresh consent for the capture still on disk.
    ConfirmDiscard,
    /// The unfinished recording belongs to another profile's journal.
    OtherProfile,
}

impl Doubt {
    fn is_held(self) -> bool {
        self.is_job_held() || self.is_recording_held()
    }

    fn is_job_held(self) -> bool {
        matches!(self, Self::InUse | Self::LegacyJobInUse)
    }

    fn is_recording_held(self) -> bool {
        matches!(self, Self::RecordingInUse | Self::LegacyRecordingInUse)
    }

    pub(crate) fn is_legacy(self) -> bool {
        matches!(
            self,
            Self::Legacy
                | Self::LegacyMarkerRead
                | Self::LegacyJobInUse
                | Self::LegacyRecordingInUse
        )
    }

    pub fn words(self) -> &'static str {
        match self {
            Self::Unreadable => "couldn't be read",
            Self::Damaged => "is damaged",
            Self::OwnerUnknown => "may belong to something else",
            Self::InUse | Self::LegacyJobInUse => "may still be in use",
            Self::NotRegular => "has a file type BroScribe can't use here",
            Self::OnlyCopy => "may be the only copy of an original file",
            Self::NotRemoved => "couldn't be removed",
            Self::NotUpdated => "couldn't be updated",
            Self::UnlistedRecording => {
                "stayed in place because BroScribe has no record of creating it"
            }
            Self::Waiting => "wasn't removed yet",
            Self::RecordingInUse => "belongs to an unsaved recording",
            Self::LegacyRecordingInUse => "may still be recording",
            Self::RestoreProfile => "needs a readable person profile",
            Self::RestoreVoiceprints => "needs readable voiceprints to plan a speaker recheck",
            Self::RestoreMeeting => "needs a readable meeting record",
            Self::DuplicateMeeting => "contains a record for this same meeting",
            Self::RestoreRemovalRecord => "needs a readable removal record",
            Self::RestoreLedger => "needs readable records of the files BroScribe created",
            Self::Legacy | Self::LegacyMarkerRead => "remains from an earlier meeting deletion",
            Self::RetainedCapture => "contains a recording BroScribe left in place",
            Self::LegacyCapture => {
                "was created by an older version of BroScribe, so it was left in place"
            }
            Self::ConfirmDiscard => "needs a new discard confirmation",
            Self::OtherProfile => {
                "belongs to an unfinished recording from another BroScribe profile"
            }
        }
    }

    fn plural_words(self) -> &'static str {
        match self {
            Self::Damaged => "are damaged",
            Self::NotRegular => "have file types BroScribe can't use here",
            Self::Waiting => "weren't removed yet",
            Self::UnlistedRecording => {
                "stayed in place because BroScribe has no record of creating them"
            }
            Self::RecordingInUse => "belong to an unsaved recording",
            Self::OtherProfile => {
                "belong to an unfinished recording from another BroScribe profile"
            }
            Self::RestoreProfile => "need a readable person profile",
            Self::RestoreMeeting => "need a readable meeting record",
            Self::DuplicateMeeting => "contain records for this same meeting",
            Self::RestoreRemovalRecord => "need a readable removal record",
            Self::RestoreLedger => "need readable records of the files BroScribe created",
            Self::RestoreVoiceprints => "need readable voiceprints to plan a speaker recheck",
            Self::Legacy | Self::LegacyMarkerRead => "remain from an earlier meeting deletion",
            Self::LegacyCapture => {
                "were created by an older version of BroScribe, so they were left in place"
            }
            _ => self.words(),
        }
    }
}

/// One item a pending removal could not remove, with why.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingItem {
    pub path: PathBuf,
    pub reason: Doubt,
}

/// A removal whose plan has a blocker or whose commit has begun. It stays
/// until the target is settled or an untouched request is dismissed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingEntry {
    pub target: Target,
    /// The meeting's or person's name when it was planned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub items: Vec<PendingItem>,
    /// Recovery or waiting instructions.
    pub advice: String,
    pub at: DateTime<FixedOffset>,
    #[serde(
        default,
        alias = "retry_journal",
        skip_serializing_if = "Option::is_none"
    )]
    pub profile: Option<PathBuf>,
    /// The original journal root of a request rebound by earlier versions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_profile: Option<PathBuf>,
    #[doc(hidden)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dismissed_at: Option<Box<DateTime<FixedOffset>>>,
    #[doc(hidden)]
    #[serde(flatten)]
    pub identity: Box<PendingIdentity>,
    #[doc(hidden)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture_files: Option<Box<CaptureFiles>>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub delete_now: bool,
    /// Old entries cannot prove that their commit had not started.
    #[serde(default)]
    pub untouched: bool,
    /// A blocked deletion preview that hasn't been confirmed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub preview_only: bool,
}

/// Durable bindings kept together so a pending entry remains compact.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingIdentity {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) forget_action_ids: Vec<String>,
    /// Every meeting a started forget changes, for its retry: a record it
    /// already changed no longer names the person. Absent before it starts
    /// and in an entry an older version wrote.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) forget_meetings: Option<std::collections::BTreeSet<MeetingId>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) manual_actions: Option<crate::lifecycle::AdmittedManualActions>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    profile_id: Option<Box<str>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    discard_digest: Option<crate::lifecycle::DiscardDigest>,
}

impl PendingEntry {
    pub(crate) fn discard_digest(&self) -> Option<crate::lifecycle::DiscardDigest> {
        self.identity.discard_digest
    }

    pub fn can_dismiss(&self) -> bool {
        self.can_keep_discard()
            || self.only_unlisted_recordings()
            || (self.untouched && !matches!(self.target, Target::Session(_)))
    }

    fn only_unlisted_recordings(&self) -> bool {
        matches!(self.target, Target::Recording(_))
            && !self.items.is_empty()
            && self
                .items
                .iter()
                .all(|item| item.reason == Doubt::UnlistedRecording)
    }

    /// Untouched ledger refusals from before the preview flag also require fresh consent.
    pub fn is_meeting_preview(&self) -> bool {
        matches!(self.target, Target::Meeting(_))
            && self.untouched
            && (self.preview_only
                || self
                    .items
                    .iter()
                    .any(|item| item.reason == Doubt::RestoreLedger))
    }

    fn inherit_bindings(&mut self, old: &Self) {
        if self.identity.discard_digest.is_none() {
            self.identity.discard_digest = old.identity.discard_digest;
        }
        if self.identity.forget_meetings.is_none() {
            self.identity
                .forget_meetings
                .clone_from(&old.identity.forget_meetings);
        }
        // An untouched request may have been confirmed again against a new preview.
        if !self.is_meeting_preview()
            && !old.is_meeting_preview()
            && old.identity.manual_actions.is_some()
            && (!old.untouched || self.identity.manual_actions.is_none())
        {
            self.identity
                .manual_actions
                .clone_from(&old.identity.manual_actions);
        }
        if self.capture_files.is_none() && self.discard_digest() == old.discard_digest() {
            self.capture_files.clone_from(&old.capture_files);
        }
    }

    pub fn can_keep_discard(&self) -> bool {
        matches!(self.target, Target::Session(_))
            && self.profile.is_some()
            && self.identity.discard_digest.is_some()
            && self.retains_capture()
            && (!self.is_legacy_capture() || self.existing_legacy_capture_folder().is_some())
    }

    /// Whether this pending entry asks to repair a ledger belonging to this
    /// target meeting in library `root` (never a copied library's ledger with
    /// the same meeting ID).
    pub fn ledger_repair_meeting_in(&self, root: &Path) -> Option<&MeetingId> {
        let id = self.target.meeting()?;
        let owner = crate::ledger::Owner::Meeting(id.clone());
        let file_name = format!("meeting-{id}.json");
        let lib_ledger = crate::ledger::Store::library(root).file(&owner);
        let lib_ledger_id = super::path_identity(&lib_ledger);
        let key = crate::ledger::library_key(root);
        self.items
            .iter()
            .any(|item| {
                if item.reason != Doubt::RestoreLedger {
                    return false;
                }
                if item.path == lib_ledger || super::path_identity(&item.path) == lib_ledger_id {
                    return true;
                }
                item.path
                    .file_name()
                    .is_some_and(|name| name == file_name.as_str())
                    && item
                        .path
                        .parent()
                        .and_then(Path::file_name)
                        .is_some_and(|dir| dir == key.as_str())
                    && item
                        .path
                        .parent()
                        .and_then(Path::parent)
                        .and_then(Path::file_name)
                        .is_some_and(|grand| {
                            grand == crate::ledger::CACHE_DIR || grand == crate::ledger::JOURNAL_DIR
                        })
            })
            .then_some(id)
    }

    pub(crate) fn retains_capture(&self) -> bool {
        self.items.iter().any(|item| {
            matches!(
                item.reason,
                Doubt::RetainedCapture | Doubt::LegacyCapture | Doubt::ConfirmDiscard
            )
        })
    }

    pub fn is_legacy_capture(&self) -> bool {
        matches!(self.target, Target::Session(_))
            && !self.items.is_empty()
            && self
                .items
                .iter()
                .all(|item| item.reason == Doubt::LegacyCapture)
    }

    pub fn legacy_capture_folder(&self) -> Option<&Path> {
        self.is_legacy_capture()
            .then(|| self.items.first().map(|item| item.path.as_path()))
            .flatten()
    }

    pub(crate) fn existing_legacy_capture_folder(&self) -> Option<&Path> {
        self.legacy_capture_folder()
            .filter(|path| fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir()))
    }

    pub fn needs_discard_confirmation(&self) -> bool {
        self.items
            .iter()
            .any(|item| item.reason == Doubt::ConfirmDiscard)
    }

    pub fn needs_confirmation(&self) -> bool {
        self.preview_only && self.items.is_empty()
    }

    pub fn interruption_warning(&self) -> Option<&'static str> {
        (!self.untouched).then_some("Some items may already have been removed.")
    }

    pub fn dismissal_consequence(&self) -> Option<&'static str> {
        self.target.dismissal_consequence(!self.untouched)
    }
    pub fn heading(&self) -> &'static str {
        if self.needs_confirmation() {
            RECORDING_DELETION_NEEDS_CONFIRMATION
        } else if matches!(self.target, Target::Recording(_)) && !self.untouched {
            "Recording deletion interrupted"
        } else {
            self.target.heading()
        }
    }

    fn only_held(&self) -> bool {
        !self.items.is_empty() && self.items.iter().all(|i| i.reason.is_held())
    }

    pub fn wait_message(&self) -> Option<&'static str> {
        // Waiting recording deletions were removed; historical held entries
        // surface as interrupted or needing attention instead.
        if matches!(self.target, Target::Recording(_)) {
            return None;
        }
        let recording = self.items.iter().any(|i| i.reason.is_recording_held());
        self.only_held().then_some(if recording {
            "Waiting for the recording to finish."
        } else {
            "Waiting for the job to finish."
        })
    }

    /// Refusal wording for a fresh Delete recording when any listed item is held.
    pub fn held_refusal(&self) -> Option<&'static str> {
        self.items.iter().any(|i| i.reason.is_held()).then_some(
            if self.items.iter().any(|i| i.reason.is_recording_held()) {
                "BroScribe is still recording this meeting. Delete the recording after it finishes."
            } else {
                "BroScribe is briefly using this recording’s job folder. Try Delete recording again shortly."
            },
        )
    }

    pub fn check_profile(&self, lib: &crate::Library) -> Result<()> {
        lib.require_confirmed_profile_location()?;
        if self.origin_profile.is_none()
            && self.identity.profile_id.as_deref().map_or_else(
                || {
                    self.profile.as_deref() == lib.cleanup_profile()
                        || lib
                            .previous_cleanup_profiles()
                            .any(|old| Some(old.as_path()) == self.profile.as_deref())
                },
                |id| Some(id) == lib.job_profile(),
            )
        {
            Ok(())
        } else {
            Err(Error::Service {
                code: "cleanup_other_profile",
                message: format!("{OTHER_PROFILE} You can dismiss the request from this profile."),
            })
        }
    }

    /// Resolve recovery paths for the confirmed owner without rewriting the
    /// receipt used to fence a stale Retry or Dismiss action.
    pub fn for_profile(mut self, lib: &crate::Library) -> Self {
        if self.check_profile(lib).is_ok()
            && let (Some(old), Some(current)) = (self.profile.as_deref(), lib.cleanup_profile())
            && old != current
        {
            let depth = if lib.copied_profile() { 3 } else { 1 };
            if let (Some(old), Some(current)) =
                (old.ancestors().nth(depth), current.ancestors().nth(depth))
            {
                for item in &mut self.items {
                    if let Ok(relative) = item.path.strip_prefix(old)
                        && relative
                            .components()
                            .all(|c| matches!(c, std::path::Component::Normal(_)))
                    {
                        item.path = current.join(relative);
                    }
                }
            }
        }
        self
    }

    pub fn message(&self) -> String {
        if self.is_legacy_capture() {
            return if self
                .legacy_capture_folder()
                .is_some_and(|path| !super::present_or_unknown(path))
            {
                "BroScribe is clearing the discard request for the removed recording folder.".into()
            } else if self.can_keep_discard() {
                format!(
                    "{LEGACY_AUDIO_LEFT_MESSAGE} Choose Show folder to find the audio, or Keep recording to save it as a meeting."
                )
            } else {
                LEGACY_AUDIO_LEFT_MESSAGE.into()
            };
        }
        let reason = if self.keep_only_discard_advice() {
            "BroScribe left this recording in place because it couldn’t verify the recording matched the discard request.".into()
        } else {
            self.wait_message()
                .map_or_else(|| self.summary(), str::to_owned)
        };
        let words = format!("{reason} {}", self.current_advice());
        if let Some(warning) = self.interruption_warning() {
            let retry_only = if self.legacy_meeting() || self.can_dismiss() {
                ""
            } else {
                " This removal can only be retried."
            };
            format!("{words} {warning}{retry_only}")
        } else {
            words
        }
    }

    pub fn other_profile_message(&self) -> String {
        self.dismissal_message(OTHER_PROFILE)
    }

    fn dismissal_message(&self, origin: &str) -> String {
        let reason = self
            .wait_message()
            .map_or_else(|| self.summary(), str::to_owned);
        let mut words = format!("{origin} {DISMISS_ONLY} {reason}");
        if let Some(warning) = self.interruption_warning() {
            words.push(' ');
            words.push_str(warning);
        }
        words
    }

    pub fn refresh_advice(&mut self) {
        self.set_advice_in(None);
    }

    pub(crate) fn set_advice_in(&mut self, root: Option<&Path>) {
        if let Some(root) = root
            && let Some(id) = self.ledger_repair_meeting_in(root)
        {
            let fully_listed = crate::ledger::meeting_folder_is_fully_listed(root, id);
            self.advice = match (&self.target, fully_listed) {
                (Target::Recording(_), true) => RECORDING_LEDGER_ADVICE,
                (Target::Recording(_), false) => LEGACY_RECORDING_LEDGER_ADVICE,
                (_, true) => MEETING_LEDGER_ADVICE,
                (_, false) => LEGACY_MEETING_LEDGER_ADVICE,
            }
            .into();
            return;
        }
        let remedy = if self.only_unlisted_recordings() {
            "Choose Dismiss to close this request and keep the listed files."
        } else if self.is_legacy_capture() {
            "Delete it yourself if you no longer need it, or choose Keep recording to save it as a meeting."
        } else if self.needs_discard_confirmation() {
            DISCARD_CONFIRM_ADVICE
        } else if self.retains_capture()
            && self
                .items
                .iter()
                .any(|item| item.reason == Doubt::RestoreMeeting)
        {
            "Restore access to the listed meeting records, then choose Try again. Choose Keep recording to save it as a meeting."
        } else if self.retains_capture() {
            "Check that the original recording files are accessible, then choose Try again. Choose Keep recording to allow it to be saved."
        } else if self
            .items
            .iter()
            .any(|i| i.reason == Doubt::RestoreVoiceprints)
        {
            "Restore access to the listed person files, then choose Try again."
        } else if self.items.iter().any(|i| i.reason == Doubt::RestoreProfile) {
            "Restore access to the person profile, then choose Try again."
        } else if self.items.iter().any(|i| i.reason == Doubt::OtherProfile) {
            "Open the owning profile to remove this recording."
        } else if self.items.iter().any(|i| i.reason == Doubt::RestoreLedger) {
            RESTORE_LEDGER_ADVICE
        } else if self
            .items
            .iter()
            .any(|i| i.reason == Doubt::RestoreRemovalRecord)
        {
            "Restore the required records to their original paths with read access, then choose Try again."
        } else if self.items.iter().any(|i| i.reason == Doubt::RestoreMeeting) {
            "Restore the listed meeting records from a backup or make them readable, then choose Try again."
        } else if self
            .items
            .iter()
            .any(|i| i.reason == Doubt::DuplicateMeeting)
        {
            "Check the folders listed in Copy details, then choose Try again once only one folder holds this meeting."
        } else if self.items.iter().any(|i| i.reason == Doubt::NotUpdated) {
            "Restore access to the listed records, then choose Try again."
        } else if matches!(self.target, Target::Session(_))
            && self.items.iter().any(|item| {
                item.path.extension().is_some_and(|ext| ext == "fence")
                    && item
                        .path
                        .parent()
                        .is_some_and(|dir| dir.ends_with(crate::lifecycle::DISCARD_DIR))
            })
        {
            "Restore access to the discard fence, then choose Try again."
        } else if self.items.iter().all(|i| i.reason == Doubt::Waiting) {
            "Choose Try again to finish the removal."
        } else {
            ADVICE
        };
        let job = self.items.iter().any(|i| i.reason.is_job_held());
        let recording = self.items.iter().any(|i| i.reason.is_recording_held());
        let work = match (job, recording) {
            (true, true) => Some("the job and the recording"),
            (true, false) => Some("the job"),
            (false, true) => Some("the recording"),
            (false, false) => None,
        };
        self.advice = if self.only_held() {
            "Try again when it finishes.".into()
        } else if let Some(work) = work {
            format!("Wait for {work} to finish. {remedy}")
        } else {
            remedy.into()
        };
    }

    pub fn current_advice(&self) -> &str {
        if self.keep_only_discard_advice() {
            "Choose Keep recording to save it as a meeting."
        } else {
            &self.advice
        }
    }

    fn keep_only_discard_advice(&self) -> bool {
        self.can_keep_discard()
            && !self.is_legacy_capture()
            && !self.needs_discard_confirmation()
            && !self
                .items
                .iter()
                .any(|item| item.reason == Doubt::RestoreMeeting)
    }

    /// The reasons in plain words, without paths or identifiers: "2 items
    /// may still be in use; 1 couldn't be read."
    pub fn summary(&self) -> String {
        if self.needs_confirmation() {
            return "Recording deletion needs confirmation.".into();
        }
        let mut counts: Vec<(Doubt, usize)> = Vec::new();
        for item in &self.items {
            match counts.iter_mut().find(|(d, _)| *d == item.reason) {
                Some((_, n)) => *n += 1,
                None => counts.push((item.reason, 1)),
            }
        }
        counts.sort();
        let parts: Vec<String> = counts
            .iter()
            .enumerate()
            .map(|(i, (doubt, n))| match (i, n) {
                (0, 1) => format!("1 item {}", doubt.words()),
                (0, n) => format!("{n} items {}", doubt.plural_words()),
                (_, 1) => format!("1 {}", doubt.words()),
                (_, n) => format!("{n} {}", doubt.plural_words()),
            })
            .collect();
        if parts.is_empty() {
            "Something couldn't be checked.".to_owned()
        } else {
            format!("{}.", parts.join("; "))
        }
    }

    /// Items to show with the instructions. In a mixed failure, held items
    /// contribute only to the instruction to wait.
    pub fn recovery_items(&self) -> impl Iterator<Item = &PendingItem> {
        let only_held = self.only_held();
        self.items
            .iter()
            .filter(move |item| only_held || !item.reason.is_held())
    }

    /// The paths and reasons for Copy details, followed by the advice.
    pub fn details(&self) -> String {
        let mut out = String::new();
        for item in self.recovery_items() {
            out.push_str(&format!(
                "{} — {}\n",
                item.path.display(),
                item.reason.words()
            ));
        }
        if let Some(warning) = self.interruption_warning() {
            out.push_str(warning);
            out.push('\n');
        }
        out.push_str(self.current_advice());
        out
    }

    pub fn details_for_profile(&self, lib: &crate::Library) -> String {
        let entry = self.clone().for_profile(lib);
        if self.is_legacy_capture() && self.check_profile(lib).is_err() {
            return self.other_profile_message();
        }
        if !self.can_dismiss_foreign(lib) {
            return entry.details();
        }
        let mut out = if self.check_profile(lib).is_ok() {
            format!(
                "Recovered from an earlier BroScribe deletion. {}\nDismissing this request deletes nothing.",
                self.message()
            )
        } else {
            self.other_profile_message()
        };
        for item in &entry.items {
            out.push_str(&format!(
                "\n{} — {}",
                item.path.display(),
                item.reason.words()
            ));
        }
        out
    }

    pub fn retry_args(&self) -> Vec<String> {
        self.command_args("retry")
    }

    pub fn dismiss_args(&self) -> Vec<String> {
        let mut args = self.command_args("dismiss");
        args.push("--from-other-profile".into());
        args
    }

    fn command_args(&self, action: &str) -> Vec<String> {
        vec![
            "cleanup".into(),
            action.into(),
            self.target.key(),
            "--expect-entry".into(),
            self.retry_token(),
        ]
    }

    fn legacy_meeting(&self) -> bool {
        matches!(self.target, Target::Meeting(_))
            && self
                .items
                .iter()
                .any(|item| item.reason.is_legacy() || item.reason == Doubt::RestoreRemovalRecord)
    }

    pub fn can_dismiss_foreign(&self, lib: &crate::Library) -> bool {
        lib.profile_location_confirmed()
            && (self.check_profile(lib).is_err() || self.legacy_meeting())
    }

    /// Preserve the original journal binding of records written by older versions.
    pub(crate) fn discard_journal_root<'a>(&'a self, local: &'a Path) -> &'a Path {
        self.origin_profile
            .as_deref()
            .or(self.profile.as_deref())
            .unwrap_or(local)
    }

    fn matches_discard_profile(&self, lib: &crate::Library, journal: &Path) -> bool {
        if let Some(id) = self.identity.profile_id.as_deref() {
            return lib.job_profile() == Some(id);
        }
        let stored = super::path_identity(self.discard_journal_root(journal));
        stored == super::path_identity(journal)
            || lib.previous_cleanup_profiles().any(|old| old == stored)
    }

    pub fn retry_token(&self) -> String {
        match serde_json::to_vec(self) {
            Ok(bytes) => crate::schema::sha256_hex(&bytes),
            Err(_) => crate::schema::sha256_hex(format!("{self:?}").as_bytes()),
        }
    }

    /// The refusal a caller that reports errors only returns for it.
    pub fn error(&self) -> Error {
        let name = self
            .title
            .as_deref()
            .map_or_else(|| self.target.key(), |t| format!("“{t}”"));
        Error::Service {
            code: PENDING,
            message: format!(
                "{}: {name}. {} {}",
                self.heading(),
                self.summary(),
                self.current_advice()
            ),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
enum How {
    File,
    Folder,
    EmptyFolder,
    Capture(Option<crate::ledger::Mark>),
}

mod bound;
use bound::{Dir, Kind, Stamp};
pub use bound::{FileIdentity, FileVersion, PinnedDirectory};

#[derive(Clone, Debug, Serialize)]
enum Content {
    File(crate::ledger::Mark),
    Ledger { resolved: String },
    Link(std::ffi::OsString),
    Folder(Vec<(std::ffi::OsString, Contents)>),
}

#[derive(Clone, Debug, Serialize)]
#[serde(transparent)]
struct Contents {
    #[serde(skip)]
    version: Stamp,
    value: Content,
}

/// The confirmed journal tree persisted for retry, without process-local handles.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CaptureFiles {
    File(crate::ledger::Mark),
    Link(std::ffi::OsString),
    Folder(Vec<(std::ffi::OsString, CaptureFiles)>),
}

#[cfg(test)]
thread_local! {
    static HASH_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Runs once a capture journal's children have been verified.
    static AFTER_CAPTURE_CHECK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
    #[cfg(unix)]
    static BEFORE_UNLINK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn reset_hash_reads() {
    HASH_READS.with(|count| count.set(0));
}

#[cfg(test)]
pub(crate) fn hash_reads() -> usize {
    HASH_READS.with(std::cell::Cell::get)
}

#[cfg(all(test, unix))]
fn before_unlink() {
    if let Some(hook) = BEFORE_UNLINK.with(|hook| hook.take()) {
        hook();
    }
}

impl Contents {
    fn capture_files(&self) -> CaptureFiles {
        match &self.value {
            Content::File(mark) => CaptureFiles::File(mark.clone()),
            Content::Link(target) => CaptureFiles::Link(target.clone()),
            Content::Folder(children) => CaptureFiles::Folder(
                children
                    .iter()
                    .map(|(name, child)| (name.clone(), child.capture_files()))
                    .collect(),
            ),
            Content::Ledger { .. } => unreachable!("capture trees contain only raw file marks"),
        }
    }

    fn file_count(&self) -> usize {
        match &self.value {
            Content::Folder(entries) => entries
                .iter()
                .map(|(_, contents)| contents.file_count())
                .sum(),
            _ => 1,
        }
    }

    fn is_subset_of(&self, original: &CaptureFiles) -> bool {
        match (&self.value, original) {
            (Content::Folder(current), CaptureFiles::Folder(planned)) => {
                current.iter().all(|(name, child)| {
                    planned
                        .binary_search_by(|(key, _)| key.cmp(name))
                        .is_ok_and(|idx| child.is_subset_of(&planned[idx].1))
                })
            }
            (Content::File(current), CaptureFiles::File(planned)) => current == planned,
            (Content::Link(current), CaptureFiles::Link(planned)) => current == planned,
            _ => false,
        }
    }

    fn list_files(&self, path: &Path, files: &mut Vec<PathBuf>) {
        if let Content::Folder(children) = &self.value {
            for (name, child) in children {
                child.list_files(&path.join(name), files);
            }
        } else {
            files.push(path.to_owned());
        }
    }

    #[cfg(all(test, unix))]
    fn read(parent: &Dir, path: &Path, empty: bool) -> Result<Self> {
        Self::read_for(parent, path, empty, false)
    }

    fn read_for(parent: &Dir, path: &Path, empty: bool, full: bool) -> Result<Self> {
        let name = path.file_name().expect("contained leaf");
        let version = parent.entry(name).map_err(|e| Error::io_at(path, e))?;
        let value = match version.kind {
            Kind::File => Content::File(hash_file_for(parent, path, version, full)?),
            Kind::Link => Content::Link(
                fs::read_link(path)
                    .map_err(|e| Error::io_at(path, e))?
                    .into_os_string(),
            ),
            Kind::Folder if empty => Content::Folder(Vec::new()),
            Kind::Folder => {
                let folder = parent.child(name).map_err(|e| Error::io_at(path, e))?;
                let mut entries = super::entries(path)?;
                entries.sort_by_key(fs::DirEntry::file_name);
                let children = entries
                    .into_iter()
                    .map(|entry| {
                        Ok((
                            entry.file_name(),
                            Self::read_for(&folder, &entry.path(), false, false)?,
                        ))
                    })
                    .collect::<Result<_>>()?;
                Content::Folder(children)
            }
            #[cfg(unix)]
            Kind::Other => return Err(super::unproven(path, "not a regular file, link or folder")),
        };
        if parent.entry(name).map_err(|e| Error::io_at(path, e))? != version {
            return Err(super::unproven(path, "changed while planning removal"));
        }
        Ok(Self { version, value })
    }

    // A file in the first track can change while we hash the second track.
    // Recheck the whole snapshot before any child is removed. During unlink
    // folder times will change from our own writes, so this check belongs here.
    fn capture_unchanged(&self, dir: &Dir) -> bool {
        let Content::Folder(children) = &self.value else {
            return false;
        };
        children.iter().all(|(name, child)| match child.value {
            Content::Folder(_) => dir
                .child(name)
                .is_ok_and(|sub| child.capture_unchanged(&sub)),
            _ => dir.entry(name).is_ok_and(|stamp| stamp == child.version),
        }) && dir.stamp().is_ok_and(|stamp| stamp == self.version)
    }

    fn remove(&self, parent: &Dir, path: &Path, capture: bool) -> Result<bool> {
        let name = path.file_name().expect("contained leaf");
        if let Content::Folder(children) = &self.value {
            let folder = match parent.child(name) {
                Ok(folder) => folder,
                Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
                Err(error) => return Err(Error::io_at(path, error)),
            };
            folder
                .stamp()
                .and_then(|stamp| bound::verify(stamp, self.version))
                .map_err(|error| Error::io_at(path, error))?;
            let manifest = std::ffi::OsStr::new(crate::lifecycle::SESSION_MANIFEST);
            let visual = std::ffi::OsStr::new(super::VISUAL_CONTEXT);
            // Keep the snapshot sorted for retry comparisons. Remove the text
            // before any proof, leaving the manifest to authenticate a retry.
            if capture {
                if let Some((_, text)) = children.iter().find(|(name, _)| name == visual) {
                    text.remove(&folder, &path.join(visual), false)?;
                }
                if children.iter().any(|(name, _)| {
                    name.to_str().and_then(super::journal_proof_target)
                        == Some(super::VISUAL_CONTEXT)
                }) {
                    crate::fsutil::sync_dir(path)?;
                }
            }
            for (child_name, contents) in children
                .iter()
                .filter(|(name, _)| !capture || (name != manifest && name != visual))
                .chain(
                    children
                        .iter()
                        .filter(|(name, _)| capture && name == manifest),
                )
            {
                contents.remove(&folder, &path.join(child_name), false)?;
            }
        }
        // An unlisted child makes the kernel refuse directory removal.
        match parent.unlink(name, self.version) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
            Err(error) => Err(Error::io_at(path, error)),
        }
    }
}

/// The identity (volume and file number) of an open file, as text that
/// survives a manifest round trip. Another file restored or moved to the
/// same path has another identity.
pub fn file_identity(file: &fs::File) -> std::io::Result<String> {
    let (volume, number) = bound::identity(file)?;
    Ok(format!("{volume:x}-{number:x}"))
}

fn hash_file(parent: &Dir, path: &Path, version: Stamp) -> Result<crate::ledger::Mark> {
    hash_file_for(parent, path, version, false)
}

fn hash_file_for(
    parent: &Dir,
    path: &Path,
    version: Stamp,
    full: bool,
) -> Result<crate::ledger::Mark> {
    let (mut file, opened) = parent
        .read_file(path.file_name().expect("contained leaf"))
        .map_err(|e| Error::io_at(path, e))?;
    if opened != version {
        return Err(super::unproven(path, "changed while planning removal"));
    }
    #[cfg(test)]
    HASH_READS.with(|count| count.set(count.get() + 1));
    if full {
        crate::ledger::full_opened_file_mark(path, &mut file)
    } else {
        crate::ledger::opened_file_mark(path, &mut file)
    }
}

#[derive(Clone, Deserialize)]
struct CaptureSegment {
    index: u32,
}

#[derive(Clone, Deserialize)]
struct CaptureChunk {
    seq: u64,
    #[serde(default)]
    segment: u32,
    #[serde(default)]
    frames: Option<u64>,
    #[serde(default)]
    owned: bool,
    file_id: Option<String>,
    #[serde(default)]
    mark: Option<crate::ledger::Mark>,
}

/// Strict WAL `open_chunk` entry matching `broscribe-capture::journal::ChunkEntry`
/// (requires `segment` and `host_start_ns` and validates optional field types
/// before authorizing WAL cleanup).
#[derive(Deserialize)]
struct CaptureWalOpenChunk {
    seq: u64,
    segment: u32,
    #[serde(rename = "host_start_ns")]
    _host_start_ns: u64,
    #[serde(default)]
    frames: Option<u64>,
    #[serde(default, rename = "after_gap")]
    _after_gap: bool,
    #[serde(default, rename = "recovered")]
    _recovered: bool,
    #[serde(default)]
    owned: bool,
    file_id: Option<String>,
    #[serde(default)]
    mark: Option<crate::ledger::Mark>,
}

impl From<CaptureWalOpenChunk> for CaptureChunk {
    fn from(entry: CaptureWalOpenChunk) -> Self {
        Self {
            seq: entry.seq,
            segment: entry.segment,
            frames: entry.frames,
            owned: entry.owned,
            file_id: entry.file_id,
            mark: entry.mark,
        }
    }
}

#[derive(Clone, Default, Deserialize)]
struct CaptureTrack {
    #[serde(default)]
    segments: Vec<CaptureSegment>,
    #[serde(default)]
    checkpoint_mark: Option<crate::ledger::Mark>,
    #[serde(default)]
    chunks: Vec<CaptureChunk>,
}

#[derive(Clone, Deserialize)]
struct CaptureManifest {
    #[serde(rename = "version")]
    _version: crate::lifecycle::JournalVersion,
    #[serde(default)]
    session_id: String,
    #[serde(default)]
    mic: Option<CaptureTrack>,
    #[serde(default)]
    system: Option<CaptureTrack>,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum CaptureWalRecord {
    Header {
        session_id: String,
        base_sha256: String,
    },
    OpenChunk {
        track: String,
        entry: CaptureWalOpenChunk,
    },
    CloseChunk {
        track: String,
        seq: u64,
        frames: u64,
        #[serde(default)]
        mark: Option<crate::ledger::Mark>,
        #[serde(default)]
        checkpoint_mark: Option<crate::ledger::Mark>,
    },
    RemoveEmptyChunk {
        track: String,
        seq: u64,
    },
    AddDropped {
        track: String,
        frames: u64,
    },
}

/// Applies a verified `session.wal` onto `manifest` when its authenticated
/// header proves it belongs to `manifest.session_id`, returning the WAL's full
/// bytes mark so [`CaptureWalk`] can verify and remove it alongside the journal.
fn load_capture_wal(
    dir: &Path,
    manifest_bytes: &[u8],
    manifest: &mut CaptureManifest,
) -> Result<Option<crate::ledger::Mark>> {
    let wal_path = dir.join(crate::lifecycle::SESSION_WAL);
    match fs::symlink_metadata(&wal_path) {
        Ok(meta) if meta.file_type().is_file() => {}
        Ok(_) => return Ok(None),
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(Error::io_at(&wal_path, e)),
    }
    let wal_bytes = match fs::read(&wal_path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(Error::io_at(&wal_path, e)),
    };
    let Some(verified) = crate::lifecycle::verify_wal_prefix(&wal_bytes) else {
        return Ok(None);
    };
    let Ok(CaptureWalRecord::Header {
        session_id,
        base_sha256,
    }) = serde_json::from_slice::<CaptureWalRecord>(verified.header_json)
    else {
        return Ok(None);
    };
    if session_id != manifest.session_id || manifest.session_id.is_empty() {
        return Ok(None);
    }
    let wal_mark = crate::ledger::full_bytes_mark(&wal_bytes);
    if base_sha256 != crate::schema::sha256_hex(manifest_bytes) {
        // Stale WAL from this session (e.g., crash between session.json rename
        // and WAL unlink): manifest already has newer state, WAL can be removed.
        return Ok(Some(wal_mark));
    }
    fn capture_track_mut<'a>(
        manifest: &'a mut CaptureManifest,
        track: &str,
    ) -> Option<&'a mut CaptureTrack> {
        match track {
            "mic" => Some(manifest.mic.get_or_insert_with(CaptureTrack::default)),
            "system" => Some(manifest.system.get_or_insert_with(CaptureTrack::default)),
            _ => None,
        }
    }
    let mut staged = manifest.clone();
    for payload in verified.entries {
        let Ok(record) = serde_json::from_slice::<CaptureWalRecord>(payload) else {
            return Ok(None);
        };
        match record {
            CaptureWalRecord::Header { .. } => return Ok(None),
            CaptureWalRecord::OpenChunk { track, entry } => {
                let entry: CaptureChunk = entry.into();
                let Some(t) = capture_track_mut(&mut staged, &track) else {
                    return Ok(None);
                };
                if entry.frames.is_some()
                    || entry.mark.is_some()
                    || !t.segments.iter().any(|s| s.index == entry.segment)
                    || t.chunks.last().is_some_and(|c| c.seq >= entry.seq)
                {
                    return Ok(None);
                }
                t.chunks.push(entry);
            }
            CaptureWalRecord::CloseChunk {
                track,
                seq,
                frames,
                mark,
                checkpoint_mark,
            } => {
                let Some(t) = capture_track_mut(&mut staged, &track) else {
                    return Ok(None);
                };
                let Some(chunk) = t.chunks.iter_mut().rev().find(|c| c.seq == seq) else {
                    return Ok(None);
                };
                if chunk.frames.is_some() {
                    return Ok(None);
                }
                chunk.frames = Some(frames);
                chunk.mark = mark;
                if checkpoint_mark.is_some() {
                    t.checkpoint_mark = checkpoint_mark;
                }
            }
            CaptureWalRecord::RemoveEmptyChunk { track, seq } => {
                let Some(t) = capture_track_mut(&mut staged, &track) else {
                    return Ok(None);
                };
                let Some(pos) = t.chunks.iter().rposition(|c| c.seq == seq) else {
                    return Ok(None);
                };
                if t.chunks[pos].frames.is_some() {
                    return Ok(None);
                }
                t.chunks.remove(pos);
            }
            CaptureWalRecord::AddDropped { track, frames } => {
                if frames == 0 || capture_track_mut(&mut staged, &track).is_none() {
                    return Ok(None);
                }
            }
        }
    }
    *manifest = staged;
    Ok(Some(wal_mark))
}

/// One regular file inside a journal folder bound into a discard confirmation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscardJournalFile {
    pub rel_path: PathBuf,
    pub file_id: FileIdentity,
    pub mark: crate::ledger::Mark,
}

/// Confirmed snapshot of a recovery/partial journal persisted in `DiscardIntent`
/// and revalidated under the library lock and cleanup fence before removing any
/// file (both on the initial attempt and on retries).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscardJournalProof {
    pub session_id: String,
    pub library_root: PathBuf,
    pub dir_id: FileIdentity,
    pub missing_paths: Vec<PathBuf>,
    pub files: Vec<DiscardJournalFile>,
}

impl DiscardJournalProof {
    pub fn token(&self) -> Result<String> {
        crate::confirmation::digest(self)
    }
}

/// Revalidates `proof` against the live journal folder under the cleanup fence.
/// Returns `Ok(None)` when the folder matches the confirmed state (or a strict
/// subset of confirmed files on retry, with every confirmed-missing path still
/// absent), `Ok(Some(diverged_path))` when a missing file returned or any file
/// was added, removed before the first pass, or changed in identity/content,
/// and `Err` when inspection itself failed.
pub(crate) fn verify_discard_proof(
    journal_root: &Path,
    journal: &Path,
    proof: &DiscardJournalProof,
    resuming: bool,
) -> Result<Option<PathBuf>> {
    let Some(store) = StoreRoot::open(journal_root)? else {
        return Ok(Some(journal.to_path_buf()));
    };
    let checked = match store.recheck(journal, fs::Metadata::is_dir) {
        Ok(Some(path)) => path,
        Ok(None) => return Ok((!resuming).then(|| journal.to_path_buf())),
        Err((path, _)) => return Ok(Some(path)),
    };
    let store_id = store
        .identity()
        .map_err(|e| Error::io_at(journal_root, e))?;
    let root_dir = Dir::open(&checked).map_err(|e| Error::io_at(journal, e))?;
    let live_dir_id = root_dir
        .stamp()
        .map_err(|e| Error::io_at(journal, e))?
        .identity();
    if !live_dir_id.matches_persisted(proof.dir_id, store_id) {
        return Ok(Some(journal.to_path_buf()));
    }
    for rel in &proof.missing_paths {
        let full = checked.join(rel);
        if super::present(&full)? {
            return Ok(Some(journal.join(rel)));
        }
    }
    let mut expected: std::collections::BTreeMap<&Path, &DiscardJournalFile> = proof
        .files
        .iter()
        .map(|entry| (entry.rel_path.as_path(), entry))
        .collect();
    let mut check_leaf = |parent: &Dir, full: &Path, rel: &Path, ver: Stamp| -> Option<PathBuf> {
        let shown = journal.join(rel);
        if ver.kind != Kind::File {
            return Some(shown);
        }
        let Some(spec) = expected.remove(rel) else {
            return Some(shown);
        };
        if !ver.identity().matches_persisted(spec.file_id, live_dir_id)
            || hash_file_for(parent, full, ver, true).ok().as_ref() != Some(&spec.mark)
        {
            return Some(shown);
        }
        None
    };
    let mut entries = super::entries(&checked)?;
    entries.sort_by_key(fs::DirEntry::file_name);
    for entry in entries {
        let name = entry.file_name();
        let rel = PathBuf::from(&name);
        let full = checked.join(&name);
        let shown = journal.join(&rel);
        let version = root_dir.entry(&name).map_err(|e| Error::io_at(&shown, e))?;
        if version.kind == Kind::Folder && matches!(name.to_str(), Some("mic" | "system")) {
            let sub = root_dir.child(&name).map_err(|e| Error::io_at(&shown, e))?;
            let mut sub_entries = super::entries(&full)?;
            sub_entries.sort_by_key(fs::DirEntry::file_name);
            for sub_entry in sub_entries {
                let leaf = sub_entry.file_name();
                let sub_rel = rel.join(&leaf);
                let sub_ver = sub
                    .entry(&leaf)
                    .map_err(|e| Error::io_at(&journal.join(&sub_rel), e))?;
                if let Some(bad) = check_leaf(&sub, &full.join(&leaf), &sub_rel, sub_ver) {
                    return Ok(Some(bad));
                }
            }
            continue;
        }
        if let Some(bad) = check_leaf(&root_dir, &full, &rel, version) {
            return Ok(Some(bad));
        }
    }
    if !resuming && !expected.is_empty() {
        let missing = expected
            .keys()
            .next()
            .map(|rel| journal.join(rel))
            .unwrap_or_else(|| journal.to_path_buf());
        return Ok(Some(missing));
    }
    Ok(None)
}

fn snapshot_diverges_from_proof(
    journal_root: &Path,
    journal: &Path,
    contents: &Contents,
    proof: &DiscardJournalProof,
) -> Result<Option<PathBuf>> {
    let Some(store) = StoreRoot::open(journal_root)? else {
        return Ok(Some(journal.to_path_buf()));
    };
    let store_id = store
        .identity()
        .map_err(|e| Error::io_at(journal_root, e))?;
    let live_dir_id = contents.version.identity();
    if !live_dir_id.matches_persisted(proof.dir_id, store_id) {
        return Ok(Some(journal.to_path_buf()));
    }
    let expected: std::collections::BTreeMap<&Path, &DiscardJournalFile> = proof
        .files
        .iter()
        .map(|entry| (entry.rel_path.as_path(), entry))
        .collect();
    let missing: std::collections::BTreeSet<&Path> =
        proof.missing_paths.iter().map(PathBuf::as_path).collect();
    fn check(
        journal: &Path,
        prefix: &Path,
        node: &Contents,
        live_dir_id: FileIdentity,
        expected: &std::collections::BTreeMap<&Path, &DiscardJournalFile>,
        missing: &std::collections::BTreeSet<&Path>,
    ) -> Option<PathBuf> {
        match &node.value {
            Content::Folder(children) => children.iter().find_map(|(name, child)| {
                let rel = if prefix.as_os_str().is_empty() {
                    PathBuf::from(name)
                } else {
                    prefix.join(name)
                };
                check(journal, &rel, child, live_dir_id, expected, missing)
            }),
            Content::File(mark) => {
                let shown = journal.join(prefix);
                if missing.contains(prefix) {
                    return Some(shown);
                }
                let Some(spec) = expected.get(prefix) else {
                    return Some(shown);
                };
                if !node
                    .version
                    .identity()
                    .matches_persisted(spec.file_id, live_dir_id)
                    || (mark.is_full_file() && *mark != spec.mark)
                {
                    return Some(shown);
                }
                None
            }
            Content::Link(_) | Content::Ledger { .. } => Some(journal.join(prefix)),
        }
    }
    Ok(check(
        journal,
        Path::new(""),
        contents,
        live_dir_id,
        &expected,
        &missing,
    ))
}

/// Session metadata a capture journal may hold beside its audio.
pub const CAPTURE_METADATA: [&str; 7] = [
    crate::lifecycle::SESSION_MANIFEST,
    "title.json",
    "roster.json",
    "captions.jsonl",
    "calendar.json",
    super::VISUAL_CONTEXT,
    ".broscribe-saved.json",
];

/// One walk over a capture journal: the snapshot holds only what it
/// verified; everything else is left in place with its reason.
#[derive(Default)]
struct CaptureWalk {
    left: Vec<(PathBuf, Left)>,
    eligible: Vec<(PathBuf, crate::ledger::Mark, Stamp)>,
}

impl CaptureWalk {
    /// The journal folder (`track` `None`) or one of its track folders.
    fn folder(
        &mut self,
        parent: &Dir,
        location: &Path,
        shown: &Path,
        manifest: &CaptureManifest,
        wal_mark: Option<&crate::ledger::Mark>,
        track: Option<(Option<&CaptureTrack>, FileIdentity)>,
    ) -> Result<Contents> {
        let name = location.file_name().expect("contained leaf");
        let version = parent.entry(name).map_err(|e| Error::io_at(shown, e))?;
        if version.kind != Kind::Folder {
            return Err(super::unproven(shown, Doubt::NotRegular.words()));
        }
        let folder_identity = version.identity();
        let folder = parent.child(name).map_err(|e| Error::io_at(shown, e))?;
        let mut entries = super::entries(location)?;
        entries.sort_by_key(fs::DirEntry::file_name);
        let mut children = Vec::new();
        for entry in entries {
            let child = entry.file_name();
            let (at, path) = (location.join(&child), shown.join(&child));
            let version = folder.entry(&child).map_err(|e| Error::io_at(&path, e))?;
            let text = child.to_str();
            let verified = match (track, text) {
                (None, Some(t @ ("mic" | "system"))) if version.kind == Kind::Folder => {
                    let listed = if t == "mic" {
                        &manifest.mic
                    } else {
                        &manifest.system
                    };
                    Some(self.folder(
                        &folder,
                        &at,
                        &path,
                        manifest,
                        None,
                        Some((listed.as_ref(), folder_identity)),
                    )?)
                }
                (None, Some(crate::lifecycle::SESSION_MANIFEST)) if version.kind == Kind::File => {
                    Some(Contents {
                        version,
                        value: Content::File(hash_file(&folder, &at, version)?),
                    })
                }
                (None, Some(crate::lifecycle::SESSION_WAL)) if version.kind == Kind::File => {
                    if let Some(expected) = wal_mark
                        && let Ok(mark) = hash_file_for(&folder, &at, version, true)
                        && mark == *expected
                    {
                        Some(Contents {
                            version,
                            value: Content::File(mark),
                        })
                    } else {
                        self.left.push((path, Left::Unlisted));
                        None
                    }
                }
                (None, Some(t)) if CAPTURE_METADATA.contains(&t) && version.kind == Kind::File => {
                    if let Ok(Some(expected)) = crate::lifecycle::journal_removal_mark(location, t)
                        && let Ok(mark) =
                            hash_file_for(&folder, &at, version, expected.is_full_file())
                        && mark == expected
                    {
                        Some(Contents {
                            version,
                            value: Content::File(mark),
                        })
                    } else {
                        self.left.push((path, Left::Changed));
                        None
                    }
                }
                (None, Some(t))
                    if version.kind == Kind::File
                        && super::journal_proof_target(t).is_some_and(|t| {
                            matches!(
                                crate::lifecycle::journal_removal_mark(location, t),
                                Ok(Some(_))
                            ) || (t == super::VISUAL_CONTEXT
                                && super::orphaned_visual_proof(location).is_some())
                        }) =>
                {
                    Some(Contents {
                        version,
                        value: Content::File(hash_file(&folder, &at, version)?),
                    })
                }
                (Some((listed, session_identity)), _) => {
                    self.chunk(&folder, &at, &path, version, listed, session_identity, text)?
                }
                _ => {
                    self.left.push((path, Left::Unlisted));
                    None
                }
            };
            children.extend(verified.map(|contents| (child, contents)));
        }
        if parent.entry(name).map_err(|e| Error::io_at(shown, e))? != version {
            return Err(super::unproven(shown, "changed while planning removal"));
        }
        Ok(Contents {
            version,
            value: Content::Folder(children),
        })
    }

    /// A chunk file: verified only when its identity and content mark match
    /// (or, for an unclosed open chunk during explicit discard of an
    /// unrecovered journal, when its persisted identity and `.open-checkpoint`
    /// prefix SHA-256 prove it was written by this capture).
    #[allow(clippy::too_many_arguments)]
    fn chunk(
        &mut self,
        folder: &Dir,
        at: &Path,
        path: &Path,
        version: Stamp,
        listed: Option<&CaptureTrack>,
        session_identity: FileIdentity,
        name: Option<&str>,
    ) -> Result<Option<Contents>> {
        if name == Some(super::OPEN_CHUNK_PROOF) {
            if let Some(mark) = listed.and_then(|track| track.checkpoint_mark.as_ref())
                && version.kind == Kind::File
                && hash_file(folder, at, version).ok().as_ref() == Some(mark)
            {
                return Ok(Some(Contents {
                    version,
                    value: Content::File(mark.clone()),
                }));
            }
            if version.kind == Kind::File
                && let Some(track) = listed
                && open_checkpoint_matches_open_chunk(folder, track, version, session_identity)
                && let Ok(mark) = hash_file(folder, at, version)
            {
                return Ok(Some(Contents {
                    version,
                    value: Content::File(mark),
                }));
            }
            self.left.push((path.to_owned(), Left::Changed));
            return Ok(None);
        }
        let chunk = name
            .and_then(|s| s.strip_suffix(".f32"))
            .filter(|s| s.len() == 6 && s.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|s| s.parse::<u64>().ok())
            .and_then(|seq| listed.and_then(|t| t.chunks.iter().find(|c| c.seq == seq)));
        let why = match chunk {
            None => Left::Unlisted,
            Some(chunk) if !chunk.owned => Left::LegacyAudio,
            Some(CaptureChunk {
                mark: Some(mark),
                file_id: Some(file_id),
                ..
            }) if version.kind == Kind::File
                && FileIdentity::from_journal(file_id).is_some_and(|expected| {
                    version
                        .identity()
                        .matches_persisted(expected, session_identity)
                })
                && hash_file_for(folder, at, version, mark.is_full_file())
                    .ok()
                    .as_ref()
                    == Some(mark) =>
            {
                self.eligible.push((path.to_owned(), mark.clone(), version));
                return Ok(Some(Contents {
                    version,
                    value: Content::File(mark.clone()),
                }));
            }
            Some(chunk)
                if name.is_some_and(|leaf| {
                    open_chunk_checkpoint_valid(folder, chunk, version, session_identity, leaf)
                }) =>
            {
                if let Ok(mark) = hash_file_for(folder, at, version, true) {
                    self.eligible.push((path.to_owned(), mark.clone(), version));
                    return Ok(Some(Contents {
                        version,
                        value: Content::File(mark),
                    }));
                }
                Left::Changed
            }
            Some(_) => Left::Changed,
        };
        self.left.push((path.to_owned(), why));
        Ok(None)
    }
}

fn read_open_checkpoint_stamp(folder: &Dir) -> std::io::Result<Option<([u8; 48], Stamp)>> {
    let (mut file, stamp) = match folder.read_file(std::ffi::OsStr::new(super::OPEN_CHUNK_PROOF)) {
        Ok(opened) => opened,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    if stamp.kind != Kind::File || stamp.len != 48 {
        return Err(std::io::Error::new(
            ErrorKind::InvalidData,
            "open chunk checkpoint is not a 48-byte regular file",
        ));
    }
    let mut buf = [0u8; 48];
    file.read_exact(&mut buf)?;
    Ok(Some((buf, stamp)))
}

fn open_chunk_checkpoint_valid(
    folder: &Dir,
    chunk: &CaptureChunk,
    version: Stamp,
    session_identity: FileIdentity,
    chunk_name: &str,
) -> bool {
    use sha2::{Digest as _, Sha256};

    if !chunk.owned || chunk.frames.is_some() || chunk.mark.is_some() || version.kind != Kind::File
    {
        return false;
    }
    let Some(expected) = chunk
        .file_id
        .as_deref()
        .and_then(FileIdentity::from_journal)
    else {
        return false;
    };
    if !version
        .identity()
        .matches_persisted(expected, session_identity)
    {
        return false;
    }
    let checkpoint = read_open_checkpoint_stamp(folder);
    if version.len == 0 {
        return match checkpoint {
            Ok(None) => true,
            Ok(Some((stamp, _))) => {
                let prefix_len = u64::from_le_bytes(stamp[8..16].try_into().expect("prefix len"));
                !(stamp[..8] == chunk.seq.to_le_bytes() && prefix_len > 0)
            }
            Err(_) => false,
        };
    }
    let Ok(Some((stamp, _))) = checkpoint else {
        return false;
    };
    if stamp[..8] != chunk.seq.to_le_bytes() {
        return false;
    }
    let prefix_len = u64::from_le_bytes(stamp[8..16].try_into().expect("prefix len"));
    if prefix_len == 0 || !prefix_len.is_multiple_of(4) || prefix_len > version.len {
        return false;
    }
    let Ok((mut file, opened)) = folder.read_file(std::ffi::OsStr::new(chunk_name)) else {
        return false;
    };
    if opened != version {
        return false;
    }
    let mut hasher = Sha256::new();
    let mut remaining = prefix_len;
    let mut buf = [0u8; 8192];
    while remaining > 0 {
        let want = (remaining as usize).min(buf.len());
        let Ok(n) = file.read(&mut buf[..want]) else {
            return false;
        };
        if n == 0 {
            return false;
        }
        hasher.update(&buf[..n]);
        remaining -= n as u64;
    }
    stamp[16..] == hasher.finalize()[..]
}

fn open_checkpoint_matches_open_chunk(
    folder: &Dir,
    track: &CaptureTrack,
    proof_version: Stamp,
    session_identity: FileIdentity,
) -> bool {
    let Ok(Some((stamp, opened))) = read_open_checkpoint_stamp(folder) else {
        return false;
    };
    if opened != proof_version {
        return false;
    }
    let seq = u64::from_le_bytes(stamp[..8].try_into().expect("checkpoint seq"));
    let prefix_len = u64::from_le_bytes(stamp[8..16].try_into().expect("prefix len"));
    if prefix_len == 0 || !prefix_len.is_multiple_of(4) {
        return false;
    }
    let Some(chunk) = track.chunks.iter().find(|c| {
        c.seq == seq && c.owned && c.file_id.is_some() && c.frames.is_none() && c.mark.is_none()
    }) else {
        return false;
    };
    let chunk_name = format!("{seq:06}.f32");
    match folder.entry(std::ffi::OsStr::new(&chunk_name)) {
        Err(e) if e.kind() == ErrorKind::NotFound => true,
        Ok(chunk_version) => {
            open_chunk_checkpoint_valid(folder, chunk, chunk_version, session_identity, &chunk_name)
        }
        Err(_) => false,
    }
}

struct ExpectedFile<'a> {
    mark: &'a crate::ledger::Mark,
    version: Option<Stamp>,
    identity: Option<FileIdentity>,
}

#[derive(Clone, Debug)]
struct CaptureProofCheck {
    journal_root: PathBuf,
    journal: PathBuf,
    proof: DiscardJournalProof,
    resuming: bool,
    saved_meeting: Option<MeetingId>,
}

impl CaptureProofCheck {
    // A saved partial is the only copy left after this discard. Re-read its
    // recording after persisting recovery, including on every resumed attempt.
    fn saved_audio_verified(&self, lib: &crate::Library) -> bool {
        let Some(id) = &self.saved_meeting else {
            return true;
        };
        lib.find_meeting_without_segments(id)
            .is_ok_and(|(dir, meeting)| {
                super::recording_session(&meeting) == Some(self.proof.session_id.as_str())
                    && meeting.processing.status == crate::schema::ProcessingStatus::Done
                    && crate::lifecycle::verified_saved_recording(lib.root(), &dir, &meeting)
                        .is_some()
            })
    }
}

#[derive(Clone, Debug, Serialize)]
struct Item {
    path: PathBuf,
    how: How,
    #[serde(skip_serializing_if = "Option::is_none")]
    store: Option<StoreRoot>,
    contents: Option<Contents>,
    #[serde(skip)]
    parent: Option<(PathBuf, Stamp)>,
    doubt: Option<Doubt>,
}

/// The complete plan of one removal: every file it removes, each proven or
/// with its doubt. Built under the cleanup fence and the library lock, and
/// carried out only by [`remove`].
#[derive(Clone, Debug)]
pub struct Removal {
    pub(crate) forget_action_ids: Vec<String>,
    target: Target,
    title: Option<String>,
    /// What a failed record change names.
    record: PathBuf,
    items: Vec<Item>,
    record_after: Option<usize>,
    meeting_index: Vec<MeetingId>,
    pub(crate) manual_actions: Option<crate::lifecycle::AdmittedManualActions>,
    pub delete_now: bool,
    untouched: bool,
    left: Vec<(PathBuf, Left)>,
    library_root: Option<PathBuf>,
    capture_proof: Option<CaptureProofCheck>,
}

/// Why something a removal could take stays where it is. The removal still
/// completes; the result lists it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Left {
    /// It changed since BroScribe made it.
    Changed,
    /// A sealed recording chunk failed verification before processing.
    UnverifiedChunk,
    /// No ledger of the target lists it.
    Unlisted,
    /// A staging path was reserved, but its contents were never verified.
    UnverifiedStaging,
    /// The external recording original stays at its import path.
    Original,
    /// Another meeting's or library's ledger still uses it.
    Shared,
    /// Audio created by an older version of BroScribe: frozen, never deleted by BroScribe.
    LegacyAudio,
    /// A legacy job folder kept with all its contents.
    LegacyJob,
    /// A staged audio file kept in a legacy job folder.
    LegacyStagedAudio,
    /// A frozen capture journal.
    LegacyJournal,
    /// An older 64-hex playback copy format that BroScribe never removes automatically.
    LegacyPlayback,
    UnreadableLedger,
    /// It is another BroScribe profile's.
    OtherProfile,
    /// A listed folder containing items the removal keeps.
    NotEmpty,
    /// An item whose contents couldn’t be checked.
    Unreadable,
    /// A copy of a meeting folder, found while forgetting a person or voice.
    MeetingCopy,
}

/// One item a completed removal left where it is, with why.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeftItem {
    pub path: PathBuf,
    pub reason: Left,
}

impl LeftItem {
    /// `<path> — <why>`, one per line, for Copy details.
    pub fn details(items: &[Self]) -> String {
        items
            .iter()
            .map(|item| format!("{} — {}", item.path.display(), item.reason.words()))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

impl Left {
    pub fn words(&self) -> std::borrow::Cow<'_, str> {
        match self {
            Self::Changed => "changed since BroScribe created it",
            Self::UnverifiedChunk => "audio could not be verified and was left out",
            Self::Unlisted => "BroScribe has no record of creating it here",
            Self::UnverifiedStaging => "its staged contents could not be verified",
            Self::Original => "import original stays where it was",
            Self::Shared => "is still used by another meeting",
            Self::LegacyAudio => "created by an older version of BroScribe",
            Self::LegacyJob => "job folder from an older version of BroScribe",
            Self::LegacyStagedAudio => "staged audio kept with its older job",
            Self::LegacyJournal => "capture journal from an older version of BroScribe",
            Self::UnreadableLedger => "playback copy could not be verified from its ledger",
            Self::LegacyPlayback => "older playback copy format is never removed automatically",
            Self::OtherProfile => "belongs to another BroScribe profile",
            Self::NotEmpty => "the folder isn’t empty",
            Self::Unreadable => "couldn’t check its contents",
            Self::MeetingCopy => {
                "a copy of a meeting folder that may still hold this person’s data"
            }
        }
        .into()
    }
}

impl Removal {
    /// An empty plan for `target`; `record` is the file or folder its
    /// record change writes (named if that change fails).
    pub fn new(target: Target, title: Option<String>, record: impl Into<PathBuf>) -> Self {
        Self {
            target,
            title: title.map(|t| t.trim().to_owned()).filter(|t| !t.is_empty()),
            record: record.into(),
            items: Vec::new(),
            record_after: None,
            meeting_index: Vec::new(),
            manual_actions: None,
            forget_action_ids: Vec::new(),
            delete_now: false,
            untouched: true,
            left: Vec::new(),
            library_root: None,
            capture_proof: None,
        }
    }

    pub(crate) fn prepare_meeting_index(&mut self, meeting: MeetingId) {
        self.meeting_index.push(meeting);
    }

    pub(crate) fn set_library_root(&mut self, root: &Path) {
        self.library_root = Some(root.to_owned());
    }

    /// Something the target's ledger names, or that is in its folder, that
    /// this removal leaves where it is.
    pub fn leave(&mut self, path: impl Into<PathBuf>, why: Left) {
        let path = path.into();
        if !self.left.iter().any(|(p, _)| *p == path) {
            self.left.push((path, why));
        }
    }

    /// What it leaves where it is, with why.
    pub fn left(&self) -> &[(PathBuf, Left)] {
        &self.left
    }

    /// [`Self::left`] for a report.
    pub fn left_items(&self) -> Vec<LeftItem> {
        self.left
            .iter()
            .map(|(path, reason)| LeftItem {
                path: path.clone(),
                reason: reason.clone(),
            })
            .collect()
    }

    /// Bind consent to both sides of the plan and the order of its effects.
    pub fn digest(&self) -> Result<String> {
        let mut left = self.left.clone();
        left.sort_by(|a, b| a.0.cmp(&b.0));
        crate::confirmation::digest(&(
            &self.target,
            &self.record,
            &self.items,
            self.record_after,
            self.untouched,
            left,
        ))
    }

    /// Orders the items by `order` (stable): order zero goes before the
    /// record change, the rest after it, in order.
    pub(crate) fn order_by(&mut self, order: impl Fn(&Path) -> u8) {
        self.items.sort_by_key(|item| order(&item.path));
        self.record_after = Some(self.items.partition_point(|item| order(&item.path) == 0));
    }

    /// Whether `path` is one of its items, proven or not.
    pub fn lists(&self, path: &Path) -> bool {
        self.items.iter().any(|i| i.path == path)
    }

    pub(crate) fn exclude(&mut self, path: &Path) {
        self.items.retain(|item| item.path != path);
    }

    pub(crate) fn fence_capture(
        &mut self,
        path: &Path,
        mark: Option<crate::ledger::Mark>,
        previous: Option<&CaptureFiles>,
    ) {
        if let Some(item) = self.items.iter_mut().find(|item| item.path == path)
            && item.how == How::Folder
        {
            if previous.is_some_and(|files| {
                !item
                    .contents
                    .as_ref()
                    .is_some_and(|now| now.is_subset_of(files))
            }) {
                self.leave(path, Left::Changed);
                self.doubt(path, Doubt::RetainedCapture);
            } else {
                item.how = How::Capture(mark);
            }
        }
    }

    /// Binds a planned capture folder snapshot (`item.contents`) directly to
    /// `proof` and re-verifies the live journal folder under the cleanup fence,
    /// closing any TOCTOU window between pre-check, `plan_capture`, and the
    /// start of destructive removal after `store_pending`.
    pub(crate) fn bind_capture_proof(
        &mut self,
        journal_root: &Path,
        journal: &Path,
        library_root: &Path,
        proof: &DiscardJournalProof,
        resuming: bool,
        saved_meeting: Option<&MeetingId>,
    ) -> Result<()> {
        if !matches!(&self.target, Target::Session(session) if session == &proof.session_id)
            || super::path_identity(&proof.library_root) != super::path_identity(library_root)
        {
            self.leave(journal, Left::Changed);
            self.doubt(journal, Doubt::RetainedCapture);
            return Ok(());
        }
        if let Some(item) = self.items.iter().find(|item| item.path == journal)
            && let Some(contents) = &item.contents
            && let Some(diverged) =
                snapshot_diverges_from_proof(journal_root, journal, contents, proof)?
        {
            self.leave(&diverged, Left::Changed);
            self.doubt(journal, Doubt::RetainedCapture);
            return Ok(());
        }
        match verify_discard_proof(journal_root, journal, proof, resuming) {
            Ok(None) => {
                self.capture_proof = Some(CaptureProofCheck {
                    journal_root: journal_root.to_path_buf(),
                    journal: journal.to_path_buf(),
                    proof: proof.clone(),
                    resuming,
                    saved_meeting: saved_meeting.cloned(),
                });
                Ok(())
            }
            Ok(Some(diverged)) => {
                self.leave(&diverged, Left::Changed);
                self.doubt(journal, Doubt::RetainedCapture);
                Ok(())
            }
            Err(error) => {
                self.failed(&error, journal);
                Ok(())
            }
        }
    }

    fn recheck_capture_proof(&self, lib: &crate::Library) -> Option<(PathBuf, Doubt)> {
        let check = self.capture_proof.as_ref()?;
        match verify_discard_proof(
            &check.journal_root,
            &check.journal,
            &check.proof,
            check.resuming,
        ) {
            Ok(None)
                if check.saved_audio_verified(lib)
                    && self
                        .items
                        .iter()
                        .find(|item| item.path == check.journal)
                        .and_then(|item| {
                            // An ancestor may be an alias (e.g. /var on macOS).
                            // Revalidate the root and use the exact no-follow
                            // path that unlink_items will use.
                            item.store.as_ref()?.recheck_root_dir().ok()??;
                            item.contents.as_ref().zip(item.parent.as_ref())
                        })
                        .is_some_and(|(snapshot, (path, _))| {
                            Dir::open(path).is_ok_and(|dir| snapshot.capture_unchanged(&dir))
                                && check
                                    .proof
                                    .missing_paths
                                    .iter()
                                    .all(|rel| !super::present_or_unknown(&path.join(rel)))
                        }) =>
            {
                None
            }
            Ok(_) => Some((check.journal.clone(), Doubt::RetainedCapture)),
            Err(error) => Some((failed_path(&error, &check.journal), error_doubt(&error))),
        }
    }

    /// Post-save cleanup has no user discard intent to resume.
    pub(crate) fn remove_saved_capture(&self, tx: &WriteTx<'_>) -> Result<bool> {
        Ok(self.is_proven()
            && unlink_items(tx, &self.items, &mut 0)?.is_empty()
            && self.left.is_empty())
    }

    pub(crate) fn planned_files(&self) -> Vec<PathBuf> {
        let mut files = Vec::new();
        for item in &self.items {
            if let Some(contents) = &item.contents {
                contents.list_files(&item.path, &mut files);
            }
        }
        files
    }

    pub(crate) fn mark_started(&mut self) {
        self.untouched = false;
    }

    pub(crate) fn started(&self) -> bool {
        !self.untouched
    }

    pub fn target(&self) -> &Target {
        &self.target
    }

    /// A file (or a link) the caller proved the target's: proven when it is
    /// one, a doubt when it is anything else or cannot be looked at, nothing
    /// when it is not there.
    pub fn file(&mut self, path: &Path) {
        self.add(path, Some(How::File));
    }

    pub(crate) fn file_in(&mut self, root: &Path, path: &Path) {
        self.add_in(root, path, How::File, None);
    }

    /// Snapshots `path` under `root` and binds the removal plan to its
    /// verified identity only when the bytes read for the snapshot match
    /// `expected`. A replacement before or during snapshotting is left in
    /// place (`Left::Changed`) instead of entering the plan.
    pub(crate) fn marked_file_in(
        &mut self,
        root: &Path,
        path: &Path,
        expected: &crate::ledger::Mark,
    ) -> bool {
        self.marked_file_with_identity_in(root, path, expected, None)
    }

    /// Like [`Self::marked_file_in`], also binding the snapshot's opened OS
    /// file identity to `identity` when provided (anchored to the store root).
    pub(crate) fn marked_file_with_identity_in(
        &mut self,
        root: &Path,
        path: &Path,
        expected: &crate::ledger::Mark,
        identity: Option<FileIdentity>,
    ) -> bool {
        self.add_in(
            root,
            path,
            How::File,
            Some(ExpectedFile {
                mark: expected,
                version: None,
                identity,
            }),
        )
    }

    /// Bind confirmation to the resolved ledger. Migration may persist its
    /// rebased paths between preview and commit. Unlink still checks the
    /// actual file against the snapshot taken under the writer lock.
    pub(crate) fn ledger_file_in(
        &mut self,
        root: &Path,
        path: &Path,
        ledger: &crate::ledger::Ledger,
    ) {
        self.file_in(root, path);
        let resolved = match crate::confirmation::digest(ledger) {
            Ok(digest) => digest,
            Err(error) => return self.failed(&error, path),
        };
        if let Some(contents) = self
            .items
            .iter_mut()
            .find(|item| item.path == path)
            .and_then(|item| item.contents.as_mut())
        {
            contents.value = Content::Ledger { resolved };
        }
    }

    pub(crate) fn folder_in(&mut self, root: &Path, path: &Path) {
        self.add_in(root, path, How::Folder, None);
    }

    /// Plans a capture journal under `root` so only chunks listed in its
    /// manifest as written by this version, whose mark still matches, are
    /// removed. Any unlisted, changed or unowned file stays in place and is
    /// reported. The plan is bound to exactly what one verifying walk read:
    /// a file added or replaced afterwards is never part of it. Without a
    /// manifest no chunk is provably owned, so nothing in the journal is
    /// planned and the folder is reported as changed.
    pub(crate) fn capture_in(&mut self, root: &Path, dir: &Path) {
        self.capture_or_resumed_in(root, dir, false);
    }

    /// A resumed Discard whose manifest is already gone: the folder is planned
    /// whole only because the caller then binds it to the child set the
    /// original confirmation recorded (`fence_capture` with its previous files).
    pub(crate) fn resumed_capture_in(&mut self, root: &Path, dir: &Path) {
        self.capture_or_resumed_in(root, dir, true);
    }

    fn capture_or_resumed_in(&mut self, root: &Path, dir: &Path, resumed: bool) {
        let manifest_path = dir.join(crate::lifecycle::SESSION_MANIFEST);
        if matches!(super::present(&manifest_path), Ok(false)) {
            if resumed {
                self.folder_in(root, dir);
            } else if super::present_or_unknown(dir) {
                self.leave(dir, Left::Changed);
            }
            return;
        }
        let manifest_bytes = match fs::read(&manifest_path) {
            Ok(b) => b,
            Err(e) => {
                self.failed(&Error::io_at(&manifest_path, e), &manifest_path);
                return;
            }
        };
        let mut manifest: CaptureManifest = match serde_json::from_slice(&manifest_bytes) {
            Ok(m) => m,
            Err(error) => {
                self.failed(
                    &Error::Schema(format!("{}: {error}", manifest_path.display())),
                    &manifest_path,
                );
                return;
            }
        };
        let wal_mark = match load_capture_wal(dir, &manifest_bytes, &mut manifest) {
            Ok(mark) => mark,
            Err(error) => {
                self.failed(&error, &dir.join(crate::lifecycle::SESSION_WAL));
                return;
            }
        };
        let store = match StoreRoot::open(root) {
            Ok(Some(store)) => store,
            Ok(None) => return,
            Err(error) => {
                self.failed(&error, root);
                return;
            }
        };
        let location = match store.check(dir, fs::Metadata::is_dir) {
            Ok(Some(location)) if !self.lists(dir) => location,
            Ok(_) => return,
            Err((path, reason)) => {
                self.doubt(path, reason);
                return;
            }
        };
        let mut walk = CaptureWalk::default();
        let mut read = || -> Result<_> {
            let parent = Dir::open(location.parent().expect("contained parent"))
                .map_err(|e| Error::io_at(dir, e))?;
            let stamp = parent.stamp().map_err(|e| Error::io_at(dir, e))?;
            let contents =
                walk.folder(&parent, &location, dir, &manifest, wal_mark.as_ref(), None)?;
            Ok((contents, stamp))
        };
        let (contents, stamp) = match read() {
            Ok(snapshot) => snapshot,
            Err(error) => return self.failed(&error, dir),
        };
        #[cfg(test)]
        if let Some(hook) = AFTER_CAPTURE_CHECK.with(|hook| hook.take()) {
            hook();
        }
        if walk.left.is_empty() {
            self.left
                .retain(|(path, why)| path != dir || *why != Left::Unlisted);
            self.items.push(Item {
                path: dir.to_owned(),
                how: How::Folder,
                store: Some(store),
                contents: Some(contents),
                parent: Some((location, stamp)),
                doubt: None,
            });
            return;
        }
        for (path, why) in walk.left {
            self.leave(path, why);
        }
        // A partial plan takes a fresh snapshot of each chunk. It must still be
        // the file verified against the manifest, even if its bytes are identical.
        for (path, mark, version) in walk.eligible {
            self.add_in(
                root,
                &path,
                How::File,
                Some(ExpectedFile {
                    mark: &mark,
                    version: Some(version),
                    identity: None,
                }),
            );
        }
        self.leave(dir, Left::NotEmpty);
    }

    pub(crate) fn empty_folder_in(&mut self, root: &Path, path: &Path) {
        self.add_in(root, path, How::EmptyFolder, None);
    }

    fn add_in(
        &mut self,
        root: &Path,
        path: &Path,
        how: How,
        expected: Option<ExpectedFile<'_>>,
    ) -> bool {
        let store = match StoreRoot::open(root) {
            Ok(Some(store)) => store,
            Ok(None) => return false,
            Err(error) => {
                self.failed(&error, root);
                return false;
            }
        };
        match store.check(path, how.accepts()) {
            Ok(Some(checked)) if !self.lists(path) => {
                self.add_checked(path, &checked, how, Some(store), expected)
            }
            Ok(_) => false,
            Err((path, reason)) => {
                self.doubt(path, reason);
                false
            }
        }
    }

    /// A folder the caller proved the target's, removed with everything in
    /// it: a link is never followed (a doubt).
    pub fn folder(&mut self, path: &Path) {
        self.add(path, Some(How::Folder));
    }

    /// A file, link or folder the caller proved the target's.
    pub fn entry(&mut self, path: &Path) {
        self.add(path, None);
    }

    fn add(&mut self, path: &Path, want: Option<How>) {
        if self.items.iter().any(|i| i.path == path) {
            return;
        }
        let found = match fs::symlink_metadata(path) {
            Ok(meta) => meta.file_type(),
            Err(e) if e.kind() == ErrorKind::NotFound => return,
            Err(_) => {
                self.doubt(path, Doubt::Unreadable);
                return;
            }
        };
        let how = if found.is_dir() {
            How::Folder
        } else if found.is_file() || found.is_symlink() {
            How::File
        } else {
            self.doubt(path, Doubt::NotRegular);
            return;
        };
        if want.is_some_and(|w| w != how) {
            self.doubt(path, Doubt::NotRegular);
            return;
        }
        self.add_checked(path, path, how, None, None);
    }

    fn add_checked(
        &mut self,
        path: &Path,
        checked: &Path,
        how: How,
        store: Option<StoreRoot>,
        expected: Option<ExpectedFile<'_>>,
    ) -> bool {
        let inspect = || {
            let location = if store.is_some() {
                checked.to_owned()
            } else {
                checked
                    .parent()
                    .filter(|parent| !parent.as_os_str().is_empty())
                    .unwrap_or_else(|| Path::new("."))
                    .canonicalize()
                    .map_err(|e| Error::io_at(path, e))?
                    .join(
                        checked
                            .file_name()
                            .ok_or_else(|| super::unproven(path, "missing leaf"))?,
                    )
            };
            let parent = Dir::open(location.parent().expect("contained parent"))
                .map_err(|e| Error::io_at(path, e))?;
            let stamp = parent.stamp().map_err(|e| Error::io_at(path, e))?;
            let contents = match Contents::read_for(
                &parent,
                &location,
                how == How::EmptyFolder,
                expected
                    .as_ref()
                    .is_some_and(|file| file.mark.is_full_file()),
            ) {
                Ok(contents) => contents,
                Err(error) => {
                    // A recursive scan can fail on a record already marked for
                    // restoration. Keep its reason, including through a library alias.
                    let failed = failed_path(&error, path);
                    let planned = failed
                        .strip_prefix(&location)
                        .ok()
                        .map(|leaf| path.join(leaf));
                    if self.items.iter().any(|item| {
                        item.doubt.is_some()
                            && (item.path == failed || planned.as_ref() == Some(&item.path))
                    }) {
                        return Ok(None);
                    }
                    return Err(error);
                }
            };
            let matches = match how {
                How::File => {
                    contents.version.kind == Kind::File
                        || (store.is_none() && contents.version.kind == Kind::Link)
                }
                _ => contents.version.kind == Kind::Folder,
            };
            if !matches {
                return Err(super::unproven(path, Doubt::NotRegular.words()));
            }
            Ok(Some((contents, (location, stamp))))
        };
        let (contents, parent) = match inspect() {
            Ok(Some(snapshot)) => snapshot,
            Ok(None) => return false,
            Err(error) => {
                self.failed(&error, path);
                return false;
            }
        };
        if let Some(expected) = expected {
            let identity_ok = match expected.identity {
                None => true,
                Some(expected_id) => match store.as_ref() {
                    Some(store) => match store.identity() {
                        Ok(root_id) => contents
                            .version
                            .identity()
                            .matches_persisted(expected_id, root_id),
                        Err(error) => {
                            self.failed(&Error::io_at(&store.path, error), path);
                            return false;
                        }
                    },
                    None => contents
                        .version
                        .identity()
                        .matches_persisted(expected_id, parent.1.identity()),
                },
            };
            match &contents.value {
                Content::File(actual)
                    if actual == expected.mark
                        && expected
                            .version
                            .is_none_or(|version| contents.version == version)
                        && identity_ok => {}
                _ => {
                    self.leave(path, Left::Changed);
                    return false;
                }
            }
        }
        self.items.push(Item {
            path: path.to_owned(),
            how,
            store,
            contents: Some(contents),
            parent: Some(parent),
            doubt: None,
        });
        true
    }

    /// Something the removal may have to take that is not proven.
    pub fn doubt(&mut self, path: impl Into<PathBuf>, why: Doubt) {
        let path = path.into();
        match self.items.iter_mut().find(|i| i.path == path) {
            Some(item) => {
                item.doubt =
                    Some(
                        item.doubt
                            .map_or(why, |old| match (old.is_held(), why.is_held()) {
                                (true, false) => old,
                                (false, true) => why,
                                _ => old.min(why),
                            }),
                    );
            }
            None => self.items.push(Item {
                path,
                how: How::File,
                store: None,
                contents: None,
                parent: None,
                doubt: Some(why),
            }),
        }
    }

    /// A failure to look while planning: what it names (an I/O error's
    /// path), else `fallback`, could not be read.
    pub fn failed(&mut self, error: &Error, fallback: &Path) {
        self.doubt(failed_path(error, fallback), error_doubt(error));
    }

    /// Every item is proven.
    pub fn is_proven(&self) -> bool {
        self.items.iter().all(|i| i.doubt.is_none())
    }

    /// The proven items (what a proven commit removes), in commit order.
    pub fn proven(&self) -> impl Iterator<Item = &Path> {
        self.items
            .iter()
            .filter(|i| i.doubt.is_none())
            .map(|i| i.path.as_path())
    }

    /// The number of files this plan can remove, including files inside folders.
    pub fn file_count(&self) -> usize {
        if !self.is_proven() {
            return 0;
        }
        self.items
            .iter()
            .filter_map(|item| item.contents.as_ref())
            .map(Contents::file_count)
            .sum()
    }

    /// How many items it holds, proven or not.
    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Keep ownership records until their dependent data and records are gone.
    /// Order zero is data removed before the record change. Higher orders are
    /// evidence released afterward. Plan each evidence folder's data separately.
    pub(crate) fn keep_record_inputs(
        &mut self,
        order: impl Fn(&Path) -> u8,
        is_record: impl Fn(&Path, &std::ffi::OsStr) -> bool,
    ) {
        let folders: Vec<_> = self
            .items
            .iter()
            .filter(|item| item.how == How::Folder && item.doubt.is_none() && order(&item.path) > 0)
            .map(|item| item.path.clone())
            .collect();
        for dir in folders {
            match super::entries(&dir) {
                Ok(entries) => {
                    for entry in entries {
                        if !is_record(&dir, &entry.file_name()) {
                            self.entry(&entry.path());
                        }
                    }
                }
                Err(e) => self.failed(&e, &dir),
            }
        }
        self.order_by(order);
    }

    /// The entry a commit of this plan records: `None` when it is proven.
    pub fn pending(&self) -> Option<PendingEntry> {
        if self.is_proven() {
            return None;
        }
        Some(
            self.entry_of(
                self.items
                    .iter()
                    .filter_map(|i| i.doubt.map(|d| (i.path.clone(), d)))
                    .collect(),
            ),
        )
    }

    fn entry_of(&self, items: Vec<(PathBuf, Doubt)>) -> PendingEntry {
        let mut entry = PendingEntry {
            target: self.target.clone(),
            title: self.title.clone(),
            items: items
                .into_iter()
                .map(|(path, reason)| PendingItem { path, reason })
                .collect(),
            advice: ADVICE.to_owned(),
            at: crate::schema::now(),
            profile: None,
            origin_profile: None,
            dismissed_at: None,
            identity: Default::default(),
            capture_files: self
                .items
                .iter()
                .filter(|_| self.started())
                .find_map(|item| {
                    if matches!(item.how, How::Capture(_)) {
                        item.contents
                            .as_ref()
                            .map(|contents| Box::new(contents.capture_files()))
                    } else {
                        None
                    }
                }),
            delete_now: self.delete_now,
            untouched: self.untouched,
            preview_only: false,
        };
        entry
            .identity
            .forget_action_ids
            .clone_from(&self.forget_action_ids);
        if self.started() && matches!(self.target, Target::Person(_) | Target::Voice(_)) {
            entry.identity.forget_meetings = Some(self.meeting_index.iter().cloned().collect());
        }
        entry
            .identity
            .manual_actions
            .clone_from(&self.manual_actions);
        entry.set_advice_in(self.library_root.as_deref());
        entry
    }
}

fn failed_path(error: &Error, fallback: &Path) -> PathBuf {
    match error {
        Error::Io { context, .. } if Path::new(context).is_absolute() => PathBuf::from(context),
        _ => fallback.to_owned(),
    }
}

impl How {
    fn accepts(&self) -> fn(&fs::Metadata) -> bool {
        match self {
            Self::File => fs::Metadata::is_file,
            Self::Folder | Self::EmptyFolder | Self::Capture(_) => fs::Metadata::is_dir,
        }
    }
}

/// A store root resolved before planning unlinks. The configured root may
/// be a symlink, but no component below it can be one.
#[derive(Clone, Debug, Serialize)]
pub struct StoreRoot {
    path: PathBuf,
    canonical: PathBuf,
    #[serde(skip)]
    identity: Option<FileIdentity>,
}

/// A playback file opened through its store and checked against the ledger.
#[derive(Debug)]
pub struct OpenPlaybackCache {
    root: StoreRoot,
    path: PathBuf,
    stamp: Stamp,
    file: fs::File,
}

impl OpenPlaybackCache {
    /// Does the cache path still name the same file version?
    pub fn is_current(&self) -> bool {
        self.current_parent()
            .and_then(|(parent, name)| parent.entry(name).ok())
            == Some(self.stamp)
    }

    fn current_parent(&self) -> Option<(Dir, &std::ffi::OsStr)> {
        let root = StoreRoot::open(&self.root.path).ok()??;
        if root.canonical != self.root.canonical {
            return None;
        }
        Some((Dir::open(self.path.parent()?).ok()?, self.path.file_name()?))
    }

    /// The original verified handle for a child's first playback.
    pub fn clone_if_current(&self) -> Option<fs::File> {
        self.is_current()
            .then(|| self.file.try_clone().ok())
            .flatten()
    }

    /// Reopen the same version with an independent file position for a new child.
    pub fn reopen_if_current(&self) -> Option<fs::File> {
        let (parent, name) = self.current_parent()?;
        let (file, stamp) = parent.read_file(name).ok()?;
        (stamp == self.stamp).then_some(file)
    }

    /// Recheck the name at handoff and return the original, rewound handle.
    pub fn into_current_file(self) -> Option<fs::File> {
        self.is_current().then_some(self.file)
    }
}

pub(crate) fn copy_exclusive_tracked(
    path: &Path,
    source: &mut fs::File,
    destination_may_exist: &mut bool,
) -> std::io::Result<FileIdentity> {
    let folder = path.parent().expect("file parent");
    let folder = if folder.as_os_str().is_empty() {
        Path::new(".")
    } else {
        folder
    };
    Dir::open(&folder.canonicalize()?)?.copy_exclusive_tracked(
        path.file_name().expect("file name"),
        source,
        destination_may_exist,
    )
}

/// Returns `true` only when `path` is a regular file in its parent directory
/// with the same physical identity as `file` (never following symlinks, without
/// reading `path`'s data so it works under a Windows mandatory lock).
pub(crate) fn path_identifies_file(path: &Path, file: &fs::File) -> bool {
    let Ok(handle_id) = FileIdentity::from_file(file) else {
        return false;
    };
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return false;
    };
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    let Ok(canon_parent) = parent.canonicalize() else {
        return false;
    };
    let Ok(dir) = Dir::open(&canon_parent) else {
        return false;
    };
    let Ok(entry) = dir.entry(name) else {
        return false;
    };
    entry.kind == bound::Kind::File && entry.identity() == handle_id
}

/// Reads `path` via a nonblocking, no-follow regular-file open bounded by
/// `expected`'s exact byte length and returns its bytes only when both its
/// content mark and directory stamp match `expected`. Prevents a FIFO or
/// oversized replacement from blocking or exhausting memory before validation.
pub(crate) fn read_regular_matching_mark(
    path: &Path,
    expected: &crate::ledger::Mark,
) -> Result<Option<Vec<u8>>> {
    let crate::ledger::Mark::FullFile { len, .. } = expected else {
        return Ok(None);
    };
    let Some(parent) = path.parent() else {
        return Ok(None);
    };
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    let Some(store) = StoreRoot::open(parent)? else {
        return Ok(None);
    };
    let Ok(at) = store.bound_location(path) else {
        return Ok(None);
    };
    let dir_path = at.parent().expect("contained parent");
    let name = at.file_name().expect("contained name");
    let (file, stamp) = match Dir::open(dir_path).and_then(|dir| dir.read_file(name)) {
        Ok(opened) if opened.1.kind == bound::Kind::File => opened,
        Ok(_) => return Ok(None),
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(Error::io_at(path, e)),
    };
    if stamp.len != *len {
        return Ok(None);
    }
    let mut bytes = Vec::with_capacity((*len).min(1024 * 1024) as usize);
    file.take(len.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|e| Error::io_at(path, e))?;
    if bytes.len() as u64 != *len || crate::ledger::full_bytes_mark(&bytes) != *expected {
        return Ok(None);
    }
    if Dir::open(dir_path).and_then(|dir| dir.entry(name)).ok() != Some(stamp) {
        return Ok(None);
    }
    Ok(Some(bytes))
}

#[cfg(test)]
pub(crate) fn set_copy_exclusive_failpoint(fail_rollback: Option<bool>) {
    bound::set_copy_failpoint(fail_rollback);
}

/// Verified exclusive scratch file ready to be named under a short lock.
pub struct PreparedFile {
    dir: Dir,
    folder: PathBuf,
    name: std::ffi::OsString,
    scratch: Option<tempfile::NamedTempFile>,
    stamp: bound::Stamp,
    mark: crate::ledger::Mark,
}

impl PreparedFile {
    /// Re-checks the scratch identity and mark, then publishes it at `path`
    /// without replacing an existing file. Returns `Ok(None)` when `path` is
    /// already taken, keeping this scratch file ready for another name.
    pub fn publish(&mut self, dest: &StoreRoot, path: &Path) -> Result<Option<FileIdentity>> {
        self.publish_with(dest, path, bound::persist_noclobber)
    }

    #[doc(hidden)]
    pub fn publish_with(
        &mut self,
        dest: &StoreRoot,
        path: &Path,
        persist: impl FnOnce(
            tempfile::NamedTempFile,
            &Path,
        ) -> std::result::Result<fs::File, tempfile::PersistError>,
    ) -> Result<Option<FileIdentity>> {
        let at = dest.bound_location(path)?;
        let io = |e| Error::io_at(path, e);
        let dest_dir = Dir::open(at.parent().expect("contained parent")).map_err(io)?;
        self.publish_in(Some(&dest_dir), &at, path, persist)
    }

    fn unlink_scratch(&self) {
        if let Ok(stamp) = self.dir.entry(&self.name)
            && stamp.identity() == self.stamp.identity()
        {
            let _ = self.dir.unlink(&self.name, stamp);
        }
    }

    fn publish_in(
        &mut self,
        dest_dir: Option<&Dir>,
        at: &Path,
        label: &Path,
        persist: impl FnOnce(
            tempfile::NamedTempFile,
            &Path,
        ) -> std::result::Result<fs::File, tempfile::PersistError>,
    ) -> Result<Option<FileIdentity>> {
        let io = |e| Error::io_at(label, e);
        let current = self.dir.reopen(&self.folder).map_err(io)?;
        if current.stamp().map_err(io)?.identity() != self.dir.stamp().map_err(io)?.identity()
            || current.entry(&self.name).map_err(io)? != self.stamp
        {
            return Err(super::unproven(label, "changed while copying"));
        }
        let Some(scratch) = self.scratch.as_mut() else {
            return Err(Error::Internal("prepared file already published".into()));
        };
        if !self.mark.matches_handle(label, scratch.as_file_mut())? {
            return Err(super::unproven(label, "changed while copying"));
        }
        let scratch = self.scratch.take().expect("checked above");
        let target_dir = dest_dir.unwrap_or(&self.dir);
        let name = at.file_name().expect("contained name");
        let identity = match persist(scratch, at) {
            // A rename moves whatever the scratch name held by then.
            Ok(_) if target_dir.entry(name).map_err(io)?.identity() != self.stamp.identity() => {
                return Err(super::unproven(label, "changed while publishing"));
            }
            Ok(_) => self.stamp.identity(),
            Err(mut failure) => {
                let res = if crate::fsutil::publication_needs_copy(&failure.error) {
                    target_dir.copy_exclusive(name, failure.file.as_file_mut())
                } else {
                    Err(failure.error)
                };
                match res {
                    Ok(identity) => {
                        self.unlink_scratch();
                        identity
                    }
                    Err(error) => {
                        self.scratch = Some(failure.file);
                        if error.kind() == ErrorKind::AlreadyExists {
                            return Ok(None);
                        }
                        return Err(io(error));
                    }
                }
            }
        };
        target_dir.sync().map_err(io)?;
        Ok(Some(identity))
    }

    fn publish_replace(
        &mut self,
        dest: &Path,
        target_name: &std::ffi::OsStr,
        dir_identity: FileIdentity,
    ) -> Result<()> {
        let io = |e| Error::io_at(dest, e);
        let current = self
            .dir
            .reopen(&self.folder)
            .map_err(|_| destination_changed())?;
        if current.stamp().map_err(io)?.identity() != dir_identity {
            return Err(destination_changed());
        }
        if current.entry(&self.name).map_err(io)? != self.stamp {
            return Err(super::unproven(dest, "changed while copying"));
        }
        let Some(scratch) = self.scratch.as_mut() else {
            return Err(Error::Internal("prepared file already published".into()));
        };
        if !self.mark.matches_handle(dest, scratch.as_file_mut())? {
            return Err(super::unproven(dest, "changed while copying"));
        }
        let scratch = self.scratch.take().expect("checked above");
        if let Err(error) = self
            .dir
            .replace_file(scratch.as_file(), &self.name, target_name)
        {
            self.scratch = Some(scratch);
            return Err(io(error));
        }
        let published = self.dir.entry(target_name).map_err(io)?.identity();
        drop(scratch);
        if published != self.stamp.identity() {
            return Err(super::unproven(dest, "changed while publishing"));
        }
        self.dir.sync().map_err(io)?;
        Ok(())
    }
}

impl Drop for PreparedFile {
    fn drop(&mut self) {
        if self.scratch.take().is_some() {
            self.unlink_scratch();
        }
    }
}

fn prepare_verified_file(
    dir: Dir,
    folder: &Path,
    label: &Path,
    write_verified: impl FnOnce(&mut fs::File) -> Result<crate::ledger::Mark>,
) -> Result<PreparedFile> {
    let io = |e| Error::io_at(label, e);
    let mut scratch = tempfile::Builder::new()
        .prefix(".broscribe-copy-")
        .rand_bytes(16)
        .disable_cleanup(true)
        .make_in(folder, |tmp| {
            dir.create_file(tmp.file_name().expect("scratch name"))
        })
        .map_err(io)?;
    let name = scratch.path().file_name().expect("scratch name").to_owned();
    let result = (|| {
        let mark = write_verified(scratch.as_file_mut())?;
        crate::fsutil::sync_file(scratch.as_file()).map_err(io)?;
        // Read identity after the first write: macOS exFAT/FAT32 assigns a new
        // inode upon initial cluster allocation.
        let identity = FileIdentity::from_file(scratch.as_file()).map_err(io)?;
        let current = dir.reopen(folder).map_err(io)?;
        let stamp = current.entry(&name).map_err(io)?;
        if current.stamp().map_err(io)?.identity() != dir.stamp().map_err(io)?.identity()
            || stamp.identity() != identity
        {
            return Err(super::unproven(label, "changed while copying"));
        }
        Ok((mark, stamp))
    })();
    match result {
        Ok((mark, stamp)) => Ok(PreparedFile {
            dir,
            folder: folder.to_owned(),
            name,
            scratch: Some(scratch),
            stamp,
            mark,
        }),
        Err(error) => {
            if let Ok(identity) = FileIdentity::from_file(scratch.as_file())
                && let Ok(stamp) = dir.entry(&name)
                && stamp.identity() == identity
            {
                let _ = dir.unlink(&name, stamp);
            }
            Err(error)
        }
    }
}

fn publish_verified_file(
    dir: Dir,
    path: &Path,
    write_verified: impl FnOnce(&mut fs::File) -> Result<crate::ledger::Mark>,
) -> Result<crate::ledger::Mark> {
    let folder = path.parent().expect("contained parent");
    let mut prepared = prepare_verified_file(dir, folder, path, write_verified)?;
    let mark = prepared.mark.clone();
    prepared
        .publish_in(None, path, path, bound::persist_noclobber)?
        .ok_or_else(|| Error::AlreadyExists(path.display().to_string()))?;
    Ok(mark)
}

/// Verified destination folder outside the library and data folder, retained
/// across decode/export so swapping or symlinking its path mid-operation fails
/// closed without writing into a protected root.
pub struct CheckedExportDir {
    dir: Dir,
    path: PathBuf,
    stamp: bound::Stamp,
}

impl CheckedExportDir {
    pub fn open(canonical_parent: PathBuf) -> Result<Self> {
        let io = |e| Error::io_at(&canonical_parent, e);
        let dir = Dir::open_export(&canonical_parent).map_err(io)?;
        let stamp = dir.stamp().map_err(io)?;
        if stamp.kind != Kind::Folder {
            return Err(Error::InvalidInput(
                "choose an existing destination folder".into(),
            ));
        }
        Ok(Self {
            dir,
            path: canonical_parent,
            stamp,
        })
    }

    /// Resolves `out_dir` through symlinks, verifies it is an existing folder
    /// outside both `library` and `data_dir` via
    /// [`crate::export::outside_profile_parent`], and pins its physical
    /// directory identity through a no-follow walk.
    pub fn open_outside(data_dir: &Path, library: &Path, out_dir: &Path) -> Result<Self> {
        let invalid = || {
            Error::InvalidInput(
                "Choose an existing folder outside the BroScribe library and data folder.".into(),
            )
        };
        if out_dir.as_os_str().is_empty() {
            return Err(invalid());
        }
        let parent =
            crate::export::outside_profile_parent(data_dir, library, &out_dir.join("export"))?
                .ok_or_else(invalid)?;
        Self::open(parent).map_err(|error| match error {
            Error::Io { source, .. }
                if matches!(
                    source.kind(),
                    ErrorKind::NotFound | ErrorKind::NotADirectory | ErrorKind::InvalidInput
                ) =>
            {
                invalid()
            }
            other => other,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Stable physical identity of this verified directory, used to bind
    /// batch previews against equal-path directory replacement.
    pub fn identity(&self) -> FileIdentity {
        self.stamp.identity()
    }

    /// Whether `name` already exists (including symlinks) in this folder.
    pub fn entry_exists(&self, name: &std::ffi::OsStr) -> Result<bool> {
        validate_export_file_name(name)?;
        match self.dir.entry(name) {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
            Err(e) => Err(Error::io_at(&self.path.join(name), e)),
        }
    }

    fn reverify(&self, dest: &Path) -> Result<Dir> {
        let current = self
            .dir
            .reopen(&self.path)
            .map_err(|_| destination_changed())?;
        if current
            .stamp()
            .map_err(|e| Error::io_at(dest, e))?
            .identity()
            != self.stamp.identity()
        {
            return Err(destination_changed());
        }
        Ok(current)
    }

    /// Re-verifies this exact directory still sits at `self.path` without
    /// following symlinks or junctions, writes a private scratch file inside
    /// it, publishes `name` without clobbering (`persist_noclobber`), checks
    /// the published target identity through the pinned directory handle, and
    /// syncs the directory (mode 0600 on Unix; destination folder permissions
    /// on Windows).
    pub fn write_new_private_file(&self, name: &std::ffi::OsStr, bytes: &[u8]) -> Result<()> {
        validate_export_file_name(name)?;
        let dest = self.path.join(name);
        let io = |e| Error::io_at(&dest, e);
        let current = self.reverify(&dest)?;
        publish_verified_file(current, &dest, |file| {
            file.write_all(bytes).map_err(io)?;
            Ok(crate::ledger::bytes_mark(bytes))
        })?;
        Ok(())
    }

    /// Re-verifies this exact directory still sits at `self.path` without
    /// following symlinks or junctions, then writes and atomically replaces
    /// `name` bound to the pinned directory handle (`renameat` on Unix;
    /// `NtSetInformationFile` relative to `RootDirectory` on Windows) with
    /// directory sync (mode 0600 on Unix; destination folder permissions on
    /// Windows).
    pub fn write_private_file(&self, name: &std::ffi::OsStr, bytes: &[u8]) -> Result<()> {
        validate_export_file_name(name)?;
        let dest = self.path.join(name);
        let io = |e| Error::io_at(&dest, e);
        let current = self.reverify(&dest)?;
        let mut prepared = prepare_verified_file(current, &self.path, &dest, |file| {
            file.write_all(bytes).map_err(io)?;
            Ok(crate::ledger::bytes_mark(bytes))
        })?;
        prepared.publish_replace(&dest, name, self.stamp.identity())
    }
}

fn destination_changed() -> Error {
    Error::Service {
        code: "destination_changed",
        message: "The destination folder changed while saving the file.".into(),
    }
}

fn validate_export_file_name(name: &std::ffi::OsStr) -> Result<()> {
    let mut components = Path::new(name).components();
    let valid = matches!(components.next(), Some(std::path::Component::Normal(part)) if part == name)
        && components.next().is_none()
        && !name.is_empty()
        && !name
            .as_encoded_bytes()
            .iter()
            .any(|&b| b == 0 || b == b'/' || (cfg!(windows) && matches!(b, b'\\' | b':')));
    if valid {
        Ok(())
    } else {
        Err(Error::InvalidInput(
            if cfg!(windows) {
                "Choose a plain filename without folder separators or colons."
            } else {
                "Choose a plain filename without folder separators."
            }
            .into(),
        ))
    }
}

impl StoreRoot {
    pub fn open(path: &Path) -> Result<Option<Self>> {
        Ok(super::canonical_if_present(path)?.map(|canonical| {
            let identity = FileIdentity::from_dir(&canonical).ok();
            Self {
                path: path.to_owned(),
                canonical,
                identity,
            }
        }))
    }

    fn bound_location(&self, path: &Path) -> Result<PathBuf> {
        let relative = path.strip_prefix(&self.path).ok().filter(|relative| {
            relative.file_name().is_some()
                && relative
                    .components()
                    .all(|part| matches!(part, Component::Normal(_)))
        });
        relative
            .map(|relative| self.canonical.join(relative))
            .ok_or_else(|| super::unproven(path, Doubt::OwnerUnknown.words()))
    }

    /// Regular-file version reached inside this store without following links.
    pub fn file_version(&self, path: &Path) -> Option<FileVersion> {
        let at = self.bound_location(path).ok()?;
        let dir = at.parent()?;
        let name = at.file_name()?;
        let (_, stamp) = Dir::open(dir)
            .and_then(|parent| parent.read_file(name))
            .ok()?;
        (stamp.kind == Kind::File).then(|| FileVersion::from_stamp(stamp))
    }

    /// Read and mark a regular file through its directory, without following links.
    pub(crate) fn read_marked_bytes(
        &self,
        path: &Path,
    ) -> Result<Option<(Vec<u8>, crate::ledger::Mark)>> {
        let at = self.bound_location(path)?;
        let dir = at.parent().expect("contained parent");
        let name = at.file_name().expect("contained name");
        let (mut file, stamp) = match Dir::open(dir).and_then(|parent| parent.read_file(name)) {
            Ok(opened) if opened.1.kind == Kind::File => opened,
            Ok(_) => return Err(super::unproven(path, Doubt::NotRegular.words())),
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(Error::io_at(path, e)),
        };
        let mark = crate::ledger::opened_file_mark(path, &mut file)?;
        let mut bytes = Vec::new();
        file.rewind()
            .and_then(|()| file.read_to_end(&mut bytes))
            .map_err(|e| Error::io_at(path, e))?;
        if Dir::open(dir).and_then(|dir| dir.entry(name)).ok() != Some(stamp) {
            return Err(super::unproven(path, "changed while reading"));
        }
        Ok(Some((bytes, mark)))
    }

    /// Only the final name may hold selected screen text. Create the file
    /// exclusively, then let the owner record its proof before
    /// writing any text. Readers require the full mark, even after a crash.
    pub(crate) fn create_visual_text(
        &self,
        dir: &Path,
        bytes: &[u8],
        reserve: impl FnOnce(FileIdentity, &crate::ledger::Mark) -> Result<()>,
    ) -> Result<crate::ledger::Mark> {
        let path = dir.join(super::VISUAL_CONTEXT);
        let at = self.bound_location(&path)?;
        let io = |error| Error::io_at(&path, error);
        let parent = Dir::open(at.parent().expect("contained parent")).map_err(io)?;
        let name = at.file_name().expect("visual text name");
        let mark = crate::ledger::full_bytes_mark(bytes);
        let conflict = || crate::ledger::write_conflict(&path);
        let body = bytes.strip_prefix(b"{").ok_or_else(conflict)?;
        let mut file = parent.create_file(name).map_err(|error| {
            if error.kind() == ErrorKind::AlreadyExists {
                conflict()
            } else {
                io(error)
            }
        })?;
        // macOS exFAT and FAT32 assign a different inode on first cluster
        // allocation. Write only the constant JSON opener before taking it.
        let init = file.write_all(b"{");
        let identity = FileIdentity::from_single_link(&file)
            .map_err(io)?
            .ok_or_else(conflict)?;
        let rollback = |file: &fs::File, len: usize| {
            // Only our exact prefix, never a replacement or a new link.
            let prefix = crate::ledger::full_bytes_mark(&bytes[..len]);
            if FileIdentity::from_single_link(file).ok() == Some(Some(identity))
                && self
                    .remove_owned_file(&path, &prefix, identity)
                    .unwrap_or(false)
            {
                let _ = parent.sync();
            }
        };
        if let Err(error) = init {
            rollback(&file, 0);
            return Err(io(error));
        }
        if let Err(error) = reserve(identity, &mark) {
            // A failed sync can still leave the reservation visible.
            rollback(&file, 1);
            return Err(error);
        }
        if self.regular_file_info(&path)? != Some((identity, 1)) {
            return Err(conflict());
        }
        let (written, result) = crate::ledger::write_all_counting(&mut file, body);
        if let Err(error) = result {
            // On a short write (for example a full disk) we still know
            // exactly how much of this selection reached this handle.
            rollback(&file, 1 + written);
            return Err(io(error));
        }
        crate::fsutil::sync_file(&file).map_err(io)?;
        if !mark.matches_handle(&path, &mut file)? {
            return Err(conflict());
        }
        drop(file);
        parent.sync().map_err(io)?;
        if self.regular_file_info(&path)? != Some((identity, bytes.len() as u64)) {
            return Err(conflict());
        }
        Ok(mark)
    }

    /// After an interrupted transfer all bytes might be visible in the
    /// file cache even if the original writer never finished syncing them.
    pub(crate) fn sync_visual_text(&self, dir: &Path, expected: FileIdentity) -> Result<()> {
        let path = dir.join(super::VISUAL_CONTEXT);
        let io = |error| Error::io_at(&path, error);
        let Some((parent, name, stamp)) = self.regular_file_entry(&path)? else {
            return Err(crate::ledger::write_conflict(&path));
        };
        if !stamp
            .identity()
            .matches_persisted(expected, self.identity().map_err(io)?)
        {
            return Err(crate::ledger::write_conflict(&path));
        }
        parent.sync_existing_file(&name, stamp).map_err(io)
    }

    /// Publish an enrollment copy, creating at most its immediate parent.
    pub(crate) fn create_marked_file(
        &self,
        path: &Path,
        bytes: &[u8],
    ) -> Result<crate::ledger::Mark> {
        self.create_marked_file_with(path, bytes, |file| file.write_all(bytes))
    }

    fn create_marked_file_with(
        &self,
        path: &Path,
        bytes: &[u8],
        write_bytes: impl FnOnce(&mut fs::File) -> std::io::Result<()>,
    ) -> Result<crate::ledger::Mark> {
        let at = self.bound_location(path)?;
        let folder = at.parent().expect("contained parent");
        let open = || -> std::io::Result<Dir> {
            let dir = match Dir::open(folder) {
                Err(e) if e.kind() == ErrorKind::NotFound && folder != self.canonical => {
                    let parent = Dir::open(folder.parent().expect("contained grandparent"))?;
                    let child =
                        parent.create_child(folder.file_name().expect("contained folder"))?;
                    parent.sync()?;
                    child
                }
                result => result?,
            };
            Ok(dir)
        };
        let io = |e| Error::io_at(path, e);
        publish_verified_file(open().map_err(io)?, &at, |file| {
            write_bytes(file).map_err(io)?;
            file.rewind().map_err(io)?;
            let mut written = Vec::new();
            file.take(bytes.len() as u64 + 1)
                .read_to_end(&mut written)
                .map_err(io)?;
            if written != bytes {
                return Err(super::unproven(path, "changed while copying"));
            }
            Ok(crate::ledger::bytes_mark(bytes))
        })
    }

    /// Write and verify into an exclusive scratch file in this root so it can be
    /// published later under a short lock without repeating copies or hashes.
    pub fn prepare_verified_file(
        &self,
        label: &Path,
        write_verified: impl FnOnce(&mut fs::File) -> Result<crate::ledger::Mark>,
    ) -> Result<PreparedFile> {
        let dir = Dir::open(&self.canonical).map_err(|e| Error::io_at(label, e))?;
        prepare_verified_file(dir, &self.canonical, label, write_verified)
    }

    /// Write and verify through an exclusive scratch handle before naming the result.
    pub fn publish_verified_file(
        &self,
        path: &Path,
        write_verified: impl FnOnce(&mut fs::File) -> Result<crate::ledger::Mark>,
    ) -> Result<crate::ledger::Mark> {
        let at = self.bound_location(path)?;
        let dir =
            Dir::open(at.parent().expect("contained parent")).map_err(|e| Error::io_at(path, e))?;
        publish_verified_file(dir, &at, write_verified)
    }

    /// Checks a regular audio file inside this store without following links:
    /// rejects symlinks/non-regular files, checks `bytes` (when > 0) and
    /// `sha256` (when non-empty), and returns its stable [`FileVersion`].
    pub fn verified_audio_version(
        &self,
        path: &Path,
        sha256: &str,
        bytes: u64,
    ) -> Result<Option<FileVersion>> {
        let checked = match self.recheck(path, fs::Metadata::is_file) {
            Ok(Some(checked)) => checked,
            Ok(None) | Err(_) => return Ok(None),
        };
        let parent = Dir::open(checked.parent().expect("contained parent"))
            .map_err(|e| Error::io_at(path, e))?;
        let name = checked.file_name().expect("contained leaf");
        let (mut file, stamp) = match parent.read_file(name) {
            Ok(opened) => opened,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(Error::io_at(path, e)),
        };
        if stamp.kind != Kind::File
            || (bytes != 0 && file.metadata().map_err(|e| Error::io_at(path, e))?.len() != bytes)
        {
            return Ok(None);
        }
        if !sha256.is_empty() {
            let digest = crate::learning::hash_reader(&mut file, path)?;
            if crate::schema::hex(&digest) != sha256 {
                return Ok(None);
            }
        }
        if parent.entry(name).map_err(|e| Error::io_at(path, e))? != stamp {
            return Ok(None);
        }
        Ok(Some(FileVersion::from_stamp(stamp)))
    }

    /// Checks the canonical recording's full digest through a no-follow file handle.
    pub fn recording_matches(
        &self,
        path: &Path,
        recording: &crate::schema::Recording,
    ) -> Result<bool> {
        let checked = match self.recheck(path, fs::Metadata::is_file) {
            Ok(Some(checked)) => checked,
            Ok(None) => return Ok(false),
            Err((path, why)) => return Err(super::unproven(&path, why.words())),
        };
        let parent = Dir::open(checked.parent().expect("contained parent"))
            .map_err(|e| Error::io_at(path, e))?;
        let name = checked.file_name().expect("contained leaf");
        let (mut file, stamp) = parent.read_file(name).map_err(|e| Error::io_at(path, e))?;
        if stamp.kind != Kind::File
            || file.metadata().map_err(|e| Error::io_at(path, e))?.len() != recording.bytes
        {
            return Ok(false);
        }
        let digest = crate::learning::hash_reader(&mut file, path)?;
        Ok(crate::schema::hex(&digest) == recording.sha256
            && parent.entry(name).map_err(|e| Error::io_at(path, e))? == stamp)
    }

    pub(crate) fn open_playback_file(
        &self,
        path: &Path,
        mark: &crate::ledger::Mark,
    ) -> Option<OpenPlaybackCache> {
        let path = self.recheck(path, fs::Metadata::is_file).ok()??;
        let parent = Dir::open(path.parent()?).ok()?;
        let (mut file, stamp) = parent.read_file(path.file_name()?).ok()?;
        if stamp.kind != Kind::File
            || crate::ledger::opened_file_mark(&path, &mut file).ok()? != *mark
        {
            return None;
        }
        file.rewind().ok()?;
        Some(OpenPlaybackCache {
            root: self.clone(),
            path,
            stamp,
            file,
        })
    }

    /// Walk from the resolved root, checking each component before using it
    /// to reach its child. A missing component proves the entry absent.
    pub(crate) fn check(
        &self,
        path: &Path,
        accepts: fn(&fs::Metadata) -> bool,
    ) -> Result<Option<PathBuf>, (PathBuf, Doubt)> {
        let relative = path
            .strip_prefix(&self.path)
            .map_err(|_| (path.to_owned(), Doubt::OwnerUnknown))?;
        if relative.as_os_str().is_empty() {
            return Err((path.to_owned(), Doubt::OwnerUnknown));
        }
        let mut current = self.canonical.clone();
        let mut display = self.path.clone();
        for component in relative.components() {
            let Component::Normal(name) = component else {
                return Err((path.to_owned(), Doubt::OwnerUnknown));
            };
            if !store_component(&current, fs::Metadata::is_dir)
                .map_err(|doubt| (display.clone(), doubt))?
            {
                return Ok(None);
            }
            if !matches!(
                Path::new(name).components().next(),
                Some(Component::Normal(_))
            ) {
                return Err((path.to_owned(), Doubt::OwnerUnknown));
            }
            current.push(name);
            display.push(name);
        }
        let present = store_component(&current, accepts).map_err(|doubt| (display, doubt))?;
        Ok(present.then_some(current))
    }

    /// Remove an unchanged playback entry through its open parent.
    pub fn remove_file(&self, path: &Path, expected: &crate::ledger::Mark) -> Result<bool> {
        self.verify_or_remove_file(path, expected, None, true)
    }

    /// Remove a marked file only when it is also the writer's original file.
    pub fn remove_owned_file(
        &self,
        path: &Path,
        expected: &crate::ledger::Mark,
        identity: FileIdentity,
    ) -> Result<bool> {
        self.verify_or_remove_file(path, expected, Some(identity), true)
    }

    pub(crate) fn identity(&self) -> std::io::Result<FileIdentity> {
        Dir::open(&self.canonical)?.stamp().map(Stamp::identity)
    }

    /// Checks the same identity and content stamp for a removal preview.
    pub fn verify_or_remove_file(
        &self,
        path: &Path,
        expected: &crate::ledger::Mark,
        identity: Option<FileIdentity>,
        remove: bool,
    ) -> Result<bool> {
        let checked = match self.recheck(path, fs::Metadata::is_file) {
            Ok(Some(path)) => path,
            Ok(None) => return Ok(false),
            Err((path, why)) => return Err(super::unproven(&path, why.words())),
        };
        let remove = || {
            let parent = Dir::open(checked.parent().expect("contained parent"))?;
            let name = checked.file_name().expect("contained leaf");
            let version = parent.entry(name)?;
            if version.kind != Kind::File {
                return Err(std::io::ErrorKind::InvalidData.into());
            }
            if let Some(expected) = identity {
                let store_identity = self.identity()?;
                if !version
                    .identity()
                    .matches_persisted(expected, store_identity)
                {
                    return Ok(false);
                }
            }
            if hash_file_for(&parent, &checked, version, expected.is_full_file())
                .as_ref()
                .ok()
                != Some(expected)
            {
                return Err(std::io::Error::other(
                    "playback entry changed or could not be read",
                ));
            }
            if remove {
                parent.unlink(name, version)?;
            }
            Ok(true)
        };
        match remove() {
            Ok(removed) => Ok(removed),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
            Err(error) => Err(Error::io_at(path, error)),
        }
    }

    /// Pin only the original single-link sidecar with all its bytes intact.
    /// A mismatch is a changed file, not a read error. The unlink rechecks
    /// the same stamp through the parent used for the hash.
    pub(crate) fn pin_matching_sidecar(
        &self,
        path: &Path,
        expected: &crate::ledger::Mark,
        identity: FileIdentity,
    ) -> Result<Option<PinnedRemoval>> {
        let Some((parent, name, version)) = self.regular_file_entry(path)? else {
            return Ok(None);
        };
        let store = self.identity().map_err(|e| Error::io_at(path, e))?;
        if !version.identity().matches_persisted(identity, store)
            || hash_file_for(&parent, path, version, true)? != *expected
        {
            return Ok(None);
        }
        Ok(Some(PinnedRemoval {
            path: path.to_owned(),
            parent,
            name,
            version,
        }))
    }

    /// Verifies `path` is a regular, non-symlink, single-link file inside this
    /// store and returns its live `(`[`FileIdentity`]`, byte_len)` (`Ok(None)`
    /// when absent).
    pub(crate) fn regular_file_info(&self, path: &Path) -> Result<Option<(FileIdentity, u64)>> {
        Ok(self
            .regular_file_entry(path)?
            .map(|(_, _, version)| (version.identity(), version.len())))
    }

    fn regular_file_entry(&self, path: &Path) -> Result<Option<(Dir, std::ffi::OsString, Stamp)>> {
        let checked = match self.recheck(path, fs::Metadata::is_file) {
            Ok(Some(path)) => path,
            Ok(None) => return Ok(None),
            Err((path, why)) => return Err(super::unproven(&path, why.words())),
        };
        let parent = Dir::open(checked.parent().expect("contained parent"))
            .map_err(|e| Error::io_at(path, e))?;
        let name = checked.file_name().expect("contained leaf");
        let (version, links) = match parent.entry_with_links(name) {
            Ok(info) => info,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(Error::io_at(path, error)),
        };
        if version.kind != Kind::File {
            return Err(super::unproven(path, Doubt::NotRegular.words()));
        }
        if links > 1 {
            return Err(super::unproven(path, Doubt::OwnerUnknown.words()));
        }
        Ok(Some((parent, name.to_os_string(), version)))
    }

    /// Reads a regular, non-symlink, single-link file inside this store without
    /// following links or blocking on special files (`Ok(None)` when absent).
    pub(crate) fn read_regular_file_optional(&self, path: &Path) -> Result<Option<Vec<u8>>> {
        self.read_regular_file_bounded(path, None)
            .map(|entry| entry.map(|(_, bytes)| bytes))
    }

    /// Reads at most `max_bytes` from a regular, non-symlink, single-link file
    /// inside this store without following links or blocking on special files
    /// (`Ok(None)` when absent).
    pub(crate) fn read_regular_file_prefix(
        &self,
        path: &Path,
        max_bytes: usize,
    ) -> Result<Option<Vec<u8>>> {
        self.read_regular_file_bounded(path, Some(max_bytes))
            .map(|entry| entry.map(|(_, bytes)| bytes))
    }

    /// Return the complete file only if the same version is still present
    /// after reading. Keep the stamp from the handle that supplied the bytes.
    pub(crate) fn read_versioned_file(
        &self,
        path: &Path,
        limit: usize,
    ) -> Result<Option<(FileVersion, Vec<u8>)>> {
        let Some((version, bytes)) =
            self.read_regular_file_bounded(path, Some(limit.saturating_add(1)))?
        else {
            return Ok(None);
        };
        let stamp = FileVersion::from_stamp(version);
        if bytes.len() > limit
            || bytes.len() as u64 != version.len()
            || self.file_version(path) != Some(stamp)
        {
            return Err(super::unproven(path, "oversized or changed while reading"));
        }
        Ok(Some((stamp, bytes)))
    }

    fn read_regular_file_bounded(
        &self,
        path: &Path,
        max_bytes: Option<usize>,
    ) -> Result<Option<(Stamp, Vec<u8>)>> {
        use std::io::Read as _;

        let checked = match self.recheck(path, fs::Metadata::is_file) {
            Ok(Some(path)) => path,
            Ok(None) => return Ok(None),
            Err((path, why)) => return Err(super::unproven(&path, why.words())),
        };
        let parent = Dir::open(checked.parent().expect("contained parent"))
            .map_err(|e| Error::io_at(path, e))?;
        let name = checked.file_name().expect("contained leaf");
        let (mut file, version, links) = match parent.read_file_with_links(name) {
            Ok(opened) => opened,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(Error::io_at(path, error)),
        };
        if version.kind != Kind::File {
            return Err(super::unproven(path, Doubt::NotRegular.words()));
        }
        if links > 1 {
            return Err(super::unproven(path, Doubt::OwnerUnknown.words()));
        }
        let mut bytes =
            Vec::with_capacity((max_bytes.unwrap_or(0) as u64).min(version.len()) as usize);
        match max_bytes {
            Some(limit) => file.take(limit as u64).read_to_end(&mut bytes),
            None => file.read_to_end(&mut bytes),
        }
        .map_err(|e| Error::io_at(path, e))?;
        Ok(Some((version, bytes)))
    }

    /// Verifies a regular, single-link file inside this store against its
    /// expected [`FileIdentity`] (and zero-byte length when `require_empty` is
    /// set) and prepares a bound unlink handle without modifying disk. Refuses
    /// changed files, non-empty files when `require_empty`, and files that
    /// appeared without an expected identity (`expected == None`).
    pub(crate) fn prepare_pinned_removal(
        &self,
        path: &Path,
        expected: Option<FileIdentity>,
        require_empty: bool,
    ) -> Result<Option<PinnedRemoval>> {
        let Some((parent, name, version)) = self.regular_file_entry(path)? else {
            return Ok(None);
        };
        if require_empty && version.len() != 0 {
            return Err(super::unproven(path, "rollback journal is not empty"));
        }
        match expected {
            Some(want) if version.identity() != want => {
                return Err(super::unproven(path, "changed before removal"));
            }
            None => {
                return Err(super::unproven(path, "appeared after inspection"));
            }
            Some(_) => {}
        }
        Ok(Some(PinnedRemoval {
            path: path.to_owned(),
            parent,
            name,
            version,
        }))
    }

    /// Filters `dirs` to existing non-symlink directories strictly contained
    /// within `root` (never crossing symlinks at any component).
    pub(crate) fn contained_dirs(root: &Path, dirs: Vec<PathBuf>) -> Result<Vec<PathBuf>> {
        Self::filter_contained_dirs(root, dirs, false)
    }

    /// Like [`Self::contained_dirs`], also admitting `root` itself once
    /// revalidated as the same directory (for library roots that hold direct
    /// atomic writes). Descendants still use the strict symlink-free check.
    pub(crate) fn contained_dirs_with_root(
        root: &Path,
        dirs: Vec<PathBuf>,
    ) -> Result<Vec<PathBuf>> {
        Self::filter_contained_dirs(root, dirs, true)
    }

    fn filter_contained_dirs(
        root: &Path,
        dirs: Vec<PathBuf>,
        allow_root: bool,
    ) -> Result<Vec<PathBuf>> {
        let Some(store) = Self::open(root)? else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        for dir in dirs {
            if matches!(store.recheck_dir(&dir, allow_root), Ok(Some(_))) {
                out.push(dir);
            }
        }
        Ok(out)
    }

    /// Revalidates `dir` as a non-symlink directory contained in this store,
    /// admitting `self.path` itself only when `allow_root` is true and the
    /// opened root still resolves to the exact same directory identity.
    pub(crate) fn recheck_dir(
        &self,
        dir: &Path,
        allow_root: bool,
    ) -> Result<Option<PathBuf>, (PathBuf, Doubt)> {
        if allow_root && dir == self.path {
            self.recheck_root_dir()
        } else {
            self.recheck(dir, fs::Metadata::is_dir)
        }
    }

    fn recheck_root_dir(&self) -> Result<Option<PathBuf>, (PathBuf, Doubt)> {
        if !self.root_present()? {
            return Ok(None);
        }
        match super::canonical_if_present(&self.path) {
            Ok(Some(resolved)) if resolved == self.canonical => {}
            Ok(Some(_)) => return Err((self.path.clone(), Doubt::NotRegular)),
            Ok(None) => return Ok(None),
            Err(_) => return Err((self.path.clone(), Doubt::Unreadable)),
        }
        if !store_component(&self.canonical, fs::Metadata::is_dir)
            .map_err(|doubt| (self.path.clone(), doubt))?
        {
            return Ok(None);
        }
        let Some(expected_id) = self.identity else {
            return Err((self.path.clone(), Doubt::NotRegular));
        };
        match FileIdentity::from_dir(&self.canonical) {
            Ok(actual_id) if actual_id == expected_id => Ok(Some(self.canonical.clone())),
            Ok(_) => Err((self.path.clone(), Doubt::NotRegular)),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(_) => Err((self.path.clone(), Doubt::Unreadable)),
        }
    }

    /// Removes dead-writer atomic-write temporaries directly inside `dir` only
    /// while `dir` and every removed file remain strictly inside this store
    /// without crossing symlinks. `allow_root` permits sweeping direct
    /// children of `self.path` itself once the root is revalidated unchanged.
    pub(crate) fn sweep_orphan_temps_in(
        &self,
        dir: &Path,
        allow_root: bool,
        probe: &dyn crate::process::ProcessProbe,
        min_age: std::time::Duration,
    ) -> Result<usize> {
        let Some(checked_dir) = (match self.recheck_dir(dir, allow_root) {
            Ok(found) => found,
            Err(_) => return Ok(0),
        }) else {
            return Ok(0);
        };
        let mut removed = 0;
        for path in crate::fsutil::orphan_temps(&checked_dir, probe, min_age)? {
            let Some(name) = path.file_name() else {
                continue;
            };
            if !matches!(
                self.recheck_dir(dir, allow_root),
                Ok(Some(ref current)) if current == &checked_dir
            ) {
                break;
            }
            let candidate = dir.join(name);
            if let Ok(true) = self.remove_regular_file(&candidate) {
                removed += 1;
            }
        }
        Ok(removed)
    }

    /// Removes a previously previewed orphan temporary inside this store only
    /// when every path component stays free of symlinks and the file still
    /// matches `expected_id`.
    pub(crate) fn remove_pinned_orphan_temp(
        &self,
        path: &Path,
        expected_id: Option<FileIdentity>,
    ) -> Result<bool> {
        let Some(pinned) = (match self.prepare_pinned_removal(path, expected_id, false) {
            Ok(pinned) => pinned,
            Err(_) => return Ok(false),
        }) else {
            return Ok(false);
        };
        pinned.unlink()
    }

    /// Remove an ordinary file (never following symlinks) through its open parent.
    pub fn remove_regular_file(&self, path: &Path) -> Result<bool> {
        let checked = match self.recheck(path, fs::Metadata::is_file) {
            Ok(Some(path)) => path,
            Ok(None) => return Ok(false),
            Err((path, why)) => return Err(super::unproven(&path, why.words())),
        };
        let remove = || {
            let parent = Dir::open(checked.parent().expect("contained parent"))?;
            let name = checked.file_name().expect("contained leaf");
            let version = parent.entry(name)?;
            if version.kind != Kind::File {
                return Err(std::io::ErrorKind::InvalidData.into());
            }
            parent.unlink(name, version)
        };
        match remove() {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
            Err(error) => Err(Error::io_at(path, error)),
        }
    }

    pub fn recheck(
        &self,
        path: &Path,
        accepts: fn(&fs::Metadata) -> bool,
    ) -> Result<Option<PathBuf>, (PathBuf, Doubt)> {
        if self.root_present()? {
            self.check(path, accepts)
        } else {
            Ok(None)
        }
    }

    fn root_present(&self) -> Result<bool, (PathBuf, Doubt)> {
        match super::canonical_if_present(&self.canonical) {
            Ok(Some(root)) if root == self.canonical => Ok(true),
            Ok(Some(_)) => Err((self.path.clone(), Doubt::NotRegular)),
            Ok(None) => Ok(false),
            Err(_) => Err((self.path.clone(), Doubt::Unreadable)),
        }
    }
}

/// Verified regular, single-link file bound to its open parent directory and
/// exact pre-removal [`Stamp`], ready to unlink in phase 2 after the whole
/// target set has passed validation.
pub(crate) struct PinnedRemoval {
    path: PathBuf,
    parent: Dir,
    name: std::ffi::OsString,
    version: bound::Stamp,
}

impl PinnedRemoval {
    pub(crate) fn unlink(self) -> Result<bool> {
        match self.parent.unlink(&self.name, self.version) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
            Err(error) => Err(Error::io_at(&self.path, error)),
        }
    }
}

fn store_component(
    path: &Path,
    ordinary: impl FnOnce(&fs::Metadata) -> bool,
) -> Result<bool, Doubt> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if !is_store_link(&metadata) && ordinary(&metadata) => Ok(true),
        Ok(_) => Err(Doubt::NotRegular),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(_) => Err(Doubt::Unreadable),
    }
}

fn is_store_link(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    metadata.is_symlink()
}

/// How a removal ended.
// A one-off return value, never stored in bulk; Windows paths make the
// pending entry larger than the lint's limit there.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Removed {
    /// Everything listed is gone and the record changed.
    Deleted { files: usize },
    /// Something listed remains ([`PendingEntry::items`]); `files` went
    /// before a failure stopped the commit (none when the plan had a doubt).
    Pending { entry: PendingEntry, files: usize },
}

impl Removed {
    pub fn is_deleted(&self) -> bool {
        matches!(self, Self::Deleted { .. })
    }

    /// How many items went.
    pub fn files(&self) -> usize {
        match self {
            Self::Deleted { files } | Self::Pending { files, .. } => *files,
        }
    }

    pub fn pending(&self) -> Option<&PendingEntry> {
        match self {
            Self::Pending { entry, .. } => Some(entry),
            Self::Deleted { .. } => None,
        }
    }
}

/// Carries out a decided removal under the library lock (`tx`) and the
/// cleanup fence. A blocked plan only saves a pending entry. A proven
/// plan syncs a retry-only entry, unlinks any items ordered before
/// `record`, runs `record`, then unlinks the remaining items and takes
/// the pending entry off. Queue entries are unlinked under the queue lock.
/// A failed unlink or record change leaves the target pending. This is the only code that
/// unlinks a recording-derived or person-derived file.
pub fn remove(
    tx: &mut WriteTx<'_>,
    planned: Planned<Removal>,
    record: impl FnOnce(&mut WriteTx<'_>) -> Result<()>,
) -> Result<Removed> {
    remove_prepared(tx, planned, |_| Ok(()), |tx, ()| record(tx))
}

/// Also returns the committed removal when saving its final progress fails.
pub fn remove_reporting_progress(
    tx: &mut WriteTx<'_>,
    planned: Planned<Removal>,
    record: impl FnOnce(&mut WriteTx<'_>) -> Result<()>,
    stop: Option<&mut Option<Error>>,
) -> Result<Removed> {
    remove_inner(tx, planned, |_| Ok(()), |tx, ()| record(tx), stop)
}

/// Runs a record preparation step after saving recovery and before unlinking.
pub(crate) fn remove_prepared<T>(
    tx: &mut WriteTx<'_>,
    planned: Planned<Removal>,
    prepare: impl FnOnce(&mut WriteTx<'_>) -> Result<T>,
    record: impl FnOnce(&mut WriteTx<'_>, T) -> Result<()>,
) -> Result<Removed> {
    remove_inner(tx, planned, prepare, record, None)
}

fn remove_inner<T>(
    tx: &mut WriteTx<'_>,
    planned: Planned<Removal>,
    prepare: impl FnOnce(&mut WriteTx<'_>) -> Result<T>,
    record: impl FnOnce(&mut WriteTx<'_>, T) -> Result<()>,
    stop: Option<&mut Option<Error>>,
) -> Result<Removed> {
    if !super::fence_held() {
        return Err(Error::Internal(
            "a removal committed outside the cleanup fence (cleanup::fenced)".into(),
        ));
    }
    let mut removal = planned.into_plan();
    let previous = pending_entry(tx.root(), &removal.target)?;
    if let Some(previous) = &previous {
        previous.check_profile(tx.library())?;
    }
    let mut newly_marked = Vec::new();
    if removal.is_proven() && !removal.meeting_index.is_empty() {
        let items: Vec<_> = removal
            .meeting_index
            .iter()
            .cloned()
            .map(crate::index::IndexItem::Meeting)
            .collect();
        match tx.index_changed_batch(&items) {
            Ok(added) => newly_marked = added,
            Err(error) => {
                removal.failed(&error, &tx.root().join(crate::paths::INDEX_DIR));
            }
        }
    }
    if let Some(entry) = removal.pending() {
        tx.index_unmark_batch(&newly_marked);
        let entry = put_pending(tx, &entry).map_err(pending_write_error)?;
        return Ok(Removed::Pending { entry, files: 0 });
    }
    let was_untouched = !removal.started() && previous.as_ref().is_none_or(|e| e.untouched);
    let writes_before = tx.record_writes();
    // Rewrite even an unchanged entry: a retry must be able to save its
    // progress before it can unlink anything.
    removal.mark_started();
    let mut paths: Vec<_> = removal
        .items
        .iter()
        .map(|item| (item.path.clone(), Doubt::Waiting))
        .collect();
    if paths.is_empty() {
        paths.push((removal.record.clone(), Doubt::Waiting));
    }
    let started = match store_pending(tx, &removal.entry_of(paths), true, false) {
        Ok(entry) => entry,
        Err(error) => {
            tx.index_unmark_batch(&newly_marked);
            return Err(pending_write_error(error));
        }
    };
    let (items, evidence) = removal
        .items
        .split_at(removal.record_after.unwrap_or(removal.items.len()));
    let mut files = 0;
    let mut left = Vec::new();
    let mut rollback_untouched = false;
    let result = if let Some(item) = removal.recheck_capture_proof(tx.library()) {
        left.push(item);
        tx.index_unmark_batch(&newly_marked);
        if was_untouched {
            removal.untouched = true;
            rollback_untouched = true;
        }
        Ok(())
    } else {
        match prepare(tx) {
            Ok(prepared) => {
                left = unlink_items(tx, items, &mut files)?;
                if left.is_empty() {
                    record(tx, prepared)
                } else {
                    Ok(())
                }
            }
            Err(e) => Err(e),
        }
    };
    if let Err(e) = result {
        tracing::warn!(target = %removal.target, code = e.code(), "a removal's record change failed");
        left.push((failed_path(&e, &removal.record), Doubt::NotUpdated));
        if matches!(removal.target, Target::Recording(_))
            && files == 0
            && tx.record_writes() == writes_before
        {
            for item in &newly_marked {
                tx.index_unmark(item);
            }
            if was_untouched {
                removal.untouched = true;
                rollback_untouched = true;
            }
        }
    } else if left.is_empty() {
        left = unlink_items(tx, evidence, &mut files)?;
        if !matches!(removal.target, Target::Recording(_)) {
            // Still-needed evidence must never be in the list to move out.
            left.truncate(1);
        }
    }
    let (progress, error) = if left.is_empty() {
        let mut done = vec![removal.target.clone()];
        if let Target::Person(id) = &removal.target {
            // Their voice went with them.
            done.push(Target::Voice(id.clone()));
        }
        if let Err(error) = clear_pending(tx, &done) {
            (Removed::Deleted { files }, error)
        } else {
            return Ok(Removed::Deleted { files });
        }
    } else {
        match store_pending(tx, &removal.entry_of(left), false, rollback_untouched) {
            Ok(entry) => return Ok(Removed::Pending { entry, files }),
            Err(error) => (
                Removed::Pending {
                    entry: started,
                    files,
                },
                error,
            ),
        }
    };
    let Some(stop) = stop else { return Err(error) };
    *stop = Some(Error::Service {
        code: super::RECOVERY_PROGRESS_UNWRITABLE,
        message: format!("Couldn't save removal progress ({PENDING_FILE}). {error}"),
    });
    Ok(progress)
}

fn error_doubt(error: &Error) -> Doubt {
    match error {
        Error::Io { source, .. } if source.kind() == ErrorKind::InvalidData => Doubt::OwnerUnknown,
        Error::Schema(_) | Error::Decode(_) => Doubt::Damaged,
        _ => Doubt::Unreadable,
    }
}

fn pending_write_error(error: Error) -> Error {
    match error {
        Error::Io { source, .. } => Error::Service {
            code: super::RECOVERY_UNWRITABLE,
            message: format!(
                "Couldn't save the library's cleanup recovery record ({PENDING_FILE}). {source}"
            ),
        },
        other => other,
    }
}

fn unlink_items(
    tx: &WriteTx<'_>,
    items: &[Item],
    files: &mut usize,
) -> Result<Vec<(PathBuf, Doubt)>> {
    let queue_dir = tx.root().join(crate::paths::QUEUE_DIR);
    let queue_item = items.iter().find(|i| i.path.starts_with(&queue_dir));
    if let Some(store) = queue_item.and_then(|item| item.store.as_ref())
        && let Err(doubt) = store.recheck(&queue_dir, fs::Metadata::is_dir)
    {
        return Ok(vec![doubt]);
    }
    let _guard = if queue_item.is_some() {
        crate::queue::Queue::open_existing(tx.root())?
            .map(|q| q.lock_for_maintenance())
            .transpose()?
    } else {
        None
    };
    let mut left: Vec<(PathBuf, Doubt)> = Vec::new();
    for item in items {
        if !left.is_empty() {
            left.push((item.path.clone(), Doubt::Waiting));
            continue;
        }
        if let Some(store) = &item.store {
            match store.recheck(&item.path, item.how.accepts()) {
                Ok(Some(_)) => {}
                Ok(None) => continue,
                Err(doubt) => {
                    left.push(doubt);
                    continue;
                }
            }
        }
        let (path, stamp) = item.parent.as_ref().expect("a proven item has a parent");
        if let How::Capture(mark) = &item.how
            && match mark {
                Some(mark) => {
                    crate::lifecycle::discard_capture_mark(path).as_ref().ok() != Some(mark)
                }
                None => !matches!(
                    super::present(&path.join(crate::lifecycle::SESSION_MANIFEST)),
                    Ok(false)
                ),
            }
        {
            left.push((item.path.clone(), Doubt::RetainedCapture));
            continue;
        }
        let contents = item
            .contents
            .as_ref()
            .expect("only proven items are unlinked");
        let remove = || {
            let parent = Dir::open(path.parent().expect("contained parent"))
                .map_err(|e| Error::io_at(path, e))?;
            bound::verify(parent.stamp().map_err(|e| Error::io_at(path, e))?, *stamp)
                .map_err(|e| Error::io_at(path, e))?;
            contents.remove(&parent, path, matches!(item.how, How::Capture(_)))
        };
        match remove() {
            Ok(removed) => *files += usize::from(removed),
            Err(e) => {
                tracing::warn!(code = e.code(), "a removal stopped");
                left.push((item.path.clone(), Doubt::NotRemoved));
            }
        }
    }
    Ok(left)
}

/// Every active pending removal of the library, excluding dismissed markers.
pub fn pending_entries(root: &Path) -> Result<Vec<PendingEntry>> {
    Ok(read_pending(root)?
        .into_iter()
        .filter(|entry| entry.dismissed_at.is_none())
        .collect())
}

pub(crate) fn dismissed_legacy_meetings(
    root: &Path,
) -> Result<std::collections::BTreeSet<MeetingId>> {
    Ok(read_pending(root)?
        .into_iter()
        .filter_map(|entry| match entry.target {
            Target::Meeting(id) if entry.dismissed_at.is_some() => Some(id),
            _ => None,
        })
        .collect())
}

pub(crate) fn discard_status(
    root: &Path,
    session: &str,
    journal: &Path,
) -> Result<(bool, Vec<Option<crate::lifecycle::DiscardDigest>>)> {
    let target = Target::Session(session.to_owned());
    let lib = crate::Library::for_cleanup_journal(root, journal);
    let mut pending = false;
    let mut dismissed = Vec::new();
    for entry in read_pending(root)?
        .into_iter()
        .filter(|entry| entry.target == target && entry.matches_discard_profile(&lib, journal))
    {
        if entry.dismissed_at.is_none() {
            pending = true;
        } else {
            dismissed.push(entry.identity.discard_digest);
        }
    }
    Ok((pending, dismissed))
}

/// Grouped per-session discard status from one read of `pending.json`:
/// `(has_active_request, dismissed_digests)`.
pub(crate) type SessionDiscardStatus = (bool, Vec<Option<crate::lifecycle::DiscardDigest>>);
pub(crate) type DiscardStatusMap = HashMap<String, SessionDiscardStatus>;

/// Reads `pending.json` once and groups matching session discard statuses by
/// session ID for batched callers ([`crate::lifecycle::DiscardStatusBatch`]).
pub(crate) fn discard_status_map(root: &Path, journal: &Path) -> Result<DiscardStatusMap> {
    let lib = crate::Library::for_cleanup_journal(root, journal);
    let mut out: DiscardStatusMap = HashMap::new();
    for entry in read_pending(root)? {
        let Target::Session(session) = &entry.target else {
            continue;
        };
        if !entry.matches_discard_profile(&lib, journal) {
            continue;
        }
        let status = out.entry(session.clone()).or_default();
        if entry.dismissed_at.is_none() {
            status.0 = true;
        } else {
            status.1.push(entry.identity.discard_digest);
        }
    }
    Ok(out)
}

type DiscardDismissals = Vec<Option<crate::lifecycle::DiscardDigest>>;

fn discard_receipt_path(
    root: &Path,
    journal: &Path,
    session: &str,
    profile: Option<&str>,
) -> PathBuf {
    let binding = profile.map_or_else(
        || crate::schema::sha256_hex(super::path_identity(journal).as_os_str().as_encoded_bytes()),
        |id| crate::schema::sha256_hex(format!("profile/{id}").as_bytes()),
    );
    root.join(".discard-dismissed")
        .join(binding)
        .join(crate::schema::sha256_hex(session.as_bytes()))
}

fn discard_receipt_paths(root: &Path, journal: &Path, session: &str) -> Vec<PathBuf> {
    let lib = crate::Library::for_cleanup_journal(root, journal);
    lib.job_profile()
        .into_iter()
        .map(|id| discard_receipt_path(root, journal, session, Some(id)))
        .chain(
            std::iter::once(journal.to_owned())
                .chain(lib.previous_cleanup_profiles())
                .map(|path| discard_receipt_path(root, &path, session, None)),
        )
        .collect()
}

pub(crate) fn discard_dismissals(
    root: &Path,
    journal: &Path,
    session: &str,
) -> Result<DiscardDismissals> {
    let mut receipts = Vec::new();
    for path in discard_receipt_paths(root, journal, session) {
        receipts.extend(read_discard_dismissals(&path)?);
    }
    Ok(receipts)
}

fn read_discard_dismissals(path: &Path) -> Result<DiscardDismissals> {
    match crate::fsutil::read_json(path) {
        Ok(dismissals) => Ok(dismissals),
        Err(Error::NotFound(_)) => Ok(Vec::new()),
        Err(error) => Err(error),
    }
}

fn record_discard_dismissal(root: &Path, entry: &PendingEntry, session: &str) -> Result<()> {
    let Some(journal) = entry.origin_profile.as_deref().or(entry.profile.as_deref()) else {
        return Ok(()); // A legacy entry without an origin has no session-local binding.
    };
    let path = discard_receipt_path(root, journal, session, entry.identity.profile_id.as_deref());
    let mut dismissals = read_discard_dismissals(&path)?;
    let digest = entry.identity.discard_digest;
    if !dismissals.contains(&digest) {
        dismissals.push(digest);
        crate::fsutil::create_dir_durable(path.parent().expect("receipt directory"))?;
        crate::fsutil::write_json_atomic(&path, &dismissals)?;
    }
    Ok(())
}

pub(crate) fn preserve_discard_history(lib: &crate::Library) -> Result<()> {
    if !read_pending(lib.root())?
        .iter()
        .any(|entry| matches!(entry.target, Target::Session(_)))
    {
        return Ok(());
    }
    lib.write(|tx| {
        for entry in read_pending(tx.root())? {
            if let Target::Session(session) = &entry.target {
                if entry.dismissed_at.is_some() {
                    record_discard_dismissal(tx.root(), &entry, session)?;
                } else if entry.check_profile(tx.library()).is_ok()
                    && let Some(journal) = tx.library().cleanup_profile()
                    && let Some(digest) = entry.identity.discard_digest.as_ref()
                {
                    crate::lifecycle::preserve_discard_fence(journal, session, digest)?;
                }
            }
        }
        Ok(())
    })
}

pub(crate) fn retire_unidentified_discard(
    tx: &WriteTx<'_>,
    journal: &Path,
    session: &str,
) -> Result<()> {
    let target = Target::Session(session.to_owned());
    let mut list = read_pending(tx.root())?;
    let size = list.len();
    list.retain(|entry| {
        entry.target != target
            || entry.dismissed_at.is_none()
            || entry.identity.discard_digest.is_some()
            || !entry.matches_discard_profile(tx.library(), journal)
    });
    if size != list.len() {
        write_pending(tx.root(), list)?;
    }
    for path in discard_receipt_paths(tx.root(), journal, session) {
        let mut dismissals = read_discard_dismissals(&path)?;
        if dismissals.contains(&None) {
            dismissals.retain(Option::is_some);
            crate::fsutil::write_json_atomic(&path, &dismissals)?;
        }
    }
    Ok(())
}

/// The latest dismissal whose marker may still be present on disk.
pub(crate) fn dismissed_at(
    root: &Path,
    target: &Target,
    journal: Option<&Path>,
) -> Result<Option<DateTime<FixedOffset>>> {
    Ok(read_pending(root)?
        .into_iter()
        .filter(|stored| {
            stored.target == *target
                && journal.is_none_or(|journal| {
                    super::path_identity(stored.discard_journal_root(journal))
                        == super::path_identity(journal)
                })
        })
        .filter_map(|stored| stored.dismissed_at.map(|at| *at))
        .max())
}

fn read_pending(root: &Path) -> Result<Vec<PendingEntry>> {
    #[cfg(any(test, all(debug_assertions, feature = "test-no-fsync")))]
    READ_PENDING_COUNT.set(READ_PENDING_COUNT.get() + 1);
    let path = root.join(PENDING_FILE);
    if super::present(&path)? && !super::regular_file(&path)? {
        return Err(Error::Service {
            code: "schema",
            message: DAMAGED_LIST.into(),
        });
    }
    match super::read_if_present(&path)? {
        Some(bytes) => {
            let mut entries: Vec<PendingEntry> =
                serde_json::from_slice(&bytes).map_err(|_| Error::Service {
                    code: "schema",
                    message: DAMAGED_LIST.into(),
                })?;
            for entry in &mut entries {
                // A receipt can outlive a restored list or a failed list write.
                if let Target::Session(session) = &entry.target
                    && let Some(journal) =
                        entry.origin_profile.as_deref().or(entry.profile.as_deref())
                    && entry.dismissed_at.is_none()
                    && read_discard_dismissals(&discard_receipt_path(
                        root,
                        journal,
                        session,
                        entry.identity.profile_id.as_deref(),
                    ))?
                    .contains(&entry.identity.discard_digest)
                {
                    entry.dismissed_at = Some(Box::new(entry.at));
                    entry.items.clear();
                    entry.capture_files = None;
                    entry.title = None;
                }
                if let Target::Recording(id) = &entry.target {
                    for item in &mut entry.items {
                        if matches!(item.reason, Doubt::Unreadable | Doubt::Damaged)
                            && item.path.strip_prefix(root).is_ok_and(|path| {
                                path.components().count() == 3
                                    && crate::lifecycle::meeting_id_of_folder(path).as_ref()
                                        == Some(id)
                            })
                        {
                            item.reason = Doubt::RestoreMeeting;
                        }
                    }
                }
                if entry.items.iter().any(|item| {
                    item.reason.is_held()
                        || item.reason.is_legacy()
                        || matches!(item.reason, Doubt::RestoreMeeting | Doubt::RestoreLedger)
                }) {
                    entry.set_advice_in(Some(root));
                }
            }
            Ok(entries)
        }
        None => Ok(Vec::new()),
    }
}

/// The pending entry of `target`, if any.
pub fn pending_entry(root: &Path, target: &Target) -> Result<Option<PendingEntry>> {
    Ok(pending_entries(root)?
        .into_iter()
        .find(|e| &e.target == target))
}

/// Records `entry`, replacing the target's earlier one.
pub fn put_pending(tx: &WriteTx<'_>, entry: &PendingEntry) -> Result<PendingEntry> {
    store_pending(tx, entry, false, false)
}

/// Records all `entries` in a single read and at most one write of
/// `pending.json`, replacing each target's earlier active entry in O(P + B).
///
/// The all-or-nothing guarantee applies strictly to pending-list publication:
/// for any item with [`Doubt::RestoreLedger`], `ledger::require_repair` writes
/// its durable repair marker beforehand as in [`put_pending`].
pub fn put_pending_batch(tx: &WriteTx<'_>, entries: &[PendingEntry]) -> Result<Vec<PendingEntry>> {
    if entries.is_empty() {
        return Ok(Vec::new());
    }
    let mut list = read_pending(tx.root())?;
    let mut active_idx: HashMap<Target, usize> = HashMap::new();
    for (idx, existing) in list.iter().enumerate() {
        if existing.dismissed_at.is_none() {
            active_idx.insert(existing.target.clone(), idx);
        }
    }
    let mut results = Vec::with_capacity(entries.len());
    let mut dirty = false;
    for raw in entries {
        let mut entry = normalize_pending_entry(tx, raw)?;
        if let Some(&idx) = active_idx.get(&entry.target) {
            let old = &list[idx];
            old.check_profile(tx.library())?;
            entry.untouched &= old.untouched;
            entry.inherit_bindings(old);
            if pending_entry_unchanged(old, &entry) {
                results.push(old.clone());
                continue;
            }
            list[idx] = entry.clone();
        } else {
            let idx = list.len();
            active_idx.insert(entry.target.clone(), idx);
            list.push(entry.clone());
        }
        dirty = true;
        results.push(entry);
    }
    if dirty {
        write_pending(tx.root(), list)?;
    }
    Ok(results)
}

fn normalize_pending_entry(tx: &WriteTx<'_>, raw: &PendingEntry) -> Result<PendingEntry> {
    let mut entry = raw.clone();
    if entry.is_meeting_preview() {
        entry.identity.manual_actions = None;
    }
    // The ledger's repair outlives this request (ledger::repair_file).
    let mut has_ledger_repair = false;
    for item in entry
        .items
        .iter()
        .filter(|i| i.reason == Doubt::RestoreLedger)
    {
        has_ledger_repair = true;
        crate::ledger::require_repair(&item.path)?;
    }
    if has_ledger_repair {
        entry.set_advice_in(Some(tx.root()));
    }
    entry.profile = tx.library().cleanup_profile().map(Path::to_owned);
    entry.identity.profile_id = tx
        .library()
        .job_profile()
        .filter(|_| tx.library().profile_location_confirmed())
        .map(Into::into);
    if let Target::Session(session) = &entry.target
        && let Some(journal) = tx.library().cleanup_profile()
    {
        entry.identity.discard_digest = crate::lifecycle::discard_digest(journal, session)
            .ok()
            .flatten();
    }
    Ok(entry)
}

fn pending_entry_unchanged(old: &PendingEntry, entry: &PendingEntry) -> bool {
    old.items == entry.items
        && old.title == entry.title
        && old.untouched == entry.untouched
        && old.delete_now == entry.delete_now
        && old.preview_only == entry.preview_only
        && old.advice == entry.advice
        && old.capture_files == entry.capture_files
        && old.profile == entry.profile
        && old.identity == entry.identity
}

fn store_pending(
    tx: &WriteTx<'_>,
    entry: &PendingEntry,
    rewrite: bool,
    rollback_untouched: bool,
) -> Result<PendingEntry> {
    let mut list = read_pending(tx.root())?;
    let mut entry = normalize_pending_entry(tx, entry)?;
    if let Some(old) = list
        .iter()
        .filter(|old| old.dismissed_at.is_none())
        .find(|old| old.target == entry.target)
    {
        old.check_profile(tx.library())?;
        if !rollback_untouched {
            entry.untouched &= old.untouched;
        }
        entry.inherit_bindings(old);
        if rollback_untouched {
            entry.capture_files = None;
        }
        if !rewrite && pending_entry_unchanged(old, &entry) {
            return Ok(old.clone());
        }
    }
    list.retain(|e| e.dismissed_at.is_some() || e.target != entry.target);
    list.push(entry.clone());
    write_pending(tx.root(), list)?;
    Ok(entry)
}

/// Takes the current profile's finished entries off the list.
pub fn clear_pending(tx: &WriteTx<'_>, targets: &[Target]) -> Result<()> {
    let mut list = read_pending(tx.root())?;
    let target_set: HashSet<&Target> = targets.iter().collect();
    let before = list.len();
    let mut scrub_title = false;
    for entry in &list {
        #[cfg(any(test, all(debug_assertions, feature = "test-no-fsync")))]
        CLEAR_PENDING_VISITS.set(CLEAR_PENDING_VISITS.get() + 1);
        if entry.dismissed_at.is_some()
            && entry.title.is_some()
            && target_set.contains(&entry.target)
        {
            scrub_title = true;
            break;
        }
    }
    list.retain(|e| {
        #[cfg(any(test, all(debug_assertions, feature = "test-no-fsync")))]
        CLEAR_PENDING_VISITS.set(CLEAR_PENDING_VISITS.get() + 1);
        e.dismissed_at.is_some()
            || !target_set.contains(&e.target)
            || e.check_profile(tx.library()).is_err()
    });
    if list.len() == before && !scrub_title {
        return Ok(());
    }
    write_pending(tx.root(), list)
}

/// Acknowledge a folder proved absent by index repair. Keep its ledger repair.
pub(crate) fn retire_manually_removed(
    tx: &WriteTx<'_>,
    ids: &std::collections::BTreeSet<MeetingId>,
) -> Result<()> {
    if ids.is_empty() {
        return Ok(());
    }
    let mut list = read_pending(tx.root())?;
    let mut changed = false;
    for entry in &mut list {
        if let Some(id) = entry.target.meeting()
            && ids.contains(id)
            && entry.dismissed_at.is_none()
            && entry.ledger_repair_meeting_in(tx.root()).is_some()
            && entry.check_profile(tx.library()).is_ok()
        {
            entry.dismissed_at = Some(Box::new(crate::schema::now()));
            entry.items.clear();
            changed = true;
        }
    }
    if changed {
        write_pending(tx.root(), list)?;
    }
    Ok(())
}

/// Withdraw exactly the confirmed request. Keep a durable acknowledgement
/// for markers that would otherwise recreate it, without touching those files.
pub fn dismiss_foreign(tx: &WriteTx<'_>, entry: &PendingEntry) -> Result<()> {
    if !entry.can_dismiss_foreign(tx.library()) {
        return Err(Error::Service {
            code: "cleanup_cannot_dismiss",
            message: "This removal belongs to the current profile.".into(),
        });
    }
    let mut list = read_pending(tx.root())?;
    let index = list
        .iter()
        .position(|current| current == entry)
        .ok_or_else(|| Error::Service {
            code: "cleanup_not_pending",
            message: "That cleanup entry is no longer pending. Check the current list.".into(),
        })?;
    if let Target::Session(session) = &entry.target {
        record_discard_dismissal(tx.root(), entry, session)?;
    }
    if matches!(entry.target, Target::Session(_)) || entry.legacy_meeting() {
        list[index].dismissed_at = Some(Box::new(crate::schema::now()));
        list[index].items.clear();
        list[index].capture_files = None;
    } else {
        list.remove(index);
    }
    write_pending(tx.root(), list)
}

pub fn dismiss(tx: &WriteTx<'_>, entry: &PendingEntry) -> Result<()> {
    entry.check_profile(tx.library())?;
    if !entry.clone().for_profile(tx.library()).can_dismiss() {
        return Err(Error::Service {
            code: "cleanup_cannot_dismiss",
            message: if matches!(entry.target, Target::Session(_)) {
                "Choose Try again to finish discarding this recording."
            } else {
                "This removal already started. It can only be retried."
            }
            .into(),
        });
    }
    if let Target::Session(session) = &entry.target
        && let Some(journal) = tx.library().cleanup_profile()
    {
        let digest = crate::lifecycle::discard_digest(journal, session)?;
        if digest.is_none() || digest.as_ref() != entry.identity.discard_digest.as_ref() {
            return Err(Error::Service {
                code: "cleanup_not_pending",
                message: "The discard request changed. Check the current list.".into(),
            });
        }
        record_discard_dismissal(tx.root(), entry, session)?;
    }
    clear_pending(tx, std::slice::from_ref(&entry.target))
}

fn write_pending(root: &Path, mut list: Vec<PendingEntry>) -> Result<()> {
    #[cfg(any(test, all(debug_assertions, feature = "test-no-fsync")))]
    WRITE_PENDING_COUNT.set(WRITE_PENDING_COUNT.get() + 1);
    for entry in &mut list {
        if entry.dismissed_at.is_some() {
            entry.title = None;
        }
    }
    list.sort_by(|a, b| a.target.cmp(&b.target));
    let path = root.join(PENDING_FILE);
    if list.is_empty() {
        return match fs::remove_file(&path) {
            Ok(()) => crate::fsutil::sync_dir(root),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
            Err(e) => Err(Error::io_at(&path, e)),
        };
    }
    crate::fsutil::write_json_atomic(&path, &list)
}

#[cfg(test)]
mod tests;
