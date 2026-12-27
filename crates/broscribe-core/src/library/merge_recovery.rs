//! A transcript merge or a naming changes profiles before it publishes
//! meeting.json.
//! The library has one writer. Keep the old contents of just the files
//! touched until the meeting rename commits the change.
use super::*;
use serde::{Deserialize, Serialize};

const PENDING: &str = ".pending-line-merge.json";

#[cfg(test)]
thread_local! {
    pub(crate) static FAIL_NEXT_RECOVER: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

impl Library {
    #[cfg(test)]
    pub(crate) fn fail_next_merge_recovery() {
        FAIL_NEXT_RECOVER.set(true);
    }

    pub(crate) fn transcript_merge_pending(root: &Path) -> Result<bool> {
        let path = root.join(PENDING);
        path.try_exists().map_err(|e| Error::io_at(&path, e))
    }

    /// Keep a supported rollback from handing a half-published merge to a
    /// binary that cannot interpret its receipt. Protected locations include
    /// caches and dormant profiles, so don't create a library or open an index.
    pub fn guard_rollback(root: &Path) -> Result<Option<LockGuard>> {
        let marker = root.join(paths::INDEX_DIR);
        let people = root.join(paths::PEOPLE_DIR);
        let guard = if marker.try_exists().map_err(|e| Error::io_at(&marker, e))?
            || people.try_exists().map_err(|e| Error::io_at(&people, e))?
        {
            Some(LibraryLock::acquire(root, Duration::ZERO)?)
        } else {
            None
        };
        if Self::transcript_merge_pending(root)? {
            return Err(Error::Service {
                code: "transcript_merge_pending",
                message: format!(
                    "Before restoring the previous version, finish transcript merge recovery in {} with the current version. The next library write retries recovery.",
                    root.display()
                ),
            });
        }
        Ok(guard)
    }
}

#[derive(Serialize, Deserialize)]
pub(super) struct Pending {
    meeting: MeetingId,
    original: String,
    writes: Vec<ProfileWrite>,
    /// Only in memory, before the first profile change. A receipt on disk
    /// always has the hash of the original meeting.json bytes.
    #[serde(skip)]
    deferred_at: Option<usize>,
}

#[derive(Serialize, Deserialize)]
struct ProfileWrite {
    person: PersonId,
    file: String,
    before: Option<String>,
    after_hash: Option<String>,
}

fn meeting_hash(tx: &WriteTx<'_>, id: &MeetingId) -> Result<String> {
    let path = tx.meeting_dir(id)?.join(paths::MEETING_JSON);
    Ok(schema::sha256_hex(
        &fs::read(&path).map_err(|e| Error::io_at(&path, e))?,
    ))
}

fn read_profile(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(Error::io_at(path, e)),
    }
}

impl WriteTx<'_> {
    /// Journal profile changes made by `publish`, which must save the meeting last.
    /// On failure, restore them only if the original record is still current.
    pub fn with_profile_recovery<T>(
        &mut self,
        meeting: &MeetingId,
        publish: impl FnOnce(&mut Self) -> Result<T>,
    ) -> Result<T> {
        // Most reprocessing changes no profiles. Hash the original file only
        // if a profile is about to change, while the writer still owns it.
        self.begin_profile_recovery(meeting, true)?;
        let result = publish(self);
        self.finish_transcript_merge(result)
    }

    pub(crate) fn begin_transcript_merge(&self, meeting: &MeetingId) -> Result<()> {
        self.begin_profile_recovery(meeting, false)
    }

    fn begin_profile_recovery(&self, meeting: &MeetingId, defer_hash: bool) -> Result<()> {
        if self.state().merge.is_some() {
            return Err(Error::Internal(
                "nested transcript merge recovery receipt is not allowed".into(),
            ));
        }
        if Library::transcript_merge_pending(self.root())? {
            recover(self, None)?;
        }
        let (original, deferred_at) = if defer_hash {
            (String::new(), Some(self.record_writes()))
        } else {
            (meeting_hash(self, meeting)?, None)
        };
        self.state().merge = Some(Pending {
            meeting: meeting.clone(),
            original,
            writes: Vec::new(),
            deferred_at,
        });
        Ok(())
    }

    pub(crate) fn finish_transcript_merge<T>(&mut self, result: Result<T>) -> Result<T> {
        let pending = self.state().merge.take();
        if let Some(pending) = pending
            && !pending.writes.is_empty()
        {
            if let Err(operation) = &result {
                if let Err(rollback) = recover(self, None) {
                    return Err(Error::Service {
                        code: operation.code(),
                        message: format!(
                            "{operation}. Merge recovery also failed ({rollback}). Recovery file: {}",
                            self.root().join(PENDING).display()
                        ),
                    });
                }
            } else if let Err(error) = clear(self, &pending.meeting) {
                tracing::warn!(
                    code = error.code(),
                    "will finish merge cleanup on the next write"
                );
            }
        }
        result
    }

    pub(crate) fn before_merge_write(
        &self,
        person: &PersonId,
        file: &str,
        bytes: Option<&[u8]>,
    ) -> Result<()> {
        let mut state = self.state();
        let Some(pending) = &state.merge else {
            return Ok(());
        };
        let before = read_profile(&self.lib.person_dir(person).join(file))?;
        if before.as_deref().map(str::as_bytes) == bytes {
            return Ok(());
        }
        let mut original = None;
        if let Some(writes) = pending.deferred_at {
            if writes != state.record_writes {
                return Err(Error::Internal(
                    "profile recovery must start before publishing the meeting".into(),
                ));
            }
            // meeting_hash looks up the folder through this same transaction.
            let meeting = pending.meeting.clone();
            drop(state);
            original = Some(meeting_hash(self, &meeting)?);
            state = self.state();
        }
        let pending = state.merge.as_mut().expect("active profile recovery");
        if let Some(original) = original {
            pending.original = original;
            pending.deferred_at = None;
        }
        pending.writes.push(ProfileWrite {
            person: person.clone(),
            file: file.into(),
            before,
            after_hash: bytes.map(schema::sha256_hex),
        });
        let path = self.root().join(PENDING);
        fsutil::write_atomic_with_mode(&path, &fsutil::json_bytes(&path, pending)?, Some(0o600))
    }
}

fn clear(tx: &WriteTx<'_>, meeting: &MeetingId) -> Result<()> {
    // A rename may have succeeded even when its directory sync failed.
    fsutil::sync_dir(&tx.meeting_dir(meeting)?)?;
    remove_receipt(tx)
}

fn remove_receipt(tx: &WriteTx<'_>) -> Result<()> {
    let path = tx.root().join(PENDING);
    fs::remove_file(&path).map_err(|e| Error::io_at(&path, e))?;
    fsutil::sync_dir(tx.root())
}

impl WriteTx<'_> {
    /// A proven deletion may deliberately leave unrelated files in the
    /// folder. Retire only that meeting's receipt after cleanup commits.
    pub(crate) fn finish_deleted_merge(&self, id: &MeetingId) -> Result<()> {
        match fsutil::read_json::<Pending>(&self.root().join(PENDING)) {
            Ok(pending) if pending.meeting == *id => remove_receipt(self),
            Ok(_) | Err(Error::NotFound(_)) => Ok(()),
            Err(error) => Err(error),
        }
    }
}

pub(super) fn recover(tx: &WriteTx<'_>, cleanup: Option<&MeetingId>) -> Result<()> {
    let pending: Pending = match fsutil::read_json(&tx.root().join(PENDING)) {
        Err(Error::NotFound(_)) => return Ok(()),
        result => result?,
    };
    #[cfg(test)]
    if FAIL_NEXT_RECOVER.replace(false) {
        return Err(Error::Internal("injected merge recovery failure".into()));
    }
    let current = match meeting_hash(tx, &pending.meeting) {
        // A missing meeting.json alone can mean a restore is in progress.
        // Never restore samples from a meeting that really was deleted.
        Err(Error::NotFound(_)) if tx.lib.meeting_folder_absent(&pending.meeting)? => {
            return remove_receipt(tx);
        }
        // Keep the receipt through preview, cancellation and pending cleanup.
        Err(Error::NotFound(_)) if cleanup == Some(&pending.meeting) => return Ok(()),
        result => result?,
    };
    if current == pending.original {
        for write in pending.writes.into_iter().rev() {
            if !matches!(
                write.file.as_str(),
                paths::PERSON_MD | paths::VOICEPRINTS_JSON | crate::ops::IDENTITY_CHECKS_FILE
            ) {
                return Err(Error::Schema(
                    "unknown file in pending transcript merge".into(),
                ));
            }
            let dir = tx.lib.person_dir(&write.person);
            let path = dir.join(&write.file);
            // The write may not have happened, or a previous recovery may
            // already have undone it. Leave independent changes alone.
            if read_profile(&path)?.map(|s| schema::sha256_hex(s.as_bytes())) != write.after_hash {
                // A previous recovery may have stopped between the rename
                // (or unlink) and its directory sync.
                if dir.try_exists().map_err(|e| Error::io_at(&dir, e))? {
                    fsutil::sync_dir(&dir)?;
                }
                continue;
            }
            if write.file == paths::PERSON_MD {
                tx.index_changed(IndexItem::Person(write.person))?;
                tx.state().people = None;
            }
            if let Some(before) = write.before {
                fsutil::write_atomic(&path, before.as_bytes())?;
            } else {
                fs::remove_file(&path).map_err(|e| Error::io_at(&path, e))?;
                fsutil::sync_dir(&dir)?;
                // Only the empty folder of a profile this change created.
                let _ = fs::remove_dir(&dir);
            }
        }
    }
    clear(tx, &pending.meeting)
}
