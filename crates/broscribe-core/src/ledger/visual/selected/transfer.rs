//! Move one explicitly authorized revision out of the capture journal. Never
//! infer a save request from the presence of a journal file or its proof.

use super::{Document, MAX_FILE_BYTES, Recording, SelectionFile, with_selected_text};
use crate::cleanup::{self, FileIdentity, StoreRoot, VISUAL_CONTEXT};
use crate::ledger::{self, Entry, Kind, Mark, Owner, Store, visual::Lifetime};
use crate::{MeetingId, Result, WriteTx, fsutil, lifecycle, schema};
use chrono::{DateTime, FixedOffset};
use std::path::Path;

/// Called inside the cleanup fence after the final save is verified. Only
/// the adopted journal's receipt supplies the original approved mark.
pub(crate) fn transfer_selected_text(
    tx: &WriteTx<'_>,
    id: &MeetingId,
    dir: &Path,
    approved: &Mark,
) -> Result<Option<Mark>> {
    cleanup::fenced(tx.root(), || {
        if !approved.is_full_file()
            || approved
                .byte_len()
                .is_none_or(|n| n > MAX_FILE_BYTES as u64)
        {
            return Ok(None);
        }
        let source = dir.join(VISUAL_CONTEXT);
        if !cleanup::present(&source)? {
            return Ok(None);
        }
        let Some((profile, journals)) = super::checked_profile(tx.library())? else {
            return Err(cleanup::unproven(
                &source,
                "cannot verify the recording profile",
            ));
        };
        let Some(recording) = super::profile_recording(tx, id, profile, journals)? else {
            // A refused deletion preview blocks reading but does not mean
            // the user chose to discard the only copy of the selection.
            if cleanup::pending_entry(tx.root(), &cleanup::Target::Meeting(id.clone()))?
                .is_some_and(|entry| entry.is_meeting_preview())
            {
                return Err(cleanup::unproven(&source, "a deletion preview is pending"));
            }
            return Ok(None);
        };
        let journal = recording.journals.join(&recording.session);
        if journal.file_name() != dir.file_name()
            || !cleanup::journal_in_profile(dir, &recording.journals)
        {
            return Err(cleanup::unproven(
                &source,
                "the selection belongs to another journal",
            ));
        }
        let source = journal.join(VISUAL_CONTEXT);
        let Some(root) = StoreRoot::open(&recording.journals)? else {
            return Err(cleanup::unproven(
                &source,
                "cannot open the recording journal",
            ));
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
        let Some(mark) =
            publish_selection(tx, id, &recording, SelectionFile::Text, &bound, end, || {
                true
            })?
        else {
            return Ok(None);
        };

        // A retry can reach this point after publication but before unlink.
        // Confirm the original, readable destination and both durable names
        // before consuming the only journal copy. Normal cleanup retires the
        // remaining capture-bound proof, including after a crash here.
        if with_selected_text(tx, id, &mark, |_, _| ())?.is_none() {
            // A live reservation may have survived a failed publication.
            // Do not let retirement erase the only approved copy on retry.
            if schema::now() >= end {
                return Ok(None);
            }
            return Err(cleanup::unproven(
                &recording.dir.join(VISUAL_CONTEXT),
                "the saved selection could not be verified. The journal was kept",
            ));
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

/// Publish once, at the final name. Callers verify the returned revision
/// through their own reader before reporting success.
pub(super) fn publish_selection(
    tx: &WriteTx<'_>,
    id: &MeetingId,
    recording: &Recording,
    selection: SelectionFile,
    bytes: &[u8],
    end: DateTime<FixedOffset>,
    still_allowed: impl Fn() -> bool,
) -> Result<Option<Mark>> {
    let store = Store::library(tx.root());
    let owner = Owner::Meeting(id.clone());
    if store.awaiting_repair(&store.file(&owner)) {
        return Err(cleanup::unproven(
            &store.file(&owner),
            "the meeting ledger needs repair",
        ));
    }
    let Some(mut ledger) = store.read(&owner)? else {
        return Err(cleanup::unproven(
            &store.file(&owner),
            "the meeting ledger is missing",
        ));
    };
    if !ledger.sessions.contains(&recording.session) {
        return Err(cleanup::unproven(
            &store.file(&owner),
            "the recording session has not been adopted",
        ));
    }
    store.rebase_meeting(&mut ledger, &recording.dir)?;
    let path = recording.dir.join(selection.name());
    let Some(root) = StoreRoot::open(tx.root())? else {
        return Err(cleanup::unproven(
            tx.root(),
            "cannot open the meeting library",
        ));
    };
    if let Some(entry) = ledger
        .entries
        .iter()
        .find(|entry| store.resolve(entry) == path)
    {
        // Never replace a reservation. Only a matching live one calls for
        // read-back. A revoked or superseded selection can be discarded.
        let mark = ledger::full_bytes_mark(bytes);
        if entry.mark != mark || entry.visual_lifetime != Some(Lifetime::Until(end)) {
            return Ok(None);
        }
        let identity = entry
            .file_id
            .as_deref()
            .and_then(FileIdentity::from_journal)
            .ok_or_else(|| ledger::write_conflict(&path))?;
        root.sync_visual_file(&path, identity)?;
        return Ok(Some(mark));
    }
    if !still_allowed() || schema::now() >= end {
        return Ok(None);
    }
    // Reserve the final identity, full mark and deadline before writing any
    // selection data. The caller keeps its source until verified read-back.
    let mark = root.create_visual_file(&path, bytes, |identity, expected| {
        let mut entry = Entry::new(store.relative(&path)?, Kind::Sidecar, expected.clone());
        entry.file_id = Some(identity.to_journal());
        entry.visual_lifetime = Some(Lifetime::Until(end));
        ledger.put(entry);
        store.write(&ledger)?;
        if !still_allowed() || schema::now() >= end {
            return Err(cleanup::unproven(
                &path,
                "the selection is no longer authorized",
            ));
        }
        Ok(())
    })?;
    Ok(Some(mark))
}
