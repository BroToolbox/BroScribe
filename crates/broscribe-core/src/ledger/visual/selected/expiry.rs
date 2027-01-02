//! A recording can outlive a selection, even without a saved meeting.

use super::{Document, MAX_FILE_BYTES, checked_profile, consent::journal_entry};
use crate::cleanup::{self, Left, StoreRoot, VISUAL_CONTEXT};
use crate::ledger::{self, Owner, Store, visual::Outcome};
use crate::{Result, WriteTx, fsutil, lifecycle};
use chrono::{DateTime, FixedOffset};

/// Retire only the selected text and its proof. The manifest, audio and
/// recording recovery state still belong to the capture job.
pub fn expire_journal_text(
    tx: &WriteTx<'_>,
    session: &str,
    now: DateTime<FixedOffset>,
) -> Result<Outcome> {
    cleanup::fenced(tx.root(), || {
        let Some((profile, journals)) = checked_profile(tx.library())? else {
            return Ok(Outcome::Retained(Left::Unreadable));
        };
        let dir = &lifecycle::session_dir(journals, session)?;
        let Some(data) = tx.library().cleanup_data_dir() else {
            return Ok(Outcome::Retained(Left::Unlisted));
        };
        if journals != lifecycle::journal_root(data) {
            return Ok(Outcome::Retained(Left::Unlisted));
        }
        // Anchor at the profile, including any intermediate .profiles
        // directory. Do not follow a redirected journal store.
        let Some(root) = StoreRoot::open(data)? else {
            return Ok(Outcome::Absent);
        };
        match root.recheck(dir, std::fs::Metadata::is_dir) {
            Ok(Some(_)) => {}
            Ok(None) => return Ok(Outcome::Absent),
            Err(_) => return Ok(Outcome::Retained(Left::Changed)),
        }
        let Some(start) = lifecycle::library_journal_start(tx.root(), dir, session)? else {
            // A profile may have captures for more than one library.
            return Ok(Outcome::Absent);
        };
        let store = Store::journal(journals, tx.root());
        let Some((mut records, index)) = journal_entry(&store, dir, session)? else {
            return Ok(Outcome::Retained(Left::Unlisted));
        };
        let entry = &mut records.entries[index];
        let path = dir.join(VISUAL_CONTEXT);
        let proof = cleanup::journal_proof_path(&path);
        let text = root.read_versioned_file(&path, MAX_FILE_BYTES)?;
        let (version, mark) = match text {
            Some((version, bytes)) => {
                let mark = ledger::full_bytes_mark(&bytes);
                if entry
                    .visual_approval
                    .as_ref()
                    .is_some_and(|approved| *approved != mark)
                    || entry
                        .visual_expired
                        .as_ref()
                        .is_some_and(|expired| *expired != mark)
                {
                    return Ok(Outcome::Retained(Left::Changed));
                }
                // A failed confirmation can leave proven text with no approval.
                // Decode only the bounded local file, never report its contents.
                let Ok(doc) = serde_json::from_slice::<Document>(&bytes) else {
                    return Ok(Outcome::Retained(Left::Unreadable));
                };
                if doc.version != 1
                    || doc.meeting.is_some()
                    || doc.profile != profile
                    || doc.session != session
                    || doc.started_at != start
                    || doc.expires_at <= doc.started_at
                    || !doc.valid_excerpts()
                {
                    return Ok(Outcome::Retained(Left::Changed));
                }
                if entry.visual_expired.is_none() && now < doc.expires_at {
                    return Ok(Outcome::NotDue);
                }
                (Some(version), mark)
            }
            None => {
                // A normal transfer can also leave a proof. It belongs to
                // finalization unless expiry has already claimed this revision.
                let Some(expired) = entry.visual_expired.clone() else {
                    return Ok(Outcome::Absent);
                };
                (None, expired)
            }
        };
        // A confirmed removal can bind every file in this directory.
        // Let that operation consume its own proof or be dismissed first.
        if lifecycle::discard_requested(tx.root(), journals, session)?
            || matches!(&records.owner, Owner::Meeting(id) if lifecycle::deletion_pending(tx.library(), id)?)
        {
            return Ok(Outcome::Retained(Left::Unreadable));
        }
        let expected = cleanup::journal_proof_mark(&proof, &mark)?;
        let Some((proof_version, bytes)) = root.read_versioned_file(&proof, 4096)? else {
            return Ok(if version.is_some() {
                Outcome::Retained(Left::Unlisted)
            } else {
                Outcome::Absent
            });
        };
        if !mark.is_full_file() || !expected.matches_bytes(&bytes) {
            return Ok(Outcome::Retained(Left::Changed));
        }
        // Clear the approval even for older readers before unlink. An
        // interrupted expiry can only continue for this exact revision.
        if entry.visual_expired.is_none() || entry.visual_approval.is_some() {
            entry.visual_approval = None;
            entry.visual_expired = Some(mark.clone());
            store.write(&records)?;
        } else {
            fsutil::sync_dir(&store.dir)?;
        }
        if !matches!(
            ledger::check(&store, &records.entries[index]),
            ledger::Check::Matches
        ) || root.file_version(&proof) != Some(proof_version)
        {
            return Ok(Outcome::Retained(Left::Changed));
        }
        if let Some(version) = version
            && !root.remove_owned_file(&path, &mark, version.identity())?
        {
            return Ok(Outcome::Retained(Left::Changed));
        }
        fsutil::sync_dir(dir)?;
        if cleanup::present(&path)?
            || !root.remove_owned_file(&proof, &expected, proof_version.identity())?
        {
            return Ok(Outcome::Retained(Left::Changed));
        }
        fsutil::sync_dir(dir)?;
        Ok(if version.is_some() {
            Outcome::Removed
        } else {
            Outcome::Absent
        })
    })
}
