//! Process-local read-through cache for Review's person-side voice evidence.
//! The canonical writer publishes voiceprints by replacing the file. Check
//! both its times and the containing directory's modification time before
//! reusing a parsed value. Mutations read through Library directly.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use std::{fs, io::ErrorKind};

use crate::{Library, PersonId, Result, paths, schema::Voiceprints};

#[derive(PartialEq, Eq)]
struct Stamp {
    len: u64,
    modified: SystemTime,
    created: SystemTime,
    directory_modified: SystemTime,
}

impl Stamp {
    fn of(path: &Path) -> Option<Self> {
        let metadata = fs::metadata(path).ok()?;
        Self::from_metadata(path, &metadata)
    }

    fn from_metadata(path: &Path, metadata: &fs::Metadata) -> Option<Self> {
        let modified = metadata.modified().ok()?;
        let created = metadata.created().ok()?;
        // Coarse or unavailable file times cannot distinguish fast writes.
        if [modified, created].into_iter().all(|time| {
            time.duration_since(UNIX_EPOCH)
                .is_ok_and(|time| time.subsec_nanos() == 0)
        }) {
            return None;
        }
        Some(Self {
            len: metadata.len(),
            modified,
            created,
            directory_modified: fs::metadata(path.parent()?).ok()?.modified().ok()?,
        })
    }
}

struct Entry {
    path: PathBuf,
    stamp: Stamp,
    prints: Arc<Voiceprints>,
}

const MAX_CACHED_PROFILES: usize = 128;
static CACHE: Mutex<VecDeque<Entry>> = Mutex::new(VecDeque::new());

pub(super) fn read(lib: &Library, person: &PersonId) -> Result<Arc<Voiceprints>> {
    let path = lib.person_dir(person).join(paths::VOICEPRINTS_JSON);
    let metadata = fs::metadata(&path);
    let stamp = metadata
        .as_ref()
        .ok()
        .and_then(|metadata| Stamp::from_metadata(&path, metadata));
    let mut cache = CACHE.lock().unwrap_or_else(|error| error.into_inner());
    if let Some(position) = cache.iter().position(|entry| entry.path == path) {
        let entry = cache
            .remove(position)
            .expect("position came from this cache");
        if stamp.as_ref() == Some(&entry.stamp) {
            let prints = Arc::clone(&entry.prints);
            cache.push_back(entry);
            return Ok(prints);
        }
    }
    if metadata.is_err_and(|error| error.kind() == ErrorKind::NotFound) {
        return Ok(Arc::new(Voiceprints::empty(person.clone())));
    }
    let prints = Arc::new(lib.load_voiceprints(person)?);
    if let Some(stamp) = stamp.filter(|stamp| Some(stamp) == Stamp::of(&path).as_ref()) {
        if cache.len() == MAX_CACHED_PROFILES {
            cache.pop_front();
        }
        cache.push_back(Entry {
            path,
            stamp,
            prints: Arc::clone(&prints),
        });
    }
    Ok(prints)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::{
        Strength, Voiceprint, VoiceprintKind, VoiceprintSource, encode_vector, now,
    };

    #[test]
    fn review_reuses_unchanged_voiceprints_and_sees_replacement_and_removal() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path()).unwrap();
        let person = PersonId::parse("p-001234").unwrap();
        let mut prints = Voiceprints::empty(person.clone());
        lib.write(|tx| tx.save_voiceprints(&prints)).unwrap();
        let first = read(&lib, &person).unwrap();
        let second = read(&lib, &person).unwrap();
        let path = lib.person_dir(&person).join(paths::VOICEPRINTS_JSON);
        if Stamp::of(&path).is_some() {
            assert!(Arc::ptr_eq(&first, &second));
        }
        prints.embeddings.push(Voiceprint {
            id: "synthetic-print".into(),
            model: "synthetic-model".into(),
            dim: 2,
            vector_b64: encode_vector(&[1.0, 0.0]),
            source: VoiceprintSource {
                kind: VoiceprintKind::Enrollment,
                meeting_id: None,
                sha256: Some("ab".repeat(32)),
                start: 0.0,
                end: 5.0,
                ranges: Vec::new(),
                speaker_id: None,
                speaker_namespace: String::new(),
                line: None,
            },
            device: None,
            strength: Strength::Confirmed,
            created_at: now(),
        });
        lib.write(|tx| tx.save_voiceprints(&prints)).unwrap();
        assert_eq!(*read(&lib, &person).unwrap(), prints);
        fs::remove_file(path).unwrap();
        assert!(read(&lib, &person).unwrap().embeddings.is_empty());
    }
}
