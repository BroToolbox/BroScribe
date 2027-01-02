//! A separate save decision for one batch of selected presentation cues.
//! Window access alone never authorizes a journal write.

use super::{Document, Excerpt, MAX_FILE_BYTES, checked_profile};
use crate::cleanup::{self, VISUAL_CONTEXT};
use crate::config::VisualSettingsSnapshot;
use crate::ledger::{self, Kind, Mark, Owner, Store};
use crate::{Result, WriteTx, fsutil, lifecycle, schema};
use chrono::{DateTime, FixedOffset};
use std::num::NonZeroU64;
use std::path::PathBuf;

/// Keep this with the live presentation grant. Drop it on interruption,
/// replacement or cancellation. Neither the preview nor its text is logged.
pub struct SelectionPreview {
    doc: Document,
    library: PathBuf,
    journal: PathBuf,
    settings: VisualSettingsSnapshot,
}

impl SelectionPreview {
    /// The host supplies only the chosen cues from this recording and the
    /// clock at selection. Preparing or abandoning a preview writes nothing.
    pub fn prepare(
        tx: &WriteTx<'_>,
        session: &str,
        started_at: DateTime<FixedOffset>,
        capture_ms: NonZeroU64,
        expires_at: DateTime<FixedOffset>,
        excerpts: Vec<Excerpt>,
    ) -> Result<Option<Self>> {
        let lib = tx.library();
        let Some((profile, journals)) = checked_profile(lib)? else {
            return Ok(None);
        };
        let Some((settings, config)) = lib
            .cleanup_data_dir()
            .and_then(VisualSettingsSnapshot::load)
        else {
            return Ok(None);
        };
        let doc = Document {
            version: 1,
            meeting: None,
            profile: profile.to_owned(),
            session: session.to_owned(),
            started_at,
            capture_ms,
            expires_at,
            excerpts,
        };
        if !doc.valid_excerpts()
            || expires_at <= started_at
            || !config.visual_context.meetings
            || doc
                .excerpts
                .iter()
                .any(|e| config.visual_context.excluded_apps.contains(&e.app))
        {
            return Ok(None);
        }
        let preview = Self {
            doc,
            library: tx.root().to_owned(),
            journal: lifecycle::session_dir(journals, session)?,
            settings,
        };
        Ok(preview.eligible_journal(tx)?.map(|_| preview))
    }

    pub fn excerpts(&self) -> &[Excerpt] {
        &self.doc.excerpts
    }

    pub fn expires_at(&self) -> DateTime<FixedOffset> {
        self.doc.expires_at
    }

    fn current(&self, tx: &WriteTx<'_>) -> Result<bool> {
        let Some((profile, journals)) = checked_profile(tx.library())? else {
            return Ok(false);
        };
        let doc = &self.doc;
        Ok(self.library == tx.root()
            && profile == doc.profile
            && self.journal == journals.join(&doc.session)
            && !lifecycle::discard_requested(tx.root(), journals, &doc.session)?
            && lifecycle::active_capture_matches(
                tx.root(),
                &self.journal,
                &doc.session,
                doc.started_at,
            )?
            && self.settings.current()
            && schema::now() < doc.expires_at)
    }

    // Both offering a preview and confirming it require one current,
    // unclaimed journal entry. The index refers to this ledger snapshot.
    fn eligible_journal(&self, tx: &WriteTx<'_>) -> Result<Option<(Store, ledger::Ledger, usize)>> {
        let path = self.journal.join(VISUAL_CONTEXT);
        if !self.current(tx)?
            || cleanup::present(&path)?
            || cleanup::present(&cleanup::journal_proof_path(&path))?
        {
            return Ok(None);
        }
        let root = self.journal.parent().expect("checked journal path");
        let store = Store::journal(root, tx.root());
        let Some((records, index)) = journal_entry(&store, &self.journal, &self.doc.session)?
        else {
            return Ok(None);
        };
        let entry = &records.entries[index];
        if entry.visual_approval.is_some() || entry.visual_expired.is_some() {
            return Ok(None);
        }
        if let Owner::Meeting(id) = &records.owner
            && lifecycle::deletion_pending(tx.library(), id)?
        {
            return Ok(None);
        }
        Ok(Some((store, records, index)))
    }

    /// Consume the exact preview after a separate confirmation. The host
    /// must still own its live grant. Never overwrite another selection.
    /// A sync error can mean approval was recorded but is not yet durable.
    pub fn confirm(self, tx: &WriteTx<'_>) -> Result<Option<Mark>> {
        cleanup::fenced(tx.root(), || {
            let Some((store, mut records, index)) = self.eligible_journal(tx)? else {
                return Ok(None);
            };
            let path = self.journal.join(VISUAL_CONTEXT);
            let bytes = fsutil::json_bytes(&path, &self.doc.journal_value())?;
            if bytes.len() > MAX_FILE_BYTES || !self.current(tx)? {
                return Ok(None);
            }
            let data = tx.library().cleanup_data_dir().expect("checked profile");
            let Some(root) = cleanup::StoreRoot::open(data)? else {
                return Ok(None);
            };
            let mark = root.create_visual_text(&self.journal, &bytes, |_, expected| {
                cleanup::record_journal_metadata_mark_checked(&path, None, expected)?;
                if !self.current(tx)? {
                    return Err(cleanup::unproven(
                        &path,
                        "the selection is no longer current",
                    ));
                }
                Ok(())
            })?;
            let proof = cleanup::journal_proof_path(&path);
            let expected = cleanup::journal_proof_mark(&proof, &mark)?;
            if root
                .read_versioned_file(&proof, 4096)?
                .is_none_or(|(_, bytes)| !expected.matches_bytes(&bytes))
            {
                return Err(ledger::write_conflict(&proof));
            }
            if !self.current(tx)? {
                return Ok(None);
            }
            // The cleanup proof is not authorization. A crash before this
            // separate ledger write leaves only a discardable journal file.
            records.entries[index].visual_approval = Some(mark.clone());
            store.write(&records)?;
            Ok(Some(mark))
        })
    }
}

/// Check the same capture ledger for consent and expiry, including the
/// transition to a meeting owner during provisional publication.
pub(super) fn journal_entry(
    store: &Store,
    journal: &std::path::Path,
    session: &str,
) -> Result<Option<(ledger::Ledger, usize)>> {
    let session = Owner::Session(session.to_owned());
    if store.awaiting_repair(&store.file(&session)) {
        return Ok(None);
    }
    // A provisional publication may already own the active capture.
    let Some(mut records) = store.read(&session)? else {
        return Ok(None);
    };
    if let Some(id) = &records.meeting {
        let owner = Owner::Meeting(id.clone());
        if store.awaiting_repair(&store.file(&owner)) {
            return Ok(None);
        }
        let Some(adopted) = store.read(&owner)? else {
            return Ok(None);
        };
        records = adopted;
    }
    let mut matching = records
        .entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| store.resolve(entry) == journal);
    let Some((index, entry)) = matching.next() else {
        return Ok(None);
    };
    if matching.next().is_some()
        || entry.kind != Kind::Journal
        || entry.legacy != Some(false)
        || !matches!(ledger::check(store, entry), ledger::Check::Matches)
    {
        return Ok(None);
    }
    Ok(Some((records, index)))
}

impl Document {
    // Keep serialization local to this writer. Public excerpts are never a
    // serializable payload for a provider, transcript or activity event.
    fn journal_value(&self) -> serde_json::Value {
        let excerpts: Vec<_> = self
            .excerpts
            .iter()
            .map(|e| {
                serde_json::json!({
                    "id": e.id, "revision": e.revision, "app": e.app, "area": e.area,
                    "method": e.method, "kind": e.kind, "first_ms": e.first_ms,
                    "last_ms": e.last_ms, "text": e.text,
                })
            })
            .collect();
        serde_json::json!({
            "version": self.version, "profile": self.profile, "session": self.session,
            "started_at": self.started_at, "capture_ms": self.capture_ms,
            "expires_at": self.expires_at, "excerpts": excerpts,
        })
    }
}
