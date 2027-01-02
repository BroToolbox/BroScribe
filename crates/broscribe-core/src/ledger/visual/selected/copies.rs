//! A confirmed edit belongs to its meeting, independently of the excerpt's
//! lifetime. Keep it out of Meeting, its Markdown, ordinary tasks and indexes.

use super::{Recording, ScreenReference, authorized_recording, verified_bytes};
use crate::cleanup::StoreRoot;
use crate::ledger::{self, Entry, Kind, Ledger, Owner, Store};
use crate::{Error, MeetingId, Result, WriteTx};
use chrono::{DateTime, FixedOffset};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

const MAX_COPIES: usize = 1024;
const MAX_BYTES: usize = 32 * 1024;

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ScreenDestination {
    Note,
    Task,
}

/// Only the reviewed line and destination are copied. The source remains
/// a reference that must be resolved afresh before any preview or jump.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ScreenCopy {
    pub source: ScreenReference,
    pub destination: ScreenDestination,
    pub text: String,
}

pub struct ScreenCopies {
    pub items: Vec<ScreenCopy>,
    pub unavailable: usize,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Stored {
    version: u32,
    profile: String,
    session: String,
    started_at: DateTime<FixedOffset>,
    copy: ScreenCopy,
}

pub fn validate_screen_edit(text: &str) -> Result<()> {
    if text.trim().is_empty()
        || text.len() > 4096
        || text.contains(|c| c != '\t' && crate::names::is_name_control(c))
    {
        return Err(Error::InvalidInput(
            "Enter a single line of up to 4096 UTF-8 bytes.".into(),
        ));
    }
    Ok(())
}

fn unavailable() -> Error {
    Error::NotFound("The saved screen excerpt is unavailable.".into())
}

fn copy_store(
    tx: &WriteTx<'_>,
    id: &MeetingId,
    recording: &Recording,
) -> Result<(Store, Ledger, StoreRoot)> {
    let store = Store::library(tx.root());
    let owner = Owner::Meeting(id.clone());
    if store.awaiting_repair(&store.file(&owner)) {
        return Err(ledger::write_conflict(&store.file(&owner)));
    }
    let mut ledger = store.read(&owner)?.ok_or_else(unavailable)?;
    store.rebase_meeting(&mut ledger, &recording.dir)?;
    let root = StoreRoot::open(tx.root())?.ok_or_else(unavailable)?;
    Ok((store, ledger, root))
}

fn copies<'a>(store: &Store, ledger: &'a Ledger, recording: &Recording) -> Result<Vec<&'a Entry>> {
    let mut paths = BTreeSet::new();
    let mut entries = Vec::new();
    for entry in &ledger.entries {
        let path = store.resolve(entry);
        if path.parent() == Some(&recording.dir)
            && path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(crate::ledger::visual::copy_name)
        {
            if !paths.insert(entry.path.as_path()) || entries.len() == MAX_COPIES {
                return Err(ledger::write_conflict(&path));
            }
            entries.push(entry);
        }
    }
    Ok(entries)
}

fn read_copy(store: &Store, root: &StoreRoot, entry: &Entry) -> Result<Option<Stored>> {
    if entry.kind != Kind::Sidecar
        || entry.legacy != Some(false)
        || !entry.mark.is_full_file()
        || entry.visual_lifetime.is_some()
    {
        return Ok(None);
    }
    let bytes = verified_bytes(root, &store.resolve(entry), entry, MAX_BYTES)?;
    Ok(bytes.and_then(|b| serde_json::from_slice(&b).ok()))
}

/// Call only on explicit confirmation of this destination and the final text.
/// Identical submissions are idempotent while the verified copy is present.
pub fn save_screen_copy(tx: &WriteTx<'_>, copy: ScreenCopy) -> Result<MeetingId> {
    validate_screen_edit(&copy.text)?;
    let id = copy.source.meeting_id.clone();
    let (recording, _, _) = copy.source.resolve(tx)?.ok_or_else(unavailable)?;
    let (store, mut ledger, root) = copy_store(tx, &id, &recording)?;
    let entries = copies(&store, &ledger, &recording)?;
    let stored = Stored {
        version: 1,
        profile: recording.profile,
        session: recording.session,
        started_at: recording.started_at,
        copy,
    };
    let bytes = serde_json::to_vec(&stored)
        .map_err(|_| Error::Internal("Could not encode the local copy.".into()))?;
    let mark = ledger::full_bytes_mark(&bytes);
    for entry in &entries {
        if entry.mark == mark && read_copy(&store, &root, entry)?.is_some() {
            return Ok(id);
        }
    }
    if entries.len() == MAX_COPIES {
        return Err(Error::InvalidInput(
            "This meeting already has 1024 screen copies.".into(),
        ));
    }
    let path = recording
        .dir
        .join(format!("screen-copy-{:032x}.json", rand::random::<u128>()));
    if entries.iter().any(|entry| store.resolve(entry) == path) {
        return Err(ledger::write_conflict(&path));
    }
    root.create_visual_text(&path, &bytes, |identity, expected| {
        let mut entry = Entry::new(store.relative(&path)?, Kind::Sidecar, expected.clone());
        entry.file_id = Some(identity.to_journal());
        ledger.put(entry);
        store.write(&ledger)?;
        // The reservation may take time. If the selection has expired or
        // disappeared, allow the writer to roll back the empty placeholder.
        stored
            .copy
            .source
            .with_excerpt(tx, |_, _, _| ())?
            .ok_or_else(unavailable)
    })?;
    Ok(id)
}

/// Read only on a local request. Never reopen the original selection to fill
/// in a missing or damaged item, even if its source is still available.
pub fn screen_copies(tx: &WriteTx<'_>, id: &MeetingId) -> Result<ScreenCopies> {
    let recording = authorized_recording(tx, id)?
        .ok_or_else(|| Error::NotFound("The recorded meeting is unavailable.".into()))?;
    let (store, ledger, root) = copy_store(tx, id, &recording)?;
    let entries = copies(&store, &ledger, &recording)?;
    let mut items = Vec::new();
    for entry in &entries {
        if let Ok(Some(stored)) = read_copy(&store, &root, entry)
            && stored.version == 1
            && stored.profile == recording.profile
            && stored.session == recording.session
            && stored.started_at == recording.started_at
            && &stored.copy.source.meeting_id == id
            && validate_screen_edit(&stored.copy.text).is_ok()
        {
            items.push(stored.copy);
        }
    }
    Ok(ScreenCopies {
        unavailable: entries.len() - items.len(),
        items,
    })
}
