//! The ledger binds the deadline to one published file of selected visual
//! text. Retirement of the published file never needs to decode the text.

use super::{Kind, Mark, Owner, RecordingReferences, ReferenceProtection, Store};
use crate::cleanup::{FileIdentity, Left, StoreRoot, VISUAL_CONTEXT};
use crate::{MeetingId, Result, WriteTx, lifecycle};
use chrono::{DateTime, FixedOffset};
use serde::{Deserialize, Serialize};

/// Absent on old entries, including entries rewritten by an older app.
/// Neither absence nor a revoked entry authorizes reading a restored file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Lifetime {
    Until(DateTime<FixedOffset>),
    Revoked,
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
    Area, Excerpt, ExcerptKind, Method, ScreenHit, ScreenIndex, ScreenReference, SelectionPreview,
    expire_journal_text, selected_text_revision, with_selected_text,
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

/// Called under the library write lock. Invalidate before unlinking, including
/// when the file has been restored or is currently unavailable. A retry of a
/// revoked entry no longer depends on the clock.
pub fn retire(tx: &WriteTx<'_>, id: &MeetingId, request: Request<'_>) -> Result<Outcome> {
    let (dir, meeting) = tx.find_meeting_without_segments(id)?;
    let path = dir.join(VISUAL_CONTEXT);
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
