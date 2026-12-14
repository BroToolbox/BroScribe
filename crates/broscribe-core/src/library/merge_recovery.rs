//! A transcript merge changes profiles before it publishes meeting.json.
//! The library has one writer. Keep the old contents of just the files
//! touched until the meeting rename commits the change.
use super::*;
use serde::{Deserialize, Serialize};

const PENDING: &str = ".pending-line-merge.json";

#[derive(Serialize, Deserialize)]
pub(super) struct Pending {
    meeting: MeetingId,
    original: String,
    writes: Vec<ProfileWrite>,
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
    pub(super) fn begin_transcript_merge(&self, meeting: &MeetingId) -> Result<()> {
        let original = meeting_hash(self, meeting)?;
        self.state().merge = Some(Pending {
            meeting: meeting.clone(),
            original,
            writes: Vec::new(),
        });
        Ok(())
    }

    pub(crate) fn with_transcript_merge<T>(
        &mut self,
        meeting: &MeetingId,
        edit: impl FnOnce(&mut Self) -> Result<T>,
    ) -> Result<T> {
        self.begin_transcript_merge(meeting)?;
        let result = edit(self);
        let pending = self.state().merge.take();
        if let Some(pending) = pending
            && !pending.writes.is_empty()
        {
            if result.is_err() {
                recover(self)?;
            } else if let Err(error) = clear(self, meeting) {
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
        let Some(pending) = &mut state.merge else {
            return Ok(());
        };
        let before = read_profile(&self.lib.person_dir(person).join(file))?;
        if before.as_deref().map(str::as_bytes) == bytes {
            return Ok(());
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
    let path = tx.root().join(PENDING);
    fs::remove_file(&path).map_err(|e| Error::io_at(&path, e))?;
    fsutil::sync_dir(tx.root())
}

pub(super) fn recover(tx: &WriteTx<'_>) -> Result<()> {
    let pending: Pending = match fsutil::read_json(&tx.root().join(PENDING)) {
        Err(Error::NotFound(_)) => return Ok(()),
        result => result?,
    };
    if meeting_hash(tx, &pending.meeting)? == pending.original {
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
            }
        }
    }
    clear(tx, &pending.meeting)
}
