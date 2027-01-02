//! Selected text and image crops have independent deadlines. Retirement
//! of either file never needs to decode its contents.

use super::{Kind, Mark, Owner, RecordingReferences, ReferenceProtection, Store};
use crate::cleanup::{FileIdentity, Left, StoreRoot, VISUAL_CONTEXT, VISUAL_CROPS};
use crate::{MeetingId, Result, WriteTx, lifecycle};
use chrono::{DateTime, FixedOffset};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Absent on old entries, including entries rewritten by an older app.
/// Neither absence nor a revoked entry authorizes reading a restored file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Lifetime {
    Until(DateTime<FixedOffset>),
    Revoked,
}

/// Only these meeting files carry a visual deadline. Confirmed notes and
/// tasks have their own lifetime and are never part of a timed selection.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SelectionFile {
    Text,
    Crops,
}

impl SelectionFile {
    pub fn name(self) -> &'static str {
        match self {
            Self::Text => VISUAL_CONTEXT,
            Self::Crops => VISUAL_CROPS,
        }
    }
}

pub enum Request<'a> {
    Expire(DateTime<FixedOffset>),
    /// Only the revision for which the person withdrew permission.
    Revoke(&'a Mark),
}

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Absent,
    NotDue,
    Removed,
    Retained(Left),
}

mod selected;
pub(crate) use selected::transfer_selected_text;
pub use selected::{
    ApprovedCrops, Area, Crop, CropPreview, Excerpt, ExcerptKind, Method, ScreenCopies, ScreenCopy,
    ScreenDestination, ScreenHit, ScreenIndex, ScreenReference, SelectionPreview,
    expire_journal_text, save_screen_copy, screen_copies, selected_crops_revision,
    selected_text_revision, validate_screen_edit, with_selected_crops, with_selected_text,
};

/// Both reading and retirement need one unambiguous entry for this exact
/// path. A legacy or sampled mark never authorizes either operation.
fn tracked_entry<'a>(
    store: &Store,
    ledger: &'a mut super::Ledger,
    path: &std::path::Path,
) -> std::result::Result<&'a mut super::Entry, Left> {
    let mut entries = ledger
        .entries
        .iter_mut()
        .filter(|entry| store.resolve(entry) == path);
    let entry = entries.next().ok_or(Left::Unlisted)?;
    if entries.next().is_some()
        || entry.kind != Kind::Sidecar
        || entry.legacy != Some(false)
        || !entry.mark.is_full_file()
    {
        return Err(Left::Unreadable);
    }
    Ok(entry)
}

fn copy_name(name: &str) -> bool {
    name.strip_prefix("screen-copy-")
        .and_then(|s| s.strip_suffix(".json"))
        .is_some_and(|s| s.len() == 32 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
}

/// Offline library removal can outlive the recording profile and the
/// selection deadline. Neither the name nor a successful preview suffices.
#[derive(Clone)]
pub struct UninstallFile {
    path: PathBuf,
    mark: Mark,
    identity: FileIdentity,
}

impl UninstallFile {
    pub fn remove(self, library: &Path) -> Result<bool> {
        let Some(root) = StoreRoot::open(library)? else {
            return Ok(false);
        };
        let Some(file) = root.pin_matching_sidecar(&self.path, &self.mark, self.identity)? else {
            return Ok(false);
        };
        file.unlink()
    }
}

/// Plan only files with a unique matching ledger entry. Unverified files
/// stay in the uninstaller's ordinary list of retained paths.
pub fn uninstall_files(
    library: &Path,
    dir: &Path,
    id: &MeetingId,
) -> Result<BTreeMap<PathBuf, UninstallFile>> {
    let mut files = BTreeMap::new();
    let store = Store::library(library);
    let owner = Owner::Meeting(id.clone());
    if store.awaiting_repair(&store.file(&owner)) {
        return Ok(files);
    }
    let Some(mut ledger) = store.read(&owner)? else {
        return Ok(files);
    };
    store.rebase_meeting(&mut ledger, dir)?;
    let Some(root) = StoreRoot::open(library)? else {
        return Ok(files);
    };
    let mut seen = std::collections::BTreeSet::new();
    for entry in &ledger.entries {
        let path = store.resolve(entry);
        if path.parent() != Some(dir)
            || !path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|name| {
                    matches!(name, VISUAL_CONTEXT | VISUAL_CROPS) || copy_name(name)
                })
        {
            continue;
        }
        if !seen.insert(&entry.path) {
            files.remove(&path);
            continue;
        }
        if entry.kind == Kind::Sidecar
            && entry.legacy == Some(false)
            && entry.mark.is_full_file()
            && let Some(identity) = entry
                .file_id
                .as_deref()
                .and_then(FileIdentity::from_journal)
            && matches!(
                root.pin_matching_sidecar(&path, &entry.mark, identity),
                Ok(Some(_))
            )
        {
            files.insert(
                path.clone(),
                UninstallFile {
                    path,
                    mark: entry.mark.clone(),
                    identity,
                },
            );
        }
    }
    Ok(files)
}

/// Retire the meeting's selected text only.
pub fn retire(tx: &WriteTx<'_>, id: &MeetingId, request: Request<'_>) -> Result<Outcome> {
    retire_selection(tx, id, SelectionFile::Text, request)
}

/// Called under the library write lock. Invalidate before unlinking, including
/// when the file has been restored or is currently unavailable. A retry of a
/// revoked entry no longer depends on the clock.
pub fn retire_selection(
    tx: &WriteTx<'_>,
    id: &MeetingId,
    selection: SelectionFile,
    request: Request<'_>,
) -> Result<Outcome> {
    let (dir, meeting) = tx.find_meeting_without_segments(id)?;
    let path = dir.join(selection.name());
    let store = Store::library(tx.root());
    let owner = Owner::Meeting(id.clone());
    if !meeting.ledger_tracked {
        return Ok(Outcome::Retained(Left::Unlisted));
    }
    if store.awaiting_repair(&store.file(&owner)) || lifecycle::deletion_pending(tx.library(), id)?
    {
        return Ok(Outcome::Retained(Left::Unreadable));
    }
    let Some(mut ledger) = store.read(&owner)? else {
        return Ok(Outcome::Retained(Left::Unlisted));
    };
    store.rebase_meeting(&mut ledger, &dir)?;
    let entry = match tracked_entry(&store, &mut ledger, &path) {
        Ok(entry) => entry,
        Err(reason) => return Ok(Outcome::Retained(reason)),
    };
    let Some(lifetime) = entry.visual_lifetime else {
        return Ok(Outcome::Retained(Left::Unreadable));
    };
    let due = match request {
        Request::Expire(now) => !matches!(lifetime, Lifetime::Until(end) if now < end),
        Request::Revoke(expected) if expected != &entry.mark => {
            return Ok(Outcome::Retained(Left::Changed));
        }
        Request::Revoke(_) => true,
    };
    let mark = entry.mark.clone();
    let identity = entry
        .file_id
        .as_deref()
        .and_then(FileIdentity::from_journal);
    // A scheduled sweep need not hash every unexpired image in the library.
    // Reads and actual removals always verify the whole file.
    if !due && selection == SelectionFile::Crops {
        return Ok(Outcome::NotDue);
    }
    if due {
        if lifetime == Lifetime::Revoked {
            // A previous pass may have stopped between rename and directory sync.
            crate::fsutil::sync_dir(&store.dir)?;
        } else {
            entry.visual_lifetime = Some(Lifetime::Revoked);
            store.write(&ledger)?;
        }
    }

    let Some(identity) = identity else {
        return Ok(Outcome::Retained(Left::Unreadable));
    };
    let Some(root) = StoreRoot::open(tx.root())? else {
        return Ok(Outcome::Retained(Left::Unreadable));
    };
    if root.regular_file_info(&path)?.is_none() {
        return Ok(Outcome::Absent);
    }
    if due && let Some(reason) = RecordingReferences::read(tx.root()).protection(&path, false) {
        return Ok(Outcome::Retained(match reason {
            ReferenceProtection::Shared => Left::Shared,
            ReferenceProtection::RestoreMeeting => Left::Unreadable,
        }));
    }
    let Some(file) = root.pin_matching_sidecar(&path, &mark, identity)? else {
        return Ok(Outcome::Retained(Left::Changed));
    };
    Ok(if !due {
        Outcome::NotDue
    } else if file.unlink()? {
        Outcome::Removed
    } else {
        Outcome::Absent
    })
}
