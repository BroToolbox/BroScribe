//! Offline per-profile maintenance admission. Take this lock before any
//! endpoint, configuration, library or subordinate lock. Never unlink its inode.
//! This coordinates cooperating actors, not outside writers replacing control
//! paths/inodes, including a path swap between metadata validation and open.

use std::fs::{self, File, TryLockError};
use std::io::{ErrorKind, Read as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::{Error, Result, fsutil};

pub const REQUEST_FILE: &str = "maintenance.request";
pub const LOCK_FILE: &str = "maintenance.lock";
pub const ERROR_CODE: &str = "maintenance";
pub const BUSY_CODE: &str = "maintenance_busy";
pub const CLAIMS_READ_WARNING: &str = "Couldn't read the profile claims registry";
const POLL: Duration = Duration::from_millis(50);

pub const PROFILE_MARKER: &str = ".broscribe-profile";
pub(crate) const PROFILE_LOCATION: &str = ".broscribe-profile-location";
const PROFILE_LOCATION_LOCK: &str = ".broscribe-profile-location.lock";
// Both claims retain every former path needed by unfinished jobs. Bound the
// complete serialized history on both read and write, without dropping paths.
const MAX_LOCATION_BYTES: usize = 1024 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProfileMarker {
    schema: u32,
    id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    location: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    isolated: bool,
}

/// Read a marker without claiming the folder. Unknown, malformed and
/// non-regular markers do not identify a BroScribe profile.
pub fn profile_id(data_dir: &Path) -> Result<Option<String>> {
    Ok(read_profile(data_dir)?.map(|marker| marker.id))
}

fn read_profile(data_dir: &Path) -> Result<Option<ProfileMarker>> {
    const LIMIT: u64 = 256;
    let path = data_dir.join(PROFILE_MARKER);
    let meta = match fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(Error::io_at(&path, error)),
    };
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        if meta.file_attributes() & 0x400 != 0 {
            return Ok(None);
        }
    }
    if !meta.is_file() || meta.len() > LIMIT {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    File::open(&path)
        .and_then(|file| file.take(LIMIT + 1).read_to_end(&mut bytes))
        .map_err(|error| Error::io_at(&path, error))?;
    Ok(serde_json::from_slice::<ProfileMarker>(&bytes)
        .ok()
        .filter(|marker| {
            marker.schema == 1
                && marker.id.len() == 32
                && marker
                    .id
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        }))
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct ProfileLocation {
    id: String,
    path: PathBuf,
    pub(crate) copied_at: Option<chrono::DateTime<chrono::FixedOffset>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    previous_paths: Vec<PathBuf>,
}

impl ProfileLocation {
    /// Old spellings of a path below the currently confirmed profile root.
    pub(crate) fn previous_locations<'a>(
        &'a self,
        path: &'a Path,
    ) -> impl Iterator<Item = PathBuf> + 'a {
        let relative = path.strip_prefix(&self.path).ok();
        self.previous_paths.iter().filter_map(move |root| {
            let mut previous = root.clone();
            previous.extend(relative?.components());
            Some(previous)
        })
    }
}

fn strict_profile(data_dir: &Path) -> Result<Option<ProfileMarker>> {
    let path = data_dir.join(PROFILE_MARKER);
    let marker = read_profile(data_dir)?;
    if marker.is_none() && regular_or_missing(&path)? {
        return Err(Error::InvalidInput(format!(
            "Invalid BroScribe profile marker at {}",
            path.display()
        )));
    }
    Ok(marker)
}

fn check_location_size(bytes: usize) -> Result<()> {
    if bytes > MAX_LOCATION_BYTES {
        return Err(Error::InvalidInput(
            "BroScribe profile location history is too large".into(),
        ));
    }
    Ok(())
}

fn location_record(path: &Path) -> Result<Option<String>> {
    if !regular_or_missing(path)? {
        return Ok(None);
    }
    let mut record = String::new();
    File::open(path)
        .and_then(|file| {
            file.take(MAX_LOCATION_BYTES as u64 + 1)
                .read_to_string(&mut record)
        })
        .map_err(|error| Error::io_at(path, error))?;
    check_location_size(record.len())?;
    Ok(Some(record))
}

fn decode_location(record: &str) -> Option<ProfileLocation> {
    serde_json::from_str::<ProfileLocation>(record)
        .ok()
        .filter(|claim| {
            claim.path.is_absolute() && claim.previous_paths.iter().all(|p| p.is_absolute())
        })
}

/// Retire the claim of a removed profile while its exclusive admission is held.
pub fn retire_profile_claim(root: &Path, data_dir: &Path, id: &str) -> Result<bool> {
    if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Ok(false);
    }
    regular_or_missing(&root.join(".lock"))?;
    regular_or_missing(&root.join(".lock-waiters"))?;
    let _registry = crate::lock::LibraryLock::acquire(root, ModeLease::DEFAULT_WAIT)?;
    let path = root.join(id);
    if fs::symlink_metadata(data_dir.join(PROFILE_MARKER))
        .is_err_and(|e| e.kind() == ErrorKind::NotFound)
        && location_record(&path)?
            .as_deref()
            .and_then(decode_location)
            .is_some_and(|claim| {
                claim.id == id
                    && crate::cleanup::path_identity(&claim.path)
                        == crate::cleanup::path_identity(data_dir)
            })
    {
        fs::remove_file(&path).map_err(|e| Error::io_at(&path, e))?;
        return Ok(true);
    }
    Ok(false)
}

// Read compatibility for the two historical timestamp encodings. New
// bindings store the canonical path directly, including where to look for
// the original. Old hashes cannot reveal a path when it isn't registered.
fn is_legacy_location(path: &Path, hash: &str) -> bool {
    let bytes = path.as_os_str().as_encoded_bytes();
    let Ok(created) = fs::metadata(path).and_then(|meta| meta.created()) else {
        return crate::schema::sha256_hex(bytes) == hash;
    };
    let Ok(elapsed) = created.duration_since(std::time::UNIX_EPOCH) else {
        return false;
    };
    let seconds = elapsed.as_secs();
    let nanos = elapsed.subsec_nanos();
    let intervals = 116_444_736_000_000_000 + elapsed.as_nanos() / 100;
    [
        format!("SystemTime {{ tv_sec: {seconds}, tv_nsec: {nanos} }}"),
        format!("SystemTime {{ intervals: {intervals} }}"),
    ]
    .iter()
    .any(|stamp| crate::schema::sha256_hex(&[bytes, b"\0", stamp.as_bytes()].concat()) == hash)
}

fn live_elsewhere(location: &ProfileLocation, id: &str, here: &Path) -> Result<bool> {
    Ok(location.id == id
        && crate::cleanup::path_identity(&location.path) != here
        && strict_profile(&location.path)?.is_some_and(|marker| marker.id == id))
}

fn claim_profile(
    data_dir: &Path,
    claims: Option<&Path>,
    wait: Duration,
) -> Result<Option<&'static str>> {
    let here = data_dir
        .canonicalize()
        .map_err(|e| Error::io_at(data_dir, e))?;
    let lock = here.join(PROFILE_LOCATION_LOCK);
    regular_or_missing(&lock)?;
    let _local = crate::lock::acquire_file(&lock, &here, wait)?;
    let existing = strict_profile(&here)?;
    let fresh = existing.is_none();
    let mut marker = existing.unwrap_or_else(|| ProfileMarker {
        schema: 1,
        id: format!("{:032x}", rand::random::<u128>()),
        location: None,
        isolated: false,
    });
    let sidecar = here.join(PROFILE_LOCATION);
    let record = location_record(&sidecar)?;
    let local = record
        .as_deref()
        .and_then(decode_location)
        .filter(|claim| claim.id == marker.id);
    let registry = (|| {
        let shared = claims
            .map(|root| {
                fsutil::create_dir_durable(root)?;
                crate::lock::LibraryLock::acquire(root, wait)
            })
            .transpose()?;
        let registered = claims
            .map(|root| location_record(&root.join(&marker.id)))
            .transpose()?
            .flatten();
        let peer = registered
            .as_deref()
            .map(|record| {
                decode_location(record)
                    .filter(|claim| claim.id == marker.id)
                    .ok_or_else(|| {
                        Error::InvalidInput("Invalid BroScribe profile location claim".into())
                    })
            })
            .transpose()?;
        let copied = match &peer {
            Some(claim) => live_elsewhere(claim, &marker.id, &here)?,
            None => false,
        };
        Ok::<_, Error>((shared, peer, copied))
    })();
    let (_shared, peer, mut copied) = match registry {
        Ok(registry) => registry,
        Err(error) if !fresh => {
            tracing::warn!(code = error.code(), "{}", CLAIMS_READ_WARNING);
            return Ok(local
                .is_some_and(|location| location.path == here)
                .then(|| error.code()));
        }
        Err(error) => return Err(error),
    };
    let registration = (|| {
        if let Some(claim) = &local {
            copied |= live_elsewhere(claim, &marker.id, &here)?;
        }
        if local.is_none()
            && peer.is_none()
            && !fresh
            && let Some(hash) = marker.location.as_deref().or(record.as_deref())
            && !is_legacy_location(&here, hash)
        {
            return Ok(None);
        }
        if copied {
            marker.id = format!("{:032x}", rand::random::<u128>());
            marker.location = None;
            marker.isolated = true;
        }
        let mut previous_paths = Vec::new();
        if !copied && let Some(previous) = local.as_ref().or(peer.as_ref()) {
            previous_paths.clone_from(&previous.previous_paths);
            if previous.path != here && !previous_paths.contains(&previous.path) {
                previous_paths.push(previous.path.clone());
            }
            previous_paths.retain(|path| path != &here);
        }
        let binding = ProfileLocation {
            id: marker.id.clone(),
            path: here.clone(),
            copied_at: if copied {
                Some(crate::schema::now())
            } else {
                local.as_ref().and_then(|claim| claim.copied_at)
            },
            previous_paths,
        };
        if let Some(root) = claims
            && peer.as_ref() != Some(&binding)
        {
            write_control(&root.join(&marker.id), &binding)?;
        }
        if local.as_ref() != Some(&binding) {
            write_control(&sidecar, &binding)?;
        }
        Ok::<_, Error>(Some(copied))
    })();
    match registration {
        Ok(Some(copied)) if fresh || copied => {
            write_control(&here.join(PROFILE_MARKER), &marker)?;
            Ok(None)
        }
        Ok(_) => Ok(None),
        // An existing profile can still open when the original cannot be
        // checked. Its unconfirmed location keeps capture and cleanup fenced.
        Err(error) if !fresh && local.as_ref().is_none_or(|location| location.path != here) => {
            tracing::warn!(
                code = error.code(),
                "could not confirm the BroScribe profile location"
            );
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

fn write_control(path: &Path, record: &impl Serialize) -> Result<()> {
    let bytes = serde_json::to_vec(record).map_err(|error| Error::Internal(error.to_string()))?;
    check_location_size(bytes.len())?;
    fsutil::write_atomic_with_mode(path, &bytes, Some(0o600))
}

pub(crate) fn profile_binding(data_dir: &Path) -> Result<(bool, Option<ProfileLocation>)> {
    let Some(marker) = strict_profile(data_dir)? else {
        return Ok((true, None));
    };
    let record = location_record(&data_dir.join(PROFILE_LOCATION))?;
    let binding = record
        .as_deref()
        .and_then(decode_location)
        .filter(|claim| claim.id == marker.id && claim.path == data_dir);
    Ok((binding.is_some(), binding))
}

/// A copy leaves the inherited storage intact and starts with an empty namespace.
pub fn profile_storage(data_dir: &Path, base: &Path) -> PathBuf {
    match strict_profile(data_dir) {
        Ok(Some(marker)) if marker.isolated => base.join(".profiles").join(marker.id),
        Ok(_) => base.to_owned(),
        Err(error) => {
            tracing::error!(
                code = error.code(),
                "could not read the BroScribe profile marker"
            );
            base.to_owned()
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Normal,
    Maintenance,
}

#[derive(Debug)]
struct ModeLock {
    file: File,
    path: PathBuf,
}

impl ModeLock {
    fn open(data_dir: &Path) -> Result<Self> {
        if !data_dir.is_absolute() {
            return Err(Error::InvalidInput(
                "maintenance admission requires an absolute data directory".into(),
            ));
        }
        fsutil::create_dir_durable(data_dir)?;
        let path = data_dir.join(LOCK_FILE);
        regular_or_missing(&path)?;
        let file = crate::lock::open_lock_file(&path)?;
        if !file
            .metadata()
            .map_err(|e| Error::io_at(&path, e))?
            .is_file()
        {
            return Err(not_regular(&path));
        }
        Ok(Self { file, path })
    }

    fn data_dir(&self) -> &Path {
        // The path is always an absolute directory joined with LOCK_FILE.
        self.path.parent().expect("maintenance lock has a parent")
    }
}

/// Unlocks explicitly, as `LockGuard` does: flock locks belong to the open
/// file description, and a child forked by another thread holds a copy of
/// it until its exec closes it (close-on-exec). Closing only this descriptor
/// would leave the lock held through that copy; unlocking releases it.
impl Drop for ModeLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// Shared admission for one profile, with its mode latched while locked.
/// Retain through every effect and runtime/thread teardown; children admit
/// independently. Mode changes must wait for this owner to finish.
#[derive(Debug)]
pub struct ModeLease {
    lock: ModeLock,
    mode: Mode,
    profile_claims_error: Option<&'static str>,
}

impl ModeLease {
    pub const DEFAULT_WAIT: Duration = Duration::from_secs(5);

    pub fn acquire(data_dir: &Path, wait: Duration) -> Result<Self> {
        Self::acquire_with_claims(data_dir, wait, None)
    }

    /// `claims` is the same per-user registry for each profile on this host.
    pub fn acquire_with_claims(
        data_dir: &Path,
        wait: Duration,
        claims: Option<&Path>,
    ) -> Result<Self> {
        let lock = ModeLock::open(data_dir)?;
        let deadline = Instant::now() + wait;
        loop {
            match lock.file.try_lock_shared() {
                Ok(()) => break,
                Err(TryLockError::WouldBlock) => {
                    let now = Instant::now();
                    if now >= deadline {
                        return Err(busy());
                    }
                    std::thread::sleep(POLL.min(deadline - now));
                }
                Err(TryLockError::Error(e)) => return Err(Error::io_at(&lock.path, e)),
            }
        }
        let mode = read_mode(lock.data_dir())?;
        let profile_claims_error = if mode == Mode::Normal {
            claim_profile(lock.data_dir(), claims, wait)?
        } else {
            strict_profile(lock.data_dir())?;
            None
        };
        Ok(Self {
            lock,
            mode,
            profile_claims_error,
        })
    }

    pub fn mode(&self) -> Mode {
        self.mode
    }

    /// Registry failure observed while using the profile's existing local binding.
    pub fn profile_claims_error(&self) -> Option<&'static str> {
        self.profile_claims_error
    }

    pub fn data_dir(&self) -> &Path {
        self.lock.data_dir()
    }

    pub fn require_normal(&self) -> Result<()> {
        match self.mode {
            Mode::Normal => Ok(()),
            Mode::Maintenance => Err(Error::Service {
                code: ERROR_CODE,
                message: "BroScribe is in maintenance mode; close all clients, disable maintenance offline, then explicitly restart normal operation".into(),
            }),
        }
    }
}

/// Exclusive offline mode-control lock. The caller must also prove the legacy
/// endpoint absent and inspect updater/install holds read-only while this is
/// held, BEFORE calling `set`. This module cannot observe platform services.
#[derive(Debug)]
pub struct ModeChange {
    lock: ModeLock,
}

impl ModeChange {
    pub fn acquire(data_dir: &Path) -> Result<Self> {
        let lock = ModeLock::open(data_dir)?;
        match lock.file.try_lock() {
            Ok(()) => Ok(Self { lock }),
            Err(TryLockError::WouldBlock) => Err(busy()),
            Err(TryLockError::Error(e)) => Err(Error::io_at(&lock.path, e)),
        }
    }

    pub fn data_dir(&self) -> &Path {
        self.lock.data_dir()
    }

    /// Changes only the persisted request, never starts/stops any actor.
    /// A post-change sync error is ambiguous: inspect status, never roll back.
    pub fn set(&self, requested: Mode) -> Result<()> {
        let data_dir = self.data_dir();
        let current = read_mode(data_dir)?;
        let path = data_dir.join(REQUEST_FILE);
        let result = if current == requested {
            // Also completes a retry after a previous post-change sync error.
            fsutil::sync_dir(data_dir)
        } else {
            match requested {
                Mode::Maintenance => fsutil::write_atomic_with_mode(&path, b"", Some(0o600)),
                Mode::Normal => match fs::remove_file(&path) {
                    Ok(()) => fsutil::sync_dir(data_dir),
                    Err(e) if e.kind() == ErrorKind::NotFound => fsutil::sync_dir(data_dir),
                    Err(e) => Err(Error::io_at(&path, e)),
                },
            }
        };
        result.map_err(|error| Error::Service {
            code: error.code(),
            message: format!(
                "{error}; the maintenance request may already have changed; inspect maintenance status before proceeding"
            ),
        })
    }
}

fn read_mode(data_dir: &Path) -> Result<Mode> {
    Ok(if regular_or_missing(&data_dir.join(REQUEST_FILE))? {
        Mode::Maintenance
    } else {
        Mode::Normal
    })
}

fn regular_or_missing(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => Ok(true),
        Ok(_) => Err(not_regular(path)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(Error::io_at(path, e)),
    }
}

fn not_regular(path: &Path) -> Error {
    Error::InvalidInput(format!(
        "maintenance control path must be a regular file, not a symlink or other file type: {}",
        path.display()
    ))
}

fn busy() -> Error {
    Error::Service {
        code: BUSY_CODE,
        message: "maintenance mode is locked; close all BroScribe clients (including idle MCP servers) and stop the agent and workers before changing it".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dropped_lease_is_released_while_a_copy_of_its_descriptor_is_open() {
        let profile = tempfile::tempdir().unwrap();
        let lease = ModeLease::acquire(profile.path(), Duration::ZERO).unwrap();
        // What a child forked by another thread holds until its exec.
        let copy = lease.lock.file.try_clone().unwrap();
        drop(lease);
        assert!(
            ModeChange::acquire(profile.path()).is_ok(),
            "a forked copy must not keep a dropped lease locked"
        );
        drop(copy);
    }
}

#[cfg(test)]
mod profile_tests {
    use super::*;

    struct Idle;

    impl crate::process::ProcessProbe for Idle {
        fn is_alive(&self, _: u32) -> bool {
            false
        }

        fn current_pid(&self) -> u32 {
            1
        }
    }

    fn legacy(path: &Path) {
        fs::create_dir_all(path).unwrap();
        fs::write(
            path.join(PROFILE_MARKER),
            br#"{"schema":1,"id":"0123456789abcdef0123456789abcdef"}"#,
        )
        .unwrap();
    }

    #[test]
    fn r43_copy_keeps_its_identity_after_original_disappears() {
        let temp = tempfile::tempdir().unwrap();
        let original = temp.path().join("original");
        let copy = temp.path().join("copy");
        let claims = temp.path().join("claims");
        legacy(&original);
        legacy(&copy);
        for path in [&original, &copy] {
            drop(ModeLease::acquire_with_claims(path, Duration::ZERO, Some(&claims)).unwrap());
        }
        let id = profile_id(&copy).unwrap();
        assert_ne!(id, profile_id(&original).unwrap());
        let journals = crate::lifecycle::journal_root(&copy);
        assert_ne!(journals, copy.join("journal"));
        fs::remove_dir_all(original).unwrap();

        let _lease = ModeLease::acquire_with_claims(&copy, Duration::ZERO, Some(&claims)).unwrap();
        assert_eq!(profile_id(&copy).unwrap(), id);
        assert_eq!(crate::lifecycle::journal_root(&copy), journals);
    }

    #[test]
    fn r43_unavailable_claims_registry_keeps_bound_copy_storage() {
        let temp = tempfile::tempdir().unwrap();
        let original = temp.path().join("original");
        let copy = temp.path().join("copy");
        let claims = temp.path().join("claims");
        legacy(&original);
        legacy(&copy);
        for path in [&original, &copy] {
            drop(ModeLease::acquire_with_claims(path, Duration::ZERO, Some(&claims)).unwrap());
        }
        let id = profile_id(&copy).unwrap();
        let cache_base = temp.path().join("cache");
        let cache = profile_storage(&copy, &cache_base);
        assert_ne!(cache, cache_base);
        let binding = fs::read(copy.join(PROFILE_LOCATION)).unwrap();

        let blocked = temp.path().join("blocked-claims");
        fs::write(&blocked, b"not a directory").unwrap();
        let lease = ModeLease::acquire_with_claims(&copy, Duration::ZERO, Some(&blocked)).unwrap();
        assert_eq!(profile_id(&copy).unwrap(), id);
        assert_eq!(profile_storage(&copy, &cache_base), cache);
        assert_eq!(fs::read(copy.join(PROFILE_LOCATION)).unwrap(), binding);
        let lib = crate::Library::open(temp.path().join("library"))
            .unwrap()
            .with_mode_lease(std::sync::Arc::new(lease))
            .unwrap();
        assert!(lib.profile_location_confirmed());
        let activity = crate::activity::snapshot(&lib, &Idle, crate::schema::now()).unwrap();
        assert!(
            activity
                .items
                .iter()
                .any(|row| row.label == CLAIMS_READ_WARNING)
        );
    }

    #[test]
    fn r41_moved_profile_keeps_identity_and_journal_namespace() {
        let temp = tempfile::tempdir().unwrap();
        let original = temp.path().join("original");
        let moved = temp.path().join("moved");
        drop(ModeLease::acquire(&original, Duration::ZERO).unwrap());
        let id = profile_id(&original).unwrap();
        fs::rename(&original, &moved).unwrap();
        let _lease = ModeLease::acquire(&moved, Duration::ZERO).unwrap();
        assert_eq!(profile_id(&moved).unwrap(), id);
        let current = moved.canonicalize().unwrap();
        let previous = fsutil::stable_path(&original);
        let (_, binding) = profile_binding(&current).unwrap();
        assert_eq!(
            binding
                .unwrap()
                .previous_locations(&current)
                .next()
                .unwrap()
                .as_os_str(),
            previous.as_os_str(),
        );
        assert_eq!(
            crate::lifecycle::journal_root(&moved),
            moved.join("journal")
        );
    }

    #[test]
    fn profile_move_preserves_long_location_history_and_rejects_an_oversize_write() {
        let temp = tempfile::tempdir().unwrap();
        let current = temp.path().canonicalize().unwrap();
        let claims = current.join("claims");
        legacy(&current);
        let id = profile_id(&current).unwrap().unwrap();
        let sidecar = current.join(PROFILE_LOCATION);
        let mut history = ProfileLocation {
            id: id.clone(),
            path: current.join("former"),
            copied_at: None,
            previous_paths: (0..400)
                .map(|i| current.join(format!("old-{i}-{}", "x".repeat(90))))
                .collect(),
        };
        write_control(&sidecar, &history).unwrap();
        let _lease =
            ModeLease::acquire_with_claims(&current, Duration::ZERO, Some(&claims)).unwrap();
        history.previous_paths.push(history.path.clone());
        history.path.clone_from(&current);
        assert_eq!(
            profile_binding(&current).unwrap().1.as_ref(),
            Some(&history)
        );
        assert_eq!(
            fs::read(claims.join(id)).unwrap(),
            fs::read(&sidecar).unwrap()
        );

        let original = fs::read(&sidecar).unwrap();
        history
            .previous_paths
            .push(current.join("x".repeat(MAX_LOCATION_BYTES)));
        assert!(write_control(&sidecar, &history).is_err());
        assert_eq!(fs::read(sidecar).unwrap(), original);
    }

    #[test]
    fn r41_legacy_duplicate_uses_a_fresh_identity() {
        let temp = tempfile::tempdir().unwrap();
        let original = temp.path().join("original");
        let copied = temp.path().join("restores/copy");
        let claims = temp.path().join("claims");
        legacy(&original);
        legacy(&copied);
        let _original =
            ModeLease::acquire_with_claims(&original, Duration::ZERO, Some(&claims)).unwrap();
        let _copied =
            ModeLease::acquire_with_claims(&copied, Duration::ZERO, Some(&claims)).unwrap();
        assert_ne!(profile_id(&original).unwrap(), profile_id(&copied).unwrap());
        let lib = crate::Library::open(temp.path().join("library"))
            .unwrap()
            .with_cleanup_profile(&copied);
        let activity = crate::activity::snapshot(&lib, &Idle, crate::schema::now()).unwrap();
        assert_eq!(activity.items.len(), 1);
        assert_eq!(activity.items[0].label, "Opened a copy of this profile");
    }

    #[test]
    fn r41_legacy_client_does_not_block_upgraded_admission() {
        let temp = tempfile::tempdir().unwrap();
        let original = temp.path().join("original");
        legacy(&original);
        let old = ModeLock::open(&original).unwrap();
        old.file.try_lock_shared().unwrap();
        assert!(ModeLease::acquire(&original, Duration::ZERO).is_ok());
    }

    #[test]
    fn r41_unknown_legacy_location_leaves_recording_work_unconfirmed() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path();
        legacy(path);
        fs::write(path.join(PROFILE_LOCATION), "0".repeat(64)).unwrap();
        let id = profile_id(path).unwrap();
        let _lease = ModeLease::acquire(path, Duration::ZERO).unwrap();
        assert_eq!(profile_id(path).unwrap(), id);
        assert_eq!(
            profile_binding(&path.canonicalize().unwrap()).unwrap(),
            (false, None)
        );
    }

    #[cfg(unix)]
    #[test]
    fn r41_marker_io_error_does_not_redirect_storage() {
        use std::os::unix::fs::PermissionsExt as _;

        let temp = tempfile::tempdir().unwrap();
        legacy(temp.path());
        let marker = temp.path().join(PROFILE_MARKER);
        fs::set_permissions(&marker, fs::Permissions::from_mode(0o000)).unwrap();
        if File::open(marker).is_ok() {
            return; // Root can read the marker despite its permissions.
        }
        assert_eq!(
            crate::lifecycle::journal_root(temp.path()),
            temp.path().join("journal")
        );
        assert!(ModeLease::acquire(temp.path(), Duration::ZERO).is_err());
    }

    #[test]
    fn admission_creates_one_private_profile_marker() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("profile");
        assert_eq!(profile_id(&path).unwrap(), None);
        let a = ModeLease::acquire(&path, Duration::ZERO).unwrap();
        let id = profile_id(&path).unwrap().unwrap();
        let marker: serde_json::Value =
            serde_json::from_slice(&fs::read(path.join(PROFILE_MARKER)).unwrap()).unwrap();
        assert_eq!(marker, serde_json::json!({ "schema": 1, "id": id }));
        let b = ModeLease::acquire(&path, Duration::ZERO).unwrap();
        assert_eq!(profile_id(a.data_dir()).unwrap(), Some(id.clone()));
        assert_eq!(profile_id(b.data_dir()).unwrap(), Some(id));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = fs::metadata(path.join(PROFILE_MARKER))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }
}
