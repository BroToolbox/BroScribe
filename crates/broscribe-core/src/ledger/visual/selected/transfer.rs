//! Move one explicitly authorized revision out of the capture journal. Never
//! infer a save request from the presence of a journal file or its proof.

use super::{Document, MAX_FILE_BYTES, Recording, authorized_recording, with_selected_text};
use crate::cleanup::{self, StoreRoot, VISUAL_CONTEXT};
use crate::ledger::{self, Entry, Kind, Mark, Owner, Store, visual::Lifetime};
use crate::{Error, MeetingId, Result, WriteTx, fsutil, lifecycle, schema};
use chrono::{DateTime, FixedOffset};
use std::io::Write;
use std::path::Path;

/// Call only after both ledgers have adopted the session and the final
/// recording is saved. The caller supplies the original, approved journal
/// mark. A missing or ineligible selection returns None. Never use a fresh
/// mark taken from disk to repeat an earlier request.
pub fn transfer_selected_text(
    tx: &WriteTx<'_>,
    id: &MeetingId,
    approved: &Mark,
) -> Result<Option<Mark>> {
    cleanup::fenced(tx.root(), || {
        let Some(recording) = authorized_recording(tx, id, approved)? else {
            return Ok(None);
        };
        let journal = recording.journals.join(&recording.session);
        let source = journal.join(VISUAL_CONTEXT);
        let Some(root) = StoreRoot::open(&recording.journals)? else {
            return Ok(None);
        };
        if !owns_journal(tx, id, &recording, &journal)? {
            return Ok(None);
        }
        let proof = cleanup::journal_proof_path(&source);
        let proof_mark = cleanup::journal_proof_mark(&proof, approved)?;
        let Some((proof_version, proof_bytes)) = root.read_versioned_file(&proof, 4096)? else {
            return Ok(None);
        };
        if !proof_mark.matches_bytes(&proof_bytes) {
            return Ok(None);
        }
        let Some((version, bytes)) = root.read_versioned_file(&source, MAX_FILE_BYTES)? else {
            return Ok(None);
        };
        if !approved.matches_bytes(&bytes) {
            return Ok(None);
        }
        let Some((bound, end)) = bind_selection(&bytes, &recording, id) else {
            return Ok(None);
        };
        let mark = ledger::full_bytes_mark(&bound);
        if !publish_selection(tx, id, &recording, &bound, &mark, end)? {
            return Ok(None);
        }

        // A retry can reach this point after publication but before unlink.
        // Confirm the original, readable destination and both durable names
        // before consuming the only journal copy. Normal cleanup retires the
        // remaining capture-bound proof, including after a crash here.
        if with_selected_text(tx, id, &mark, |_, _| ())?.is_none() {
            return Ok(None);
        }
        fsutil::sync_dir(&recording.dir)?;
        fsutil::sync_dir(&Store::library(tx.root()).dir)?;
        if !owns_journal(tx, id, &recording, &journal)?
            || root.file_version(&source) != Some(version)
            || root.file_version(&proof) != Some(proof_version)
            || !root.remove_owned_file(&source, approved, version.identity())?
        {
            return Err(ledger::write_conflict(&source));
        }
        fsutil::sync_dir(&journal)?;
        Ok(Some(mark))
    })
}

fn owns_journal(
    tx: &WriteTx<'_>,
    id: &MeetingId,
    recording: &Recording,
    journal: &Path,
) -> Result<bool> {
    let store = Store::journal(&recording.journals, tx.root());
    let owner = Owner::Meeting(id.clone());
    Ok(lifecycle::stopped_capture_matches(
        tx.root(),
        journal,
        &recording.session,
        recording.started_at,
    )? && store.current_mark(&owner, journal, Kind::Journal).is_some())
}

fn bind_selection(
    bytes: &[u8],
    recording: &Recording,
    id: &MeetingId,
) -> Option<(Vec<u8>, DateTime<FixedOffset>)> {
    // Validate the original bytes before constructing a JSON map, which
    // would otherwise collapse duplicate keys. Excerpts stay read-only.
    let doc: Document = serde_json::from_slice(bytes).ok()?;
    if !doc.valid_for(recording, None) {
        return None;
    }
    let mut value: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    value
        .as_object_mut()?
        .insert("meeting".into(), serde_json::to_value(id).ok()?);
    let bound = serde_json::to_vec(&value).ok()?;
    (bound.len() <= MAX_FILE_BYTES).then_some((bound, doc.expires_at))
}

fn publish_selection(
    tx: &WriteTx<'_>,
    id: &MeetingId,
    recording: &Recording,
    bytes: &[u8],
    mark: &Mark,
    end: DateTime<FixedOffset>,
) -> Result<bool> {
    let store = Store::library(tx.root());
    let owner = Owner::Meeting(id.clone());
    if store.awaiting_repair(&store.file(&owner)) {
        return Ok(false);
    }
    let Some(mut ledger) = store.read(&owner)? else {
        return Ok(false);
    };
    if !ledger.sessions.contains(&recording.session) {
        return Ok(false);
    }
    store.rebase_meeting(&mut ledger, &recording.dir)?;
    let path = recording.dir.join(VISUAL_CONTEXT);
    if ledger
        .entries
        .iter()
        .any(|entry| store.resolve(entry) == path)
    {
        // Never replace a reservation, even when the file is absent. Only
        // the reader can confirm that a previous publication succeeded.
        return Ok(true);
    }
    let Some(root) = StoreRoot::open(tx.root())? else {
        return Ok(false);
    };
    if root.regular_file_info(&path)?.is_some() {
        return Err(ledger::write_conflict(&path));
    }
    let mut prepared = root.prepare_verified_file(&path, |file| {
        file.write_all(bytes).map_err(|e| Error::io_at(&path, e))?;
        Ok(mark.clone())
    })?;
    if schema::now() >= end {
        return Ok(false);
    }
    // Reserve the identity and deadline together before the exclusive
    // rename. An interrupted or conflicting write never grants a replacement.
    let mut entry = Entry::new(store.relative(&path)?, Kind::Sidecar, mark.clone());
    entry.file_id = Some(prepared.identity().to_journal());
    entry.visual_lifetime = Some(Lifetime::Until(end));
    ledger.put(entry.clone());
    store.write(&ledger)?;
    let Some(identity) = prepared.publish(&root, &path)? else {
        return Err(ledger::write_conflict(&path));
    };
    if identity != prepared.identity() {
        // Exclusive copy fallback on filesystems without rename support.
        entry.file_id = Some(identity.to_journal());
        ledger.put(entry);
        store.write(&ledger)?;
    }
    Ok(true)
}
