//! Process-local read-through cache for Review's person-side voice evidence.
//! The canonical writer publishes voiceprints by replacing the file. Check
//! both its times and the containing directory's modification time before
//! reusing a parsed value. Mutations read through Library directly.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use std::{fs, io::ErrorKind};

use crate::{
    Error, Library, PersonId, Result, fsutil, paths,
    schema::{Voiceprint, Voiceprints},
};

use super::identity_checks::{KEPT_FILE, Kept};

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

struct KeptEntry {
    path: PathBuf,
    stamp: Stamp,
    kept: Arc<Kept>,
}

struct PersonNameEntry {
    path: PathBuf,
    stamp: Stamp,
    name: Arc<str>,
}

pub(super) struct CachedIdentityProfile {
    pub samples: Vec<(Voiceprint, Vec<f32>)>,
    /// Indices into `samples` whose own independent-recording median scored
    /// strictly below the cached `similarity_floor` (empty when loaded without
    /// a floor for cross-person comparison only).
    pub low_self_samples: Vec<usize>,
}

struct IdentityProfileEntry {
    path: PathBuf,
    model: String,
    below_bits: Option<u32>,
    stamp: Stamp,
    profile: Arc<CachedIdentityProfile>,
}

const MAX_CACHED_PROFILES: usize = 512;
static CACHE: Mutex<VecDeque<Entry>> = Mutex::new(VecDeque::new());
static KEPT_CACHE: Mutex<VecDeque<KeptEntry>> = Mutex::new(VecDeque::new());
static PERSON_NAME_CACHE: Mutex<VecDeque<PersonNameEntry>> = Mutex::new(VecDeque::new());
static IDENTITY_PROFILE_CACHE: Mutex<VecDeque<IdentityProfileEntry>> = Mutex::new(VecDeque::new());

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

pub(super) fn read_person_name(lib: &Library, person: &PersonId) -> Result<Arc<str>> {
    let path = lib.person_dir(person).join(paths::PERSON_MD);
    let metadata = fs::metadata(&path);
    let stamp = metadata
        .as_ref()
        .ok()
        .and_then(|metadata| Stamp::from_metadata(&path, metadata));
    {
        let mut cache = PERSON_NAME_CACHE
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(position) = cache.iter().position(|entry| entry.path == path) {
            let entry = cache
                .remove(position)
                .expect("position came from this cache");
            if stamp.as_ref() == Some(&entry.stamp) {
                let name = Arc::clone(&entry.name);
                cache.push_back(entry);
                return Ok(name);
            }
        }
    }
    let loaded = lib.load_person(person)?;
    let name: Arc<str> = Arc::from(super::review_person_name(&loaded));
    if let Some(stamp) = stamp.filter(|stamp| Some(stamp) == Stamp::of(&path).as_ref()) {
        let mut cache = PERSON_NAME_CACHE
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(position) = cache.iter().position(|entry| entry.path == path) {
            cache.remove(position);
        }
        if cache.len() == MAX_CACHED_PROFILES {
            cache.pop_front();
        }
        cache.push_back(PersonNameEntry {
            path,
            stamp,
            name: Arc::clone(&name),
        });
    }
    Ok(name)
}

pub(super) fn read_kept(lib: &Library, person: &PersonId) -> Result<Arc<Kept>> {
    let path = lib.person_dir(person).join(KEPT_FILE);
    let metadata = fs::metadata(&path);
    let stamp = metadata
        .as_ref()
        .ok()
        .and_then(|metadata| Stamp::from_metadata(&path, metadata));
    let mut cache = KEPT_CACHE.lock().unwrap_or_else(|error| error.into_inner());
    if let Some(position) = cache.iter().position(|entry| entry.path == path) {
        let entry = cache
            .remove(position)
            .expect("position came from this cache");
        if stamp.as_ref() == Some(&entry.stamp) {
            let kept = Arc::clone(&entry.kept);
            cache.push_back(entry);
            return Ok(kept);
        }
    }
    if metadata.is_err_and(|error| error.kind() == ErrorKind::NotFound) {
        return Ok(Arc::new(Kept::new()));
    }
    let kept: Kept = match fsutil::read_json(&path) {
        Ok(kept) => kept,
        Err(Error::NotFound(_)) => return Ok(Arc::new(Kept::new())),
        Err(error) => return Err(error),
    };
    let kept = Arc::new(kept);
    if let Some(stamp) = stamp.filter(|stamp| Some(stamp) == Stamp::of(&path).as_ref()) {
        if cache.len() == MAX_CACHED_PROFILES {
            cache.pop_front();
        }
        cache.push_back(KeptEntry {
            path,
            stamp,
            kept: Arc::clone(&kept),
        });
    }
    Ok(kept)
}

pub(super) fn read_identity_profile(
    lib: &Library,
    person: &PersonId,
    model: &str,
    below: Option<f32>,
    build: impl FnOnce(&Voiceprints) -> Result<CachedIdentityProfile>,
) -> Result<Arc<CachedIdentityProfile>> {
    let path = lib.person_dir(person).join(paths::VOICEPRINTS_JSON);
    let below_bits = below.map(f32::to_bits);
    let metadata = fs::metadata(&path);
    let stamp = metadata
        .as_ref()
        .ok()
        .and_then(|metadata| Stamp::from_metadata(&path, metadata));
    {
        let mut cache = IDENTITY_PROFILE_CACHE
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let position = cache
            .iter()
            .position(|entry| {
                entry.path == path && entry.model == model && entry.below_bits == below_bits
            })
            .or_else(|| {
                below_bits.is_none().then(|| {
                    cache
                        .iter()
                        .position(|entry| entry.path == path && entry.model == model)
                })?
            });
        if let Some(position) = position {
            let entry = cache
                .remove(position)
                .expect("position came from this cache");
            if stamp.as_ref() == Some(&entry.stamp) {
                let profile = Arc::clone(&entry.profile);
                cache.push_back(entry);
                return Ok(profile);
            }
        }
    }
    if metadata.is_err_and(|error| error.kind() == ErrorKind::NotFound) {
        return Ok(Arc::new(CachedIdentityProfile {
            samples: Vec::new(),
            low_self_samples: Vec::new(),
        }));
    }
    let prints = read(lib, person)?;
    let profile = Arc::new(build(&prints)?);
    if let Some(stamp) = stamp.filter(|stamp| Some(stamp) == Stamp::of(&path).as_ref()) {
        let mut cache = IDENTITY_PROFILE_CACHE
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let existing_richer = below_bits.is_none()
            && cache.iter().any(|entry| {
                entry.path == path
                    && entry.model == model
                    && entry.below_bits.is_some()
                    && entry.stamp == stamp
            });
        if !existing_richer {
            cache.retain(|entry| !(entry.path == path && entry.model == model));
            if cache.len() == MAX_CACHED_PROFILES {
                cache.pop_front();
            }
            cache.push_back(IdentityProfileEntry {
                path,
                model: model.to_owned(),
                below_bits,
                stamp,
                profile: Arc::clone(&profile),
            });
        }
    }
    Ok(profile)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ops::identity_checks::KeptValue;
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
                speaker_track: None,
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

    #[test]
    fn kept_and_identity_profile_caches_reuse_and_invalidate() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path()).unwrap();
        let person = PersonId::parse("p-001235").unwrap();
        let prints = Voiceprints::empty(person.clone());
        lib.write(|tx| tx.save_voiceprints(&prints)).unwrap();
        let kept_path = lib.person_dir(&person).join(KEPT_FILE);
        assert!(read_kept(&lib, &person).unwrap().is_empty());
        let mut map = Kept::new();
        map.insert(
            "m-000001/S1/synthetic-model".into(),
            KeptValue::Legacy("rev1".into()),
        );
        fsutil::write_json_atomic(&kept_path, &map).unwrap();
        let first_kept = read_kept(&lib, &person).unwrap();
        let second_kept = read_kept(&lib, &person).unwrap();
        assert_eq!(*first_kept, map);
        if Stamp::of(&kept_path).is_some() {
            assert!(Arc::ptr_eq(&first_kept, &second_kept));
        }
        map.insert(
            "sample/vp-1/synthetic-model".into(),
            KeptValue::Legacy("rev2".into()),
        );
        fsutil::write_json_atomic(&kept_path, &map).unwrap();
        assert_eq!(*read_kept(&lib, &person).unwrap(), map);
        fs::remove_file(&kept_path).unwrap();
        assert!(read_kept(&lib, &person).unwrap().is_empty());

        let vp_path = lib.person_dir(&person).join(paths::VOICEPRINTS_JSON);
        let mut builds = 0usize;
        let p1 = read_identity_profile(&lib, &person, "synthetic-model", Some(0.35), |_| {
            builds += 1;
            Ok(CachedIdentityProfile {
                samples: Vec::new(),
                low_self_samples: Vec::new(),
            })
        })
        .unwrap();
        let p2 = read_identity_profile(&lib, &person, "synthetic-model", Some(0.35), |_| {
            builds += 1;
            Ok(CachedIdentityProfile {
                samples: Vec::new(),
                low_self_samples: Vec::new(),
            })
        })
        .unwrap();
        let p3 = read_identity_profile(&lib, &person, "synthetic-model", None, |_| {
            builds += 1;
            Ok(CachedIdentityProfile {
                samples: Vec::new(),
                low_self_samples: Vec::new(),
            })
        })
        .unwrap();
        if Stamp::of(&vp_path).is_some() {
            assert_eq!(builds, 1);
            assert!(Arc::ptr_eq(&p1, &p2));
            assert!(Arc::ptr_eq(&p1, &p3));
            // Inserting a `None` build followed by a `Some` build for another
            // model must still retain at most one entry per `(path, model)`.
            let _ = read_identity_profile(&lib, &person, "synthetic-model-2", None, |_| {
                Ok(CachedIdentityProfile {
                    samples: Vec::new(),
                    low_self_samples: Vec::new(),
                })
            })
            .unwrap();
            let _ = read_identity_profile(&lib, &person, "synthetic-model-2", Some(0.35), |_| {
                Ok(CachedIdentityProfile {
                    samples: Vec::new(),
                    low_self_samples: Vec::new(),
                })
            })
            .unwrap();
            let cache = IDENTITY_PROFILE_CACHE
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let entries = cache
                .iter()
                .filter(|e| e.path == vp_path && e.model == "synthetic-model-2")
                .count();
            assert_eq!(entries, 1);
        }
    }
}
