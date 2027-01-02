//! Local access to separately authorized excerpts and crops. No legacy
//! fallback, transcript integration or outbound serialization.

use super::{Lifetime, SelectionFile, tracked_entry};
use crate::cleanup::{FileIdentity, StoreRoot};
use crate::config::VisualAppId;
use crate::ledger::{Mark, Owner, Store};
use crate::schema::{self, ProcessingStatus};
use crate::{Library, MeetingId, Result, WriteTx, lifecycle, maintenance};
use chrono::{DateTime, FixedOffset};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};

mod consent;
mod copies;
mod crops;
mod expiry;
mod search;
mod transfer;
pub use consent::SelectionPreview;
pub use copies::{
    ScreenCopies, ScreenCopy, ScreenDestination, save_screen_copy, screen_copies,
    validate_screen_edit,
};
pub use crops::{ApprovedCrops, Crop, CropPreview, selected_crops_revision, with_selected_crops};
pub use expiry::expire_journal_text;
pub use search::{ScreenHit, ScreenIndex, ScreenReference};
pub(crate) use transfer::transfer_selected_text;

const MAX_FILE_BYTES: usize = 1024 * 1024;
const MAX_EXCERPTS: usize = 1024;
const MAX_EXCERPT_BYTES: usize = 160;

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Area {
    Window,
    Region,
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Method {
    Accessibility,
    LocalOcr,
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExcerptKind {
    Title,
    Ticket,
    Row,
    Code,
}

/// One selected cue. Times refer to the first and last samples on the
/// pause-adjusted recording clock. Never attribute a cue to a speaker.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Excerpt {
    pub id: NonZeroU64,
    pub revision: NonZeroU64,
    pub app: VisualAppId,
    pub area: Area,
    pub method: Method,
    pub kind: ExcerptKind,
    pub first_ms: u64,
    pub last_ms: u64,
    pub text: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    version: u32,
    // The final recording job assigns the meeting after capture.
    meeting: Option<MeetingId>,
    profile: String,
    session: String,
    started_at: DateTime<FixedOffset>,
    // Reprocessing can replace the meeting's duration with the decoded
    // audio length. Keep sample positions on the original capture clock.
    capture_ms: NonZeroU64,
    expires_at: DateTime<FixedOffset>,
    excerpts: Vec<Excerpt>,
}

impl Document {
    fn valid_for(&self, recording: &Recording, meeting: Option<&MeetingId>) -> bool {
        self.version == 1
            && self.meeting.as_ref() == meeting
            && self.profile == recording.profile
            && self.session == recording.session
            && self.started_at == recording.started_at
            && self.expires_at > self.started_at
            && self.valid_excerpts()
            && schema::now() < self.expires_at
    }

    fn valid_excerpts(&self) -> bool {
        let mut ids = BTreeSet::new();
        (1..=MAX_EXCERPTS).contains(&self.excerpts.len())
            && self.excerpts.iter().all(|cue| {
                ids.insert(cue.id)
                    && cue.first_ms <= cue.last_ms
                    && cue.last_ms <= self.capture_ms.get()
                    && cue.text.len() <= MAX_EXCERPT_BYTES
                    && !cue.text.trim().is_empty()
                    && !cue
                        .text
                        .contains(|c| c != '\t' && crate::names::is_name_control(c))
            })
    }
}

/// Borrow the authorized revision for one local operation under the library
/// lock. An index hit or a delayed response must supply its original full
/// mark. Check again at presentation time. No excerpt outlives this call by
/// reference. In particular, never attach the text to a parse error.
pub fn with_selected_text<T>(
    tx: &WriteTx<'_>,
    id: &MeetingId,
    expected: &Mark,
    read: impl FnOnce(&[Excerpt], DateTime<FixedOffset>) -> T,
) -> Result<Option<T>> {
    let Some(recording) = authorized_recording(tx, id)? else {
        return Ok(None);
    };
    let Some((doc, _)) = read_document(tx, id, &recording, Some(expected))? else {
        return Ok(None);
    };
    Ok(Some(read(&doc.excerpts, doc.expires_at)))
}

/// Start a fresh operation, including after a crash between journal removal
/// and confirmation. Never substitute this mark in a pending read or revoke.
pub fn selected_text_revision(tx: &WriteTx<'_>, id: &MeetingId) -> Result<Option<Mark>> {
    let Some(recording) = authorized_recording(tx, id)? else {
        return Ok(None);
    };
    Ok(read_document(tx, id, &recording, None)?.map(|(_, mark)| mark))
}

struct Recording {
    dir: PathBuf,
    profile: String,
    journals: PathBuf,
    session: String,
    started_at: DateTime<FixedOffset>,
}

fn checked_profile(lib: &Library) -> Result<Option<(&str, &Path)>> {
    let (Some(profile), Some(data), Some(journals)) = (
        lib.job_profile(),
        lib.cleanup_data_dir(),
        lib.cleanup_profile(),
    ) else {
        return Ok(None);
    };
    if !lib.profile_location_confirmed()
        || !maintenance::profile_binding(data)?.0
        || maintenance::profile_id(data)?
            .is_none_or(|id| schema::sha256_hex(id.as_bytes()) != profile)
    {
        return Ok(None);
    }
    Ok(Some((profile, journals)))
}

fn authorized_recording(tx: &WriteTx<'_>, id: &MeetingId) -> Result<Option<Recording>> {
    let Some((profile, journals)) = checked_profile(tx.library())? else {
        return Ok(None);
    };
    profile_recording(tx, id, profile, journals)
}

fn profile_recording(
    tx: &WriteTx<'_>,
    id: &MeetingId,
    profile: &str,
    journals: &Path,
) -> Result<Option<Recording>> {
    if lifecycle::deletion_pending(tx.library(), id)? {
        return Ok(None);
    }
    let (dir, meeting) = tx.find_meeting_without_segments(id)?;
    let Some(session) = lifecycle::recording_session(&meeting) else {
        return Ok(None);
    };
    if !meeting.ledger_tracked
        || meeting.processing.status != ProcessingStatus::Done
        || lifecycle::discard_requested(tx.root(), journals, session)?
    {
        return Ok(None);
    }
    Ok(Some(Recording {
        dir,
        profile: profile.to_owned(),
        journals: journals.to_owned(),
        session: session.to_owned(),
        started_at: meeting.started_at,
    }))
}

fn read_document(
    tx: &WriteTx<'_>,
    id: &MeetingId,
    recording: &Recording,
    expected: Option<&Mark>,
) -> Result<Option<(Document, Mark)>> {
    let Some(file) = read_selection(
        tx,
        id,
        recording,
        SelectionFile::Text,
        expected,
        MAX_FILE_BYTES,
    )?
    else {
        return Ok(None);
    };
    Ok(serde_json::from_slice::<Document>(&file.bytes)
        .ok()
        .filter(|doc| doc.expires_at == file.end && doc.valid_for(recording, Some(id)))
        .map(|doc| (doc, file.mark)))
}

struct SelectionBytes {
    bytes: Vec<u8>,
    end: DateTime<FixedOffset>,
    mark: Mark,
}

fn read_selection(
    tx: &WriteTx<'_>,
    id: &MeetingId,
    recording: &Recording,
    selection: SelectionFile,
    expected: Option<&Mark>,
    limit: usize,
) -> Result<Option<SelectionBytes>> {
    let store = Store::library(tx.root());
    let owner = Owner::Meeting(id.clone());
    if store.awaiting_repair(&store.file(&owner)) {
        return Ok(None);
    }
    let Some(mut ledger) = store.read(&owner)? else {
        return Ok(None);
    };
    store.rebase_meeting(&mut ledger, &recording.dir)?;
    let path = recording.dir.join(selection.name());
    let Ok(entry) = tracked_entry(&store, &mut ledger, &path) else {
        return Ok(None);
    };
    let Some(Lifetime::Until(end)) = entry.visual_lifetime else {
        return Ok(None);
    };
    if expected.is_some_and(|mark| mark != &entry.mark) || schema::now() >= end {
        return Ok(None);
    }
    let Some(root) = StoreRoot::open(tx.root())? else {
        return Ok(None);
    };
    Ok(
        verified_bytes(&root, &path, entry, limit)?.map(|bytes| SelectionBytes {
            bytes,
            end,
            mark: entry.mark.clone(),
        }),
    )
}

fn verified_bytes(
    root: &StoreRoot,
    path: &Path,
    entry: &crate::ledger::Entry,
    limit: usize,
) -> Result<Option<Vec<u8>>> {
    let Some(identity) = entry
        .file_id
        .as_deref()
        .and_then(FileIdentity::from_journal)
    else {
        return Ok(None);
    };
    let Some((version, bytes)) = root.read_versioned_file(path, limit)? else {
        return Ok(None);
    };
    let container = root.identity().map_err(|e| crate::Error::io_at(path, e))?;
    if !version.identity().matches_persisted(identity, container)
        || !entry.mark.matches_bytes(&bytes)
    {
        return Ok(None);
    }
    Ok(Some(bytes))
}
