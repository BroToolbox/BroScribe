//! Process-local read-through cache for Review's person-side voice evidence.
//! The canonical writer publishes voiceprints by replacing the file. Check
//! both its times and the containing directory's modification time before
//! reusing a parsed value. Mutations read through Library directly.

use std::collections::HashMap;
use std::hash::Hash;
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
    created: Option<SystemTime>,
    directory_modified: SystemTime,
}

impl Stamp {
    fn of(path: &Path) -> Option<Self> {
        let metadata = fs::metadata(path).ok()?;
        Self::from_metadata(path, &metadata)
    }

    fn from_metadata(path: &Path, metadata: &fs::Metadata) -> Option<Self> {
        let modified = metadata.modified().ok()?;
        let created = metadata.created().ok();
        // Coarse or unavailable file times cannot distinguish fast writes;
        // tolerate filesystems without creation time (`btime`, e.g. Linux)
        // as long as `modified` has sub-second precision.
        if [Some(modified), created].into_iter().flatten().all(|time| {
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

pub(super) struct CachedIdentityProfile {
    /// Confirmed samples with their decoded embedding vector and precomputed
    /// `f64` L2 norm (for bit-exact `identity::cosine_with_norms`).
    pub samples: Vec<(Voiceprint, Vec<f32>, f64)>,
    /// Indices into `samples` whose own independent-recording median scored
    /// strictly below the cached `similarity_floor` (empty when loaded without
    /// a floor for cross-person comparison only).
    pub low_self_samples: Vec<usize>,
}

struct IdentityProfileEntry {
    below_bits: Option<u32>,
    stamp: Stamp,
    profile: Arc<CachedIdentityProfile>,
}

const MAX_CACHED_PROFILES: usize = 1024;

/// Bounded cache with O(1) lookups and linear eviction over at most
/// [`MAX_CACHED_PROFILES`] entries when full.
struct LruMap<K, V> {
    tick: u64,
    entries: Option<HashMap<K, (u64, V)>>,
}

impl<K: Eq + Hash, V> LruMap<K, V> {
    const fn new() -> Self {
        Self {
            tick: 0,
            entries: None,
        }
    }

    fn get_mut<Q>(&mut self, key: &Q) -> Option<&mut V>
    where
        K: std::borrow::Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let map = self.entries.as_mut()?;
        let (tick, value) = map.get_mut(key)?;
        self.tick = self.tick.wrapping_add(1);
        *tick = self.tick;
        Some(value)
    }

    fn remove<Q>(&mut self, key: &Q)
    where
        K: std::borrow::Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        if let Some(map) = self.entries.as_mut() {
            map.remove(key);
        }
    }

    fn insert(&mut self, key: K, value: V) {
        let map = self.entries.get_or_insert_with(HashMap::new);
        if map.len() >= MAX_CACHED_PROFILES && !map.contains_key(&key) {
            // Evict least-recently-used key when full.
            let mut oldest_tick = u64::MAX;
            for &(tick, _) in map.values() {
                if tick < oldest_tick {
                    oldest_tick = tick;
                }
            }
            let mut evicted = false;
            map.retain(|_, (tick, _)| {
                if !evicted && *tick == oldest_tick {
                    evicted = true;
                    false
                } else {
                    true
                }
            });
        }
        self.tick = self.tick.wrapping_add(1);
        map.insert(key, (self.tick, value));
    }
}

static CACHE: Mutex<LruMap<PathBuf, (Stamp, Arc<Voiceprints>)>> = Mutex::new(LruMap::new());
type Summary = (PersonId, usize, bool);
static SUMMARY_CACHE: Mutex<LruMap<PathBuf, (Stamp, Arc<Summary>)>> = Mutex::new(LruMap::new());
static KEPT_CACHE: Mutex<LruMap<PathBuf, (Stamp, Arc<Kept>)>> = Mutex::new(LruMap::new());
static PERSON_NAME_CACHE: Mutex<LruMap<PathBuf, (Stamp, Arc<str>)>> = Mutex::new(LruMap::new());
static IDENTITY_PROFILE_CACHE: Mutex<LruMap<(PathBuf, String), IdentityProfileEntry>> =
    Mutex::new(LruMap::new());

fn read_cached<T: ?Sized>(
    store: &Mutex<LruMap<PathBuf, (Stamp, Arc<T>)>>,
    path: PathBuf,
    missing: Option<impl FnOnce() -> Arc<T>>,
    load: impl FnOnce(&Path) -> Result<Arc<T>>,
) -> Result<Arc<T>> {
    let metadata = fs::metadata(&path);
    let stamp = metadata
        .as_ref()
        .ok()
        .and_then(|metadata| Stamp::from_metadata(&path, metadata));
    {
        let mut cache = store.lock().unwrap_or_else(|error| error.into_inner());
        if let Some((cached_stamp, value)) = cache.get_mut(&path) {
            if stamp.as_ref() == Some(cached_stamp) {
                return Ok(Arc::clone(value));
            }
            cache.remove(&path);
        }
    }
    if let Some(default) = missing
        && metadata.is_err_and(|error| error.kind() == ErrorKind::NotFound)
    {
        return Ok(default());
    }
    let value = load(&path)?;
    if let Some(stamp) = stamp.filter(|stamp| Some(stamp) == Stamp::of(&path).as_ref()) {
        let mut cache = store.lock().unwrap_or_else(|error| error.into_inner());
        cache.insert(path, (stamp, Arc::clone(&value)));
    }
    Ok(value)
}

pub(super) fn read(lib: &Library, person: &PersonId) -> Result<Arc<Voiceprints>> {
    read_cached(
        &CACHE,
        lib.person_dir(person).join(paths::VOICEPRINTS_JSON),
        Some(|| Arc::new(Voiceprints::empty(person.clone()))),
        |_| Ok(Arc::new(lib.load_voiceprints(person)?)),
    )
}

/// [`Library::voiceprint_summary`], read again only once the file changed.
pub fn voiceprint_summary(lib: &Library, person: &PersonId) -> Result<Summary> {
    let summary = read_cached(
        &SUMMARY_CACHE,
        lib.person_dir(person).join(paths::VOICEPRINTS_JSON),
        Some(|| Arc::new((person.clone(), 0, false))),
        |_| Ok(Arc::new(lib.voiceprint_summary(person)?)),
    )?;
    Ok((*summary).clone())
}

pub(super) fn read_person_name(lib: &Library, person: &PersonId) -> Result<Arc<str>> {
    read_cached(
        &PERSON_NAME_CACHE,
        lib.person_dir(person).join(paths::PERSON_MD),
        None::<fn() -> Arc<str>>,
        |_| {
            Ok(Arc::from(super::review_person_name(
                &lib.load_person(person)?,
            )))
        },
    )
}

pub(super) fn read_kept(lib: &Library, person: &PersonId) -> Result<Arc<Kept>> {
    read_cached(
        &KEPT_CACHE,
        lib.person_dir(person).join(KEPT_FILE),
        Some(|| Arc::new(Kept::new())),
        |path| match fsutil::read_json(path) {
            Ok(kept) => Ok(Arc::new(kept)),
            Err(Error::NotFound(_)) => Ok(Arc::new(Kept::new())),
            Err(error) => Err(error),
        },
    )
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
    let key = (path.clone(), model.to_owned());
    let metadata = fs::metadata(&path);
    let stamp = metadata
        .as_ref()
        .ok()
        .and_then(|metadata| Stamp::from_metadata(&path, metadata));
    {
        let mut cache = IDENTITY_PROFILE_CACHE
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(entry) = cache.get_mut(&key) {
            if stamp.as_ref() == Some(&entry.stamp)
                && (entry.below_bits == below_bits || below_bits.is_none())
            {
                return Ok(Arc::clone(&entry.profile));
            }
            if stamp.as_ref() != Some(&entry.stamp) {
                cache.remove(&key);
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
            && cache
                .entries
                .as_ref()
                .and_then(|map| map.get(&key))
                .is_some_and(|(_, entry)| entry.below_bits.is_some() && entry.stamp == stamp);
        if !existing_richer {
            cache.insert(
                key,
                IdentityProfileEntry {
                    below_bits,
                    stamp,
                    profile: Arc::clone(&profile),
                },
            );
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
    fn a_summary_follows_every_change_of_the_voice_file() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path()).unwrap();
        let person = PersonId::parse("p-001236").unwrap();
        let summary = || voiceprint_summary(&lib, &person);
        assert_eq!(summary().unwrap(), (person.clone(), 0, false));
        let path = lib.person_dir(&person).join(paths::VOICEPRINTS_JSON);
        let mut prints = Voiceprints::empty(person.clone());
        for count in 1..=2 {
            prints.embeddings.push(Voiceprint {
                id: format!("synthetic-{count}"),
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
            assert_eq!(summary().unwrap(), (person.clone(), count, true));
        }
        // An unchanged file is not opened again.
        #[cfg(unix)]
        if Stamp::of(&path).is_some() {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
            assert_eq!(summary().unwrap(), (person.clone(), 2, true));
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        }
        // Forgotten.
        fs::remove_file(path).unwrap();
        assert_eq!(summary().unwrap(), (person.clone(), 0, false));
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
            let entries = cache.entries.as_ref().map_or(0, |map| {
                map.keys()
                    .filter(|(p, m)| *p == vp_path && m == "synthetic-model-2")
                    .count()
            });
            assert_eq!(entries, 1);
        }
    }
}
