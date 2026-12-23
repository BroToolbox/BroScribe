//! Installed models: `<data_dir>/models/<id>/`, marked installed by a
//! `.verified` file written after every downloaded file's SHA-256 matched.
//! The marker lists every installed file with its size and SHA-256, so
//! `doctor` can check an install without the (deleted) archives.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, TryLockError};
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};

use broscribe_core::{Error, Result};
use broscribe_platform::profile_cleanup::{ModelCleanup, clean_model};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::registry::{ModelEntry, Registry, validate_model_id};

pub const MODELS_DIR: &str = broscribe_core::paths::MODELS_DIR;
pub const VERIFIED_MARKER: &str = ".verified";
/// Download and extraction staging folder inside a model folder.
pub const PARTIAL_DIR: &str = ".partial";
const REPLACEMENTS_DIR: &str = ".model-replacements";

/// Contents of the `.verified` marker.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifiedMarker {
    pub id: String,
    /// The pinned downloads this install came from.
    pub sources: Vec<SourceHash>,
    /// Every installed file, relative to the model folder (`/`-separated).
    pub files: Vec<InstalledFile>,
    /// The entry's text parameters, for a reader without the registry (which
    /// file does what in the Linux OCR model).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub params: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceHash {
    pub file: String,
    pub sha256: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledFile {
    pub path: String,
    pub bytes: u64,
    pub sha256: String,
}

impl VerifiedMarker {
    /// Whether this install came from exactly the entry's pinned downloads.
    pub fn matches(&self, entry: &ModelEntry) -> bool {
        self.id == entry.id
            && self.sources.len() == entry.files.len()
            && entry.files.iter().all(|f| {
                self.sources
                    .iter()
                    .any(|s| s.file == f.file_name() && s.sha256.eq_ignore_ascii_case(&f.sha256))
            })
    }

    pub(crate) fn check_inventory(&self, entry: &ModelEntry) -> Result<()> {
        let mut paths = BTreeSet::new();
        let invalid = |reason: &str| Error::InvalidInput(format!("model {}: {reason}", entry.id));
        if self.files.is_empty()
            || self.files.iter().any(|file| {
                !safe_model_path(&file.path) || !paths.insert(file.path.to_ascii_lowercase())
            })
        {
            return Err(invalid(
                "file inventory is empty or contains an unsafe or duplicate path",
            ));
        }
        for pin in entry.files.iter().filter(|pin| !pin.archive) {
            if !self.files.iter().any(|file| {
                file.path == pin.file_name()
                    && file.bytes == pin.bytes
                    && file.sha256.eq_ignore_ascii_case(&pin.sha256)
            }) {
                return Err(invalid(&format!(
                    "file inventory does not match the pin for {}",
                    pin.file_name()
                )));
            }
        }
        if entry.files.iter().any(|pin| pin.archive) {
            crate::sherpa::check_archive_files(entry, |name| {
                let path = entry
                    .content_root()
                    .map_or_else(|| name.to_owned(), |root| format!("{root}/{name}"));
                self.files.iter().any(|file| file.path == path)
            })?;
        }
        Ok(())
    }
}

pub(crate) fn safe_model_path(path: &str) -> bool {
    !path
        .split('/')
        .any(|part| part.is_empty() || part.ends_with(['.', ' ']) || part.contains(['\\', ':']))
}

/// An installed or staged model cache folder no longer listed in [`Registry`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrphanedModel {
    pub id: String,
    pub disk_bytes: Option<u64>,
}

/// Result of [`ModelStore::doctor`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Health {
    Installed,
    Missing,
    Corrupt { reason: String },
}

#[derive(Clone, Debug)]
pub struct ModelStore {
    root: PathBuf,
}

impl ModelStore {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            root: data_dir.join(MODELS_DIR),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// `<root>/<id>` or the prior directory during interrupted publication.
    /// Model IDs must be plain names (see [`validate_model_id`]).
    pub fn model_dir(&self, id: &str) -> Result<PathBuf> {
        validate_model_id(id)?;
        let dir = self.root.join(id);
        if fs::symlink_metadata(&dir).is_err_and(|e| e.kind() == ErrorKind::NotFound) {
            let previous = self.previous_dir(id);
            if require_directory(previous.parent().unwrap())? && require_directory(&previous)? {
                return Ok(previous);
            }
        }
        Ok(dir)
    }

    pub(crate) fn previous_dir(&self, id: &str) -> PathBuf {
        self.root.with_file_name(REPLACEMENTS_DIR).join(id)
    }

    /// With the write lock held, restore the former install after an incomplete
    /// publication, or clean it after the new directory was published.
    pub(crate) fn recover_replacement(&self, dir: &Path, id: &str) -> Result<bool> {
        let previous = self.previous_dir(id);
        let parent = previous.parent().unwrap();
        if !require_directory(parent)? || !require_directory(&previous)? {
            return Ok(false);
        }
        require_directory(&self.root)?;
        if !require_directory(dir)? {
            fs::rename(&previous, dir).map_err(|e| Error::io_at(&previous, e))?;
            broscribe_core::fsutil::sync_dir(&self.root)?;
            broscribe_core::fsutil::sync_dir(parent)?;
            return Ok(true);
        }
        let (_, report) = clean_model(&previous, ModelCleanup::Remove)?;
        match fs::remove_dir(&previous) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(report.changed),
            Err(e) => Err(Error::io_at(&previous, e)),
        }
    }

    /// `<root>/<id>.lock`, the per-model lock held by `models pull`.
    pub fn lock_path(&self, id: &str) -> Result<PathBuf> {
        validate_model_id(id)?;
        Ok(self.root.join(format!("{id}.lock")))
    }

    pub(crate) fn open_lock(&self, id: &str) -> Result<File> {
        let path = self.lock_path(id)?;
        fs::create_dir_all(&self.root).map_err(|e| Error::io_at(&self.root, e))?;
        broscribe_platform::open_regular_nofollow(
            File::options()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false),
            &path,
        )
        .map_err(|e| Error::io_at(&path, e))
    }

    /// Refuses an install in progress. A missing cache needs no lock and
    /// must stay untouched even if a download starts after this probe.
    pub fn lock_for_removal(&self, entry: &ModelEntry) -> Result<Option<ModelLock>> {
        self.lock_for_id_removal(&entry.id)
    }

    /// Registry-free lock probe for deleting a model cache directory by ID
    /// (including orphaned folders left behind after a model was pruned).
    pub fn lock_for_id_removal(&self, id: &str) -> Result<Option<ModelLock>> {
        self.mutable_model_dir(id)?;
        let previous = self.previous_dir(id);
        let has_previous = previous
            .parent()
            .is_some_and(|parent| require_directory(parent).unwrap_or(false))
            && require_directory(&previous)?;
        if !self.has_id_files(id) && !has_previous {
            return Ok(None);
        }
        let path = self.lock_path(id)?;
        let file = self.open_lock(id)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(ModelLock(file))),
            Err(TryLockError::WouldBlock) => Err(Error::Service {
                code: "model_busy",
                message: format!(
                    "Model {id} is being downloaded or removed. Try again when it finishes."
                ),
            }),
            Err(TryLockError::Error(e)) => Err(Error::io_at(&path, e)),
        }
    }

    /// Whether this cache contains known downloadable model files (never true
    /// for built-in models that store no files on disk).
    pub fn has_model_files(&self, entry: &ModelEntry) -> bool {
        !entry.is_built_in() && self.has_id_files(&entry.id)
    }

    /// Whether `<root>/<id>` contains recognised downloadable model files or
    /// staging records (ignores unrelated directories or user files).
    pub fn has_id_files(&self, id: &str) -> bool {
        self.clean_id(id, false)
            .is_ok_and(|(has_files, _)| has_files)
    }

    /// Whether `id` names a recognised BroScribe model folder on disk that is not
    /// currently listed in `registry`.
    pub fn is_recognised_orphan(&self, registry: &Registry, id: &str) -> bool {
        if validate_model_id(id).is_err() || registry.get(id).is_some() {
            return false;
        }
        let in_root = require_directory(&self.root).unwrap_or(false)
            && broscribe_platform::profile_cleanup::has_recognised_model_record(
                &self.root.join(id),
            );
        let previous = self.previous_dir(id);
        let in_replacements = previous
            .parent()
            .is_some_and(|parent| require_directory(parent).unwrap_or(false))
            && broscribe_platform::profile_cleanup::has_recognised_model_record(&previous);
        in_root || in_replacements
    }

    /// Actual on-disk size in bytes of `entry`'s cache directory (`0` when missing
    /// or built in).
    pub fn disk_bytes(&self, entry: &ModelEntry) -> Result<u64> {
        if entry.is_built_in() {
            return Ok(0);
        }
        let dir = self.model_dir(&entry.id)?;
        if !require_directory(&self.root)? || !require_directory(&dir)? {
            return Ok(0);
        }
        match broscribe_core::fsutil::directory_bytes(&dir) {
            Ok(bytes) => Ok(bytes),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(0),
            Err(e) => Err(Error::io_at(&dir, e)),
        }
    }

    /// Recognised cached model directories whose ID is no longer in `registry`
    /// (covering both `models/` and interrupted `.model-replacements/` caches).
    pub fn orphaned_models(&self, registry: &Registry) -> Result<Vec<OrphanedModel>> {
        let mut ids = BTreeSet::new();
        let replacements = self.root.with_file_name(REPLACEMENTS_DIR);
        for parent in [&self.root, &replacements] {
            if !require_directory(parent)? {
                continue;
            }
            let entries = match fs::read_dir(parent) {
                Ok(entries) => entries,
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                Err(e) => return Err(Error::io_at(parent, e)),
            };
            for dir_entry in entries {
                let dir_entry = match dir_entry {
                    Ok(entry) => entry,
                    Err(e) if e.kind() == ErrorKind::NotFound => continue,
                    Err(e) => return Err(Error::io_at(parent, e)),
                };
                let path = dir_entry.path();
                match fs::symlink_metadata(&path) {
                    Ok(meta)
                        if meta.is_dir()
                            && !broscribe_platform::release_layout::is_reparse(&meta) => {}
                    Ok(_) => continue,
                    Err(e) if e.kind() == ErrorKind::NotFound => continue,
                    Err(_) => continue,
                }
                let Some(id) = dir_entry.file_name().to_str().map(str::to_owned) else {
                    continue;
                };
                if validate_model_id(&id).is_ok()
                    && registry.get(&id).is_none()
                    && broscribe_platform::profile_cleanup::has_recognised_model_record(&path)
                {
                    ids.insert(id);
                }
            }
        }
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            let mut bytes = Some(0_u64);
            let mut found_any = false;
            for dir in [self.root.join(&id), self.previous_dir(&id)] {
                match fs::symlink_metadata(&dir) {
                    Ok(meta)
                        if meta.is_dir()
                            && !broscribe_platform::release_layout::is_reparse(&meta)
                            && broscribe_platform::profile_cleanup::has_recognised_model_record(
                                &dir,
                            ) =>
                    {
                        found_any = true;
                        match broscribe_core::fsutil::directory_bytes(&dir) {
                            Ok(n) => {
                                if let Some(total) = &mut bytes {
                                    *total = total.saturating_add(n);
                                }
                            }
                            Err(e) if e.kind() == ErrorKind::NotFound => {}
                            Err(_) => bytes = None,
                        }
                    }
                    Ok(_) => {}
                    Err(e) if e.kind() == ErrorKind::NotFound => {}
                    Err(_) => bytes = None,
                }
            }
            if found_any {
                out.push(OrphanedModel {
                    id,
                    disk_bytes: bytes,
                });
            }
        }
        Ok(out)
    }

    /// Removes model files only when the install marker or the download's
    /// staging record lists them, along with those records and recognised
    /// Finder and Explorer metadata.
    /// The caller holds the model and config locks.
    pub fn remove_model_files(&self, entry: &ModelEntry) -> Result<bool> {
        self.remove_id_files(&entry.id)
    }

    /// Registry-free counterpart of [`Self::remove_model_files`] for orphaned caches.
    pub fn remove_id_files(&self, id: &str) -> Result<bool> {
        let dir = self.mutable_model_dir(id)?;
        let recovered = self.recover_replacement(&dir, id)?;
        self.clean_id(id, true)
            .map(|(_, report)| report.changed || recovered)
    }

    /// Orphan-safe removal under the model lock: removes recognised BroScribe
    /// caches only from directories carrying a valid `.verified` or `.partial`
    /// record matching `id`, leaving unrelated directories and bogus markers untouched.
    pub fn remove_orphan_files(&self, id: &str) -> Result<bool> {
        let dir = self.mutable_model_dir(id)?;
        let previous = self.previous_dir(id);
        let mut removed = false;
        for (candidate, remove_empty) in [(&previous, true), (&dir, false)] {
            if !candidate
                .parent()
                .is_some_and(|parent| require_directory(parent).unwrap_or(false))
            {
                continue;
            }
            if !require_directory(candidate)?
                || !broscribe_platform::profile_cleanup::has_recognised_model_record(candidate)
            {
                continue;
            }
            let (_, report) = clean_model(candidate, ModelCleanup::Remove)?;
            removed |= report.changed;
            if remove_empty {
                match fs::remove_dir(candidate) {
                    Ok(()) => removed = true,
                    Err(e)
                        if matches!(
                            e.kind(),
                            ErrorKind::NotFound | ErrorKind::DirectoryNotEmpty
                        ) => {}
                    Err(e) => return Err(Error::io_at(candidate, e)),
                }
            }
        }
        Ok(removed)
    }

    pub(crate) fn mutable_model_dir(&self, id: &str) -> Result<PathBuf> {
        if std::env::consts::OS == "windows" && id.ends_with('.') {
            return Err(Error::InvalidInput(
                "Cannot change cached files for a model ID ending in a period on Windows.".into(),
            ));
        }
        validate_model_id(id)?;
        Ok(self.root.join(id))
    }

    fn clean_id(
        &self,
        id: &str,
        apply: bool,
    ) -> Result<(bool, broscribe_platform::profile_cleanup::Cleanup)> {
        let dir = self.model_dir(id)?;
        if !require_directory(&self.root)? || !require_directory(&dir)? {
            return Ok((false, Default::default()));
        }
        clean_model(
            &dir,
            if apply {
                ModelCleanup::Remove
            } else {
                ModelCleanup::Inspect
            },
        )
    }

    /// The folder holding the model's files (the archive root when the model
    /// ships as an archive).
    pub fn content_dir(&self, entry: &ModelEntry) -> Result<PathBuf> {
        let dir = self.model_dir(&entry.id)?;
        Ok(match entry.content_root() {
            Some(root) => dir.join(root),
            None => dir,
        })
    }

    /// Whether `entry` is ready for use (built-in or carrying a `.verified`
    /// marker on disk).
    pub fn is_entry_installed(&self, entry: &ModelEntry) -> bool {
        entry.is_built_in() || self.is_installed(&entry.id)
    }

    /// Whether the model has a `.verified` marker; an invalid ID is never
    /// installed.
    pub fn is_installed(&self, id: &str) -> bool {
        self.model_dir(id)
            .is_ok_and(|dir| dir.join(VERIFIED_MARKER).is_file())
    }

    /// Records that the model's files were downloaded and verified.
    pub fn mark_verified(&self, marker: &VerifiedMarker) -> Result<()> {
        let dir = self.mutable_model_dir(&marker.id)?;
        std::fs::create_dir_all(&dir).map_err(|e| Error::io_at(&dir, e))?;
        broscribe_core::fsutil::write_json_atomic(&dir.join(VERIFIED_MARKER), marker)
    }

    /// The marker, or `None` when the model is not installed.
    pub fn read_marker(&self, id: &str) -> Result<Option<VerifiedMarker>> {
        read_marker(&self.model_dir(id)?)
    }

    /// Checks an install: the marker must match the entry's pinned downloads
    /// and every listed file must exist with its recorded size; with `rehash`
    /// every file's SHA-256 is recomputed too.
    pub fn doctor(&self, entry: &ModelEntry, rehash: bool) -> Result<Health> {
        if entry.is_built_in() {
            return Ok(Health::Installed);
        }
        let dir = self.model_dir(&entry.id)?;
        let marker = match read_marker(&dir) {
            Ok(Some(m)) => m,
            Ok(None) => return Ok(Health::Missing),
            Err(e) => {
                return Ok(Health::Corrupt {
                    reason: format!("unreadable {VERIFIED_MARKER} marker: {e}"),
                });
            }
        };
        if !marker.matches(entry) {
            return Ok(Health::Corrupt {
                reason: "installed files do not match the registry's pinned downloads".into(),
            });
        }
        if let Err(error) = marker.check_inventory(entry) {
            return Ok(Health::Corrupt {
                reason: error.to_string(),
            });
        }
        for f in &marker.files {
            let path = dir.join(&f.path);
            let meta = match std::fs::metadata(&path) {
                Ok(m) if m.is_file() => m,
                Ok(_) | Err(_) => {
                    return Ok(Health::Corrupt {
                        reason: format!("{} is missing", f.path),
                    });
                }
            };
            if meta.len() != f.bytes {
                return Ok(Health::Corrupt {
                    reason: format!("{} has {} bytes, expected {}", f.path, meta.len(), f.bytes),
                });
            }
            if rehash {
                let file = std::fs::File::open(&path).map_err(|e| Error::io_at(&path, e))?;
                let (_, sha) = hash_reader(file, |_| {}).map_err(|e| Error::io_at(&path, e))?;
                if !sha.eq_ignore_ascii_case(&f.sha256) {
                    return Ok(Health::Corrupt {
                        reason: format!("{} does not match its recorded SHA-256", f.path),
                    });
                }
            }
        }
        Ok(Health::Installed)
    }
}

fn read_marker(dir: &Path) -> Result<Option<VerifiedMarker>> {
    let path = dir.join(VERIFIED_MARKER);
    if !path.is_file() {
        return Ok(None);
    }
    broscribe_core::fsutil::read_json(&path).map(Some)
}

fn require_directory(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata)
            if metadata.is_dir() && !broscribe_platform::release_layout::is_reparse(&metadata) =>
        {
            Ok(true)
        }
        Ok(_) => Err(Error::InvalidInput(format!(
            "model cache path is not a directory: {}",
            path.display()
        ))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(Error::io_at(path, error)),
    }
}

/// The per-model lock shared with downloads. Unlock explicitly because a
/// forked child can keep the open file description alive until its exec.
pub struct ModelLock(pub(crate) File);

impl Drop for ModelLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// Reads `r` to the end, returning its length and lowercase hex SHA-256;
/// `on_bytes` sees every chunk's length.
pub(crate) fn hash_reader(
    r: impl Read,
    on_bytes: impl FnMut(u64),
) -> std::io::Result<(u64, String)> {
    copy_hashing(r, &mut std::io::sink(), on_bytes)
}

/// Copies `r` into `w`, returning the byte count and lowercase hex SHA-256.
pub(crate) fn copy_hashing(
    mut r: impl Read,
    w: &mut impl std::io::Write,
    mut on_bytes: impl FnMut(u64),
) -> std::io::Result<(u64, String)> {
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    let mut total = 0u64;
    loop {
        let n = match r.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        hasher.update(&buf[..n]);
        w.write_all(&buf[..n])?;
        total += n as u64;
        on_bytes(n as u64);
    }
    w.flush()?;
    Ok((total, broscribe_core::schema::hex(&hasher.finalize())))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn marker(id: &str) -> VerifiedMarker {
        VerifiedMarker {
            params: Default::default(),
            id: id.into(),
            sources: Vec::new(),
            files: Vec::new(),
        }
    }

    #[test]
    fn installed_only_after_marker() {
        let dir = tempfile::tempdir().unwrap();
        let s = ModelStore::new(dir.path());
        assert!(!s.is_installed("silero-vad"));
        assert_eq!(
            s.model_dir("silero-vad").unwrap(),
            dir.path().join("models/silero-vad")
        );
        assert_eq!(s.read_marker("silero-vad").unwrap(), None);
        s.mark_verified(&marker("silero-vad")).unwrap();
        assert!(s.is_installed("silero-vad"));
        assert_eq!(
            s.read_marker("silero-vad").unwrap(),
            Some(marker("silero-vad"))
        );
    }

    #[test]
    fn hashes_match_sha256() {
        let (n, sha) = hash_reader(&b"abc"[..], |_| {}).unwrap();
        assert_eq!(n, 3);
        assert_eq!(
            sha,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn content_dir_follows_archive_root() {
        let r = crate::Registry::builtin().unwrap();
        let s = ModelStore::new(Path::new("/data"));
        assert_eq!(
            s.content_dir(r.get("silero-vad").unwrap()).unwrap(),
            Path::new("/data/models/silero-vad")
        );
        assert_eq!(
            s.content_dir(r.get("pyannote-segmentation-3.0").unwrap())
                .unwrap(),
            Path::new(
                "/data/models/pyannote-segmentation-3.0/sherpa-onnx-pyannote-segmentation-3-0"
            )
        );
    }

    #[test]
    fn ids_that_could_leave_the_store_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let s = ModelStore::new(dir.path());
        for id in ["", "..", ".", "a/b", "/etc", "../x"] {
            assert_eq!(
                s.model_dir(id).unwrap_err().code(),
                "invalid_input",
                "{id:?}"
            );
            assert_eq!(
                s.lock_path(id).unwrap_err().code(),
                "invalid_input",
                "{id:?}"
            );
            assert_eq!(s.read_marker(id).unwrap_err().code(), "invalid_input");
            assert_eq!(
                s.mark_verified(&marker(id)).unwrap_err().code(),
                "invalid_input"
            );
            assert!(!s.is_installed(id));
        }
        assert!(std::fs::read_dir(dir.path()).unwrap().next().is_none());
    }

    #[test]
    fn orphan_recognition_rejects_malformed_and_mismatched_markers_and_finds_replacements() {
        let dir = tempfile::tempdir().unwrap();
        let store = ModelStore::new(dir.path());
        let reg = Registry::builtin().unwrap();

        // 1. Malformed `.verified` in an unrelated folder must NOT be recognised.
        let malformed = store.root().join("malformed-dir");
        std::fs::create_dir_all(&malformed).unwrap();
        std::fs::write(malformed.join(VERIFIED_MARKER), b"{ not json").unwrap();
        assert!(!store.is_recognised_orphan(&reg, "malformed-dir"));

        // 2. Valid JSON `.verified` whose `id` does not match folder name must NOT be recognised.
        let mismatched = store.root().join("wrong-folder");
        std::fs::create_dir_all(&mismatched).unwrap();
        std::fs::write(mismatched.join("keep.bin"), b"data").unwrap();
        let wrong_marker = VerifiedMarker {
            params: Default::default(),
            id: "other-id".into(),
            sources: Vec::new(),
            files: vec![InstalledFile {
                path: "keep.bin".into(),
                bytes: 4,
                sha256: String::new(),
            }],
        };
        broscribe_core::fsutil::write_json_atomic(&mismatched.join(VERIFIED_MARKER), &wrong_marker)
            .unwrap();
        assert!(!store.is_recognised_orphan(&reg, "wrong-folder"));

        // 3. `.partial/.partial.json` staging record matching the folder ID IS recognised.
        let staged = store.root().join("staged-orphan");
        let partial = staged.join(PARTIAL_DIR);
        std::fs::create_dir_all(&partial).unwrap();
        std::fs::write(partial.join("chunk.part"), b"12345").unwrap();
        broscribe_platform::profile_cleanup::ModelPartialEntries {
            id: "staged-orphan".into(),
            files: vec!["chunk.part".into()],
            dirs: Vec::new(),
            sources: Vec::new(),
            moved: Vec::new(),
        }
        .save(&partial)
        .unwrap();
        assert!(store.is_recognised_orphan(&reg, "staged-orphan"));

        // 4. Orphan only inside `.model-replacements/<id>` is discovered and deleted cleanly.
        let replacement = store.previous_dir("whisper-base");
        std::fs::create_dir_all(&replacement).unwrap();
        std::fs::write(replacement.join("ggml-base-q5_1.bin"), b"weights").unwrap();
        std::fs::write(replacement.join("user-note.txt"), b"keep").unwrap();
        let rep_marker = VerifiedMarker {
            params: Default::default(),
            id: "whisper-base".into(),
            sources: Vec::new(),
            files: vec![InstalledFile {
                path: "ggml-base-q5_1.bin".into(),
                bytes: 7,
                sha256: String::new(),
            }],
        };
        broscribe_core::fsutil::write_json_atomic(&replacement.join(VERIFIED_MARKER), &rep_marker)
            .unwrap();
        assert!(store.is_recognised_orphan(&reg, "whisper-base"));

        let list = store.orphaned_models(&reg).unwrap();
        let ids: Vec<&str> = list.iter().map(|o| o.id.as_str()).collect();
        assert_eq!(ids, ["staged-orphan", "whisper-base"]);
        assert!(
            list.iter()
                .all(|o| o.disk_bytes.is_some_and(|bytes| bytes > 0))
        );

        let _lock = store.lock_for_id_removal("whisper-base").unwrap();
        assert!(store.remove_orphan_files("whisper-base").unwrap());
        assert!(!replacement.join("ggml-base-q5_1.bin").exists());
        assert!(!replacement.join(VERIFIED_MARKER).exists());
        assert!(!store.is_recognised_orphan(&reg, "whisper-base"));
        assert_eq!(
            std::fs::read(replacement.join("user-note.txt")).unwrap(),
            b"keep"
        );
        // Valid orphan in `.model-replacements/<id>` must not disturb an
        // unrelated `models/<id>` with a bogus `.verified` file.
        let bogus_rep = store.previous_dir("bogus-combo");
        std::fs::create_dir_all(&bogus_rep).unwrap();
        std::fs::write(bogus_rep.join("w.bin"), b"rep").unwrap();
        broscribe_core::fsutil::write_json_atomic(
            &bogus_rep.join(VERIFIED_MARKER),
            &VerifiedMarker {
                params: Default::default(),
                id: "bogus-combo".into(),
                sources: Vec::new(),
                files: vec![InstalledFile {
                    path: "w.bin".into(),
                    bytes: 3,
                    sha256: String::new(),
                }],
            },
        )
        .unwrap();
        let bogus_live = store.root().join("bogus-combo");
        std::fs::create_dir_all(&bogus_live).unwrap();
        std::fs::write(bogus_live.join(VERIFIED_MARKER), b"{ bogus").unwrap();
        let _combo_lock = store.lock_for_id_removal("bogus-combo").unwrap();
        assert!(store.remove_orphan_files("bogus-combo").unwrap());
        assert!(!bogus_rep.exists());
        assert_eq!(
            std::fs::read(bogus_live.join(VERIFIED_MARKER)).unwrap(),
            b"{ bogus"
        );
        assert!(malformed.join(VERIFIED_MARKER).exists());
        assert!(mismatched.join("keep.bin").exists());
    }

    #[cfg(unix)]
    #[test]
    fn orphan_scan_skips_symlinks() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("linked-orphan");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("w.bin"), b"123").unwrap();
        broscribe_core::fsutil::write_json_atomic(
            &target.join(VERIFIED_MARKER),
            &VerifiedMarker {
                params: Default::default(),
                id: "linked-orphan".into(),
                sources: Vec::new(),
                files: vec![InstalledFile {
                    path: "w.bin".into(),
                    bytes: 3,
                    sha256: String::new(),
                }],
            },
        )
        .unwrap();

        let store = ModelStore::new(dir.path());
        std::fs::create_dir_all(store.root()).unwrap();
        symlink(&target, store.root().join("linked-orphan")).unwrap();

        let reg = Registry::builtin().unwrap();
        assert!(!store.is_recognised_orphan(&reg, "linked-orphan"));
        assert!(store.orphaned_models(&reg).unwrap().is_empty());
    }

    #[test]
    fn builtin_vad_lifecycle_and_moonshine_archive_inventory_checks() {
        let dir = tempfile::tempdir().unwrap();
        let store = ModelStore::new(dir.path());
        let reg = Registry::builtin().unwrap();

        let webrtc = reg.get("webrtc-vad").unwrap();
        assert!(store.is_entry_installed(webrtc));
        assert_eq!(store.doctor(webrtc, true).unwrap(), Health::Installed);
        assert_eq!(store.disk_bytes(webrtc).unwrap(), 0);
        assert!(!store.has_model_files(webrtc));

        let moonshine = reg.get("moonshine-base").unwrap();
        let root = moonshine.content_root().unwrap();
        let required = [
            "preprocess.onnx",
            "encode.int8.onnx",
            "uncached_decode.int8.onnx",
            "cached_decode.int8.onnx",
            "tokens.txt",
        ];
        let full_files: Vec<InstalledFile> = required
            .iter()
            .map(|name| InstalledFile {
                path: format!("{root}/{name}"),
                bytes: 1,
                sha256: String::new(),
            })
            .collect();
        let marker = VerifiedMarker {
            params: Default::default(),
            id: moonshine.id.clone(),
            sources: Vec::new(),
            files: full_files.clone(),
        };
        assert!(marker.check_inventory(moonshine).is_ok());

        for (idx, name) in required.iter().enumerate() {
            let mut missing = full_files.clone();
            missing.remove(idx);
            let bad = VerifiedMarker {
                params: Default::default(),
                id: moonshine.id.clone(),
                sources: Vec::new(),
                files: missing,
            };
            assert!(
                bad.check_inventory(moonshine).is_err(),
                "expected inventory failure when {name} is missing"
            );
        }
    }
}
