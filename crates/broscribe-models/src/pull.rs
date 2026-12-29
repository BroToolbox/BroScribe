//! `models pull`: download each pinned file into `<model>/.partial/` while
//! hashing it, check the size and SHA-256, extract `.tar.bz2` archives, then
//! publish the complete directory with its `.verified` marker. A local
//! mirror folder (`BROSCRIBE_MODEL_MIRROR`, files named by their URL's last
//! segment) is used instead of the network when it holds the file. No file
//! is read past its pinned size. One stop state, made when the pull starts,
//! holds a finite overall deadline ([`PULL_DEADLINE`] by default) and an
//! optional cancel check; it is checked while waiting for the model's lock,
//! before every read while fetching and unpacking, and right before the
//! install. A stopped pull keeps the earlier install. Explicit cancellation
//! also discards the resumable sources under `.partial/.resume/`.

mod resume;

use std::collections::BTreeSet;
use std::fs::{self, File, TryLockError};
use std::io::{BufReader, BufWriter, Read, Seek as _, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use broscribe_core::cleanup::{FileIdentity, FileVersion, PinnedDirectory, StoreRoot};
use broscribe_core::fsutil::{create_dir_durable, json_bytes, sync_dir};
use broscribe_core::{Error, Result};
use broscribe_platform::profile_cleanup::{
    MODEL_PARTIAL_RECORD, ModelCleanup, ModelPartialEntries, clean_model, is_os_metadata,
};

use crate::execution::ExecutionContext;
use crate::registry::{ModelEntry, ModelFile};
use crate::store::{
    Health, InstalledFile, ModelLock, ModelStore, PARTIAL_DIR, SourceHash, VERIFIED_MARKER,
    VerifiedMarker, copy_hashing, safe_model_path,
};

/// Local folder checked for a file before downloading it.
pub const MIRROR_ENV: &str = "BROSCRIBE_MODEL_MIRROR";

/// Default time allowed for pulling one model, from the call to the install:
/// waiting for the model's lock, fetching and unpacking every file. Generous
/// for the pinned models (hundreds of MiB) on a slow link; connect and
/// per-read timeouts still apply within it.
pub const PULL_DEADLINE: Duration = Duration::from_secs(30 * 60);

/// Longest deadline a caller may set; [`pull`] refuses a longer one.
pub const MAX_PULL_DEADLINE: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Clone)]
pub struct PullOptions {
    /// `--allow-unverified-license`.
    pub allow_unverified_license: bool,
    /// Reinstall even when the model is already installed.
    pub force: bool,
    /// Local mirror folder; files are looked up by their URL's last segment.
    pub mirror: Option<PathBuf>,
    /// Time allowed for the whole pull, measured from the call: waiting for
    /// the model's lock, fetching and unpacking every file, up to the
    /// install. [`PULL_DEADLINE`] by default; at most [`MAX_PULL_DEADLINE`].
    pub deadline: Duration,
    /// Answers `true` to stop the pull. Asked while waiting for
    /// the model's lock, before every read and right before the install; a
    /// read already blocked ends at the deadline or the per-read timeout.
    pub cancel: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    /// Loss of the requesting UI stops work without discarding checkpoints.
    pub pause: Option<Arc<AtomicBool>>,
}

impl Default for PullOptions {
    fn default() -> Self {
        Self {
            allow_unverified_license: false,
            force: false,
            mirror: None,
            deadline: PULL_DEADLINE,
            cancel: None,
            pause: None,
        }
    }
}

impl PullOptions {
    /// Options with the mirror taken from `BROSCRIBE_MODEL_MIRROR` (unset or
    /// empty: no mirror) and the default [`PULL_DEADLINE`].
    pub fn from_env(allow_unverified_license: bool) -> Self {
        Self {
            allow_unverified_license,
            mirror: std::env::var_os(MIRROR_ENV)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from),
            ..Self::default()
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PullOutcome {
    /// Already installed and matching the registry; nothing was fetched.
    AlreadyInstalled,
    Installed,
}

/// Installs `entry` into `<data_dir>/models/<id>/`. `progress(done, total)`
/// reports fetched bytes over the entry's pinned total. A SHA-256 mismatch
/// deletes the staged files and fails; the previous install, if any, is kept
/// until every file has been verified. Concurrent pulls of the same model,
/// from any process, are serialized by an exclusive lock on
/// `<data_dir>/models/<id>.lock`; the later one finds the model installed.
/// A pull stopped by its deadline or cancel flag, including while it waits
/// for that lock, installs nothing and keeps the earlier install. A deadline
/// above [`MAX_PULL_DEADLINE`] is refused before anything is touched.
/// Downloads use the context's shared agent and OS trust roots: without them
/// an HTTPS file fails with `trust_store_unavailable` before connecting,
/// while files found in the mirror still install offline.
pub fn pull(
    entry: &ModelEntry,
    data_dir: &Path,
    opts: &PullOptions,
    progress: &mut dyn FnMut(u64, u64),
    execution: &ExecutionContext,
) -> Result<PullOutcome> {
    if opts.deadline > MAX_PULL_DEADLINE {
        return Err(Error::InvalidInput(format!(
            "a model pull deadline of {} s exceeds the {} s limit",
            opts.deadline.as_secs(),
            MAX_PULL_DEADLINE.as_secs()
        )));
    }
    let stop = Stop {
        deadline: Instant::now() + opts.deadline,
        cancel: opts.cancel.as_deref(),
        pause: opts.pause.as_deref(),
    };
    entry.check_license(opts.allow_unverified_license)?;
    if entry.is_built_in() {
        return Ok(PullOutcome::AlreadyInstalled);
    }
    if entry.files.is_empty() {
        return Err(Error::Unsupported(format!(
            "model {} has no files to download",
            entry.id
        )));
    }
    let mut names = BTreeSet::new();
    for f in &entry.files {
        check_file_name(entry, f)?;
        if !names.insert(f.file_name().to_ascii_lowercase()) {
            return Err(Error::InvalidInput(format!(
                "model {}: duplicate download name {}",
                entry.id,
                f.file_name()
            )));
        }
    }
    let store = ModelStore::new(data_dir);
    let dir = store.mutable_model_dir(&entry.id)?;
    let _lock = lock_model(&store, &entry.id, stop)?;
    store.recover_replacement(&dir, &entry.id)?;
    if !opts.force && store.doctor(entry, false)? == Health::Installed {
        // A previous forced reinstall may have left an abandoned download.
        let _ = clean_download(&dir, ModelCleanup::RestartDownload);
        return Ok(PullOutcome::AlreadyInstalled);
    }

    let partial = dir.join(PARTIAL_DIR);
    let sizes: Vec<_> = entry.files.iter().map(|f| f.bytes).collect();
    let restart = ModelCleanup::ResumeDownload(&sizes);
    clean_download(&dir, restart)?;
    create_dir_durable(&partial)?;

    let staging_dir = PinnedDirectory::open(&partial).map_err(|e| Error::io_at(&partial, e))?;
    let partial_entries = ModelPartialEntries {
        id: entry.id.clone(),
        sources: resume::inventory(entry),
        ..Default::default()
    };
    partial_entries.save(&partial)?;
    let path = partial.join(resume::DIR);
    create_dir_durable(&path)?;
    let io = |e| Error::io_at(&path, e);
    let downloads = PinnedDirectory::open(&path).map_err(io)?;
    let staging = Staging {
        partial: &partial,
        downloads: &downloads,
        partial_entries,
    };
    let fetched = stage(&store, entry, staging, opts, stop, progress, execution);
    // Never run path-based cleanup on a directory substituted during a GET.
    downloads.check().map_err(io)?;
    if fetched.is_ok() {
        // Finder or Explorer can create metadata while a download runs.
        // Leave every other unexpected entry for remove_dir to reject.
        for item in fs::read_dir(&path).map_err(io)? {
            let item = item.map_err(io)?;
            if item.file_name().to_str().is_some_and(is_os_metadata) {
                downloads.remove(&item.path()).map_err(io)?;
            }
        }
    }
    drop(downloads);
    // Once the last source is staged there is no checkpoint to pause.
    // Finish local verification even if the desktop goes away. Explicit
    // cancellation and the overall deadline continue to apply.
    let stop = Stop {
        pause: None,
        ..stop
    };
    let staged = fetched.and_then(|(files, record)| {
        fs::remove_dir(&path).map_err(io)?;
        prepare_install(entry, &dir, &partial, &staging_dir, files, record, stop)?;
        stop.check()
            .map_err(|e| Error::io(format!("installing model {}", entry.id), e))
    });
    staging_dir.check().map_err(|e| Error::io_at(&partial, e))?;
    drop(staging_dir);
    if let Err(e) = staged {
        let cleanup = if stop.cancel.is_some_and(|cancelled| cancelled()) {
            ModelCleanup::RestartDownload
        } else {
            restart
        };
        let _ = clean_download(&dir, cleanup);
        return Err(e);
    }
    install(&store, &entry.id, &dir)?;
    Ok(PullOutcome::Installed)
}

/// How often a pull waiting for another pull's lock checks its stop state.
const LOCK_POLL: Duration = Duration::from_millis(50);

/// Waits until this process holds the model's exclusive pull lock, giving up
/// when `stop` fires; the lock is released when the returned guard is
/// dropped (or the process exits).
fn lock_model(store: &ModelStore, id: &str, stop: Stop<'_>) -> Result<ModelLock> {
    let path = store.lock_path(id)?;
    let file = store.open_lock(id)?;
    loop {
        stop.check()
            .map_err(|e| Error::io(format!("waiting for the pull lock of model {id}"), e))?;
        match file.try_lock() {
            Ok(()) => return Ok(ModelLock(file)),
            Err(TryLockError::WouldBlock) => {
                std::thread::sleep(stop.remaining().min(LOCK_POLL));
            }
            Err(TryLockError::Error(e)) => return Err(Error::io_at(&path, e)),
        }
    }
}

/// Why a pull stops early: its deadline passed or it was cancelled.
#[derive(Clone, Copy)]
struct Stop<'a> {
    deadline: Instant,
    cancel: Option<&'a (dyn Fn() -> bool + Send + Sync)>,
    pause: Option<&'a AtomicBool>,
}

impl Stop<'_> {
    fn check(&self) -> std::io::Result<()> {
        if self.cancel.is_some_and(|cancelled| cancelled()) {
            return Err(std::io::Error::other("the pull was cancelled"));
        }
        if self
            .pause
            .is_some_and(|paused| paused.load(Ordering::Acquire))
        {
            return Err(std::io::Error::other("download client disconnected"));
        }
        if Instant::now() >= self.deadline {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "the pull ran past its deadline",
            ));
        }
        Ok(())
    }

    fn remaining(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }
}

/// `inner`, checking `stop` before every read.
struct Stopping<'a, R> {
    inner: R,
    stop: Stop<'a>,
}

impl<R: Read> Read for Stopping<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.stop.check()?;
        self.inner.read(buf)
    }
}

/// `inner`, refusing to yield more than `left` bytes.
struct Bounded<R> {
    inner: R,
    left: u64,
}

impl<R: Read> Read for Bounded<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        // One byte past the pin is enough to tell the file is too large.
        let room = usize::try_from(self.left.saturating_add(1)).unwrap_or(usize::MAX);
        let cap = buf.len().min(room);
        let n = self.inner.read(&mut buf[..cap])?;
        if n as u64 > self.left {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "the file is larger than its pinned size",
            ));
        }
        self.left -= n as u64;
        Ok(n)
    }
}

struct Staging<'a> {
    partial: &'a Path,
    downloads: &'a PinnedDirectory,
    partial_entries: ModelPartialEntries,
}

/// Fetches, verifies and extracts every file into `partial`; returns the
/// installed files relative to `partial` and the staging record.
fn stage(
    store: &ModelStore,
    entry: &ModelEntry,
    staging: Staging<'_>,
    opts: &PullOptions,
    stop: Stop<'_>,
    progress: &mut dyn FnMut(u64, u64),
    execution: &ExecutionContext,
) -> Result<(Vec<InstalledFile>, ModelPartialEntries)> {
    let total = entry.total_bytes();
    let mut done = 0u64;
    progress(done, total);
    let Staging {
        partial,
        downloads,
        mut partial_entries,
    } = staging;
    let revision = resume::revision(entry);
    let mut installed = Vec::new();
    let mut fetched = Vec::new();
    for (slot, f) in entry.files.iter().enumerate() {
        let name = f.file_name();
        let context = || format!("fetching {name} for model {}", entry.id);
        stop.check().map_err(|e| Error::io(context(), e))?;
        let mut on_bytes = |n: u64| {
            done += n;
            progress(done, total);
        };
        let source = resume::Source::new(downloads, partial, &revision, slot, f);
        let (bytes, sha) = match opts.mirror.as_deref().map(|m| m.join(name)) {
            Some(src) if src.is_file() => {
                source.clear()?;
                copy_file(&src, &source, stop, &mut on_bytes)?
            }
            _ => match try_reuse_installed_file(store, &entry.id, &source, stop, &mut on_bytes)? {
                Some(reused) => reused,
                None => download(execution, &source, stop, &mut on_bytes)?,
            },
        };
        let mismatch = if !sha.eq_ignore_ascii_case(&f.sha256) {
            Some(format!(
                "SHA-256 mismatch: expected {}, got {sha}",
                f.sha256
            ))
        } else if bytes != f.bytes {
            Some(format!(
                "size mismatch: {} bytes pinned, got {bytes}",
                f.bytes
            ))
        } else {
            None
        };
        if let Some(reason) = mismatch {
            source.clear()?;
            return Err(Error::io(
                format!("verifying {name} for model {}", entry.id),
                std::io::Error::new(std::io::ErrorKind::InvalidData, reason),
            ));
        }
        fetched.push((source, sha));
    }
    // Leave completed HTTP sources available if a subsequent file stalls.
    // Only verified bytes enter the tree that will be published.
    clean_download(partial.parent().unwrap(), ModelCleanup::CheckInstall)?;
    for (source, sha) in fetched {
        let f = source.pin;
        let name = f.file_name();
        let bytes = f.bytes;
        let context = || format!("staging {name} for model {}", entry.id);
        stop.check().map_err(|e| Error::io(context(), e))?;
        downloads.check().map_err(|e| Error::io(context(), e))?;
        if f.archive {
            // Validate both mirror and HTTP packages. The same file must
            // remain unchanged throughout extraction, including in-place writes.
            let path = &source.path;
            let (mut input, version) = verified_file(path, bytes, &sha, stop)?;
            input.rewind().map_err(|e| Error::io(context(), e))?;
            installed.extend(extract_tar_bz2(
                &input,
                name,
                partial,
                downloads,
                stop,
                &mut partial_entries,
            )?);
            if FileVersion::from_file(&input).map_err(|e| Error::io_at(path, e))? != version {
                return Err(changed(path));
            }
            drop(input);
            if let Some(root) = f.path_in_archive_root.as_deref()
                && !partial.join(root).is_dir()
            {
                return Err(Error::Io {
                    context: format!("extracting {name}"),
                    source: std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("archive has no {root}/ folder"),
                    ),
                });
            }
        } else {
            let dest = reserve_destination(partial, name, &mut partial_entries)?;
            downloads.check().map_err(|e| Error::io(context(), e))?;
            fs::rename(&source.path, &dest).map_err(|e| Error::io_at(&dest, e))?;
            installed.push(InstalledFile {
                path: name.to_owned(),
                bytes,
                sha256: sha,
            });
        }
        source.clear()?;
    }
    partial_entries.sources.clear();
    Ok((installed, partial_entries))
}

/// Only claim a destination immediately before placing a file there. A
/// collision must never turn an unrelated file into a cleanup target.
fn reserve_destination(
    partial: &Path,
    name: &str,
    record: &mut ModelPartialEntries,
) -> Result<PathBuf> {
    let mut path = partial.to_path_buf();
    let mut parts = name.split('/').peekable();
    while let Some(part) = parts.next() {
        path.push(part);
        match fs::symlink_metadata(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(Error::io_at(&path, e)),
            Ok(m)
                if parts.peek().is_some()
                    && m.is_dir()
                    && !broscribe_platform::release_layout::is_reparse(&m) => {}
            Ok(_) => {
                return Err(Error::InvalidInput(format!(
                    "duplicate or unsafe model destination {name}"
                )));
            }
        }
    }
    record.files.push(name.to_owned());
    record.save(partial)?;
    Ok(path)
}

fn changed(path: &Path) -> Error {
    Error::io_at(
        path,
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "download changed before installation",
        ),
    )
}

fn verified_file(
    path: &Path,
    bytes: u64,
    sha: &str,
    stop: Stop<'_>,
) -> Result<(File, FileVersion)> {
    let io = |e| Error::io_at(path, e);
    let mut input =
        broscribe_platform::open_regular_nofollow(File::options().read(true), path).map_err(io)?;
    let before = FileVersion::from_file(&input).map_err(io)?;
    if FileIdentity::from_single_link(&input)
        .map_err(io)?
        .is_none()
        || input.metadata().map_err(io)?.len() != bytes
    {
        return Err(changed(path));
    }
    let reader = Stopping {
        inner: (&mut input).take(bytes),
        stop,
    };
    let (len, hash) = crate::store::hash_reader(reader, |_| {}).map_err(io)?;
    if len != bytes
        || !hash.eq_ignore_ascii_case(sha)
        || FileVersion::from_file(&input).map_err(io)? != before
    {
        return Err(changed(path));
    }
    Ok((input, before))
}

fn prepare_install(
    entry: &ModelEntry,
    dir: &Path,
    partial: &Path,
    staging_dir: &PinnedDirectory,
    files: Vec<InstalledFile>,
    mut record: ModelPartialEntries,
    stop: Stop<'_>,
) -> Result<()> {
    clean_download(dir, ModelCleanup::CheckInstall)?;
    let marker = VerifiedMarker {
        id: entry.id.clone(),
        params: entry
            .params
            .iter()
            .filter_map(|(key, value)| Some((key.clone(), value.as_str()?.to_owned())))
            .collect(),
        sources: entry
            .files
            .iter()
            .map(|f| SourceHash {
                file: f.file_name().to_owned(),
                sha256: f.sha256.to_ascii_lowercase(),
            })
            .collect(),
        files,
    };
    marker.check_inventory(entry)?;
    let root = StoreRoot::open(partial)?.ok_or_else(|| changed(partial))?;
    let mut versions = Vec::with_capacity(marker.files.len());
    for f in &marker.files {
        let path = f
            .path
            .split('/')
            .fold(partial.to_path_buf(), |p, name| p.join(name));
        let (_, version) = verified_file(&path, f.bytes, &f.sha256, stop)?;
        versions.push((path, version));
    }
    staging_dir.check().map_err(|e| Error::io_at(partial, e))?;
    clean_download(dir, ModelCleanup::CheckInstall)?;
    let path = reserve_destination(partial, VERIFIED_MARKER, &mut record)?;
    let mut file = BufWriter::new(
        staging_dir
            .create(&path)
            .map_err(|e| Error::io_at(&path, e))?,
    );
    file.write_all(&json_bytes(&path, &marker)?)
        .map_err(|e| Error::io_at(&path, e))?;
    finish(file, &path)?;
    sync_dir(partial)?;
    // An earlier member can change while a later one is hashed. Check
    // all versions through the store without following intermediate links.
    for (path, version) in versions {
        if root.file_version(&path) != Some(version) {
            return Err(changed(&path));
        }
    }
    clean_download(dir, ModelCleanup::CheckInstall)
}

fn install(store: &ModelStore, id: &str, dir: &Path) -> Result<()> {
    let previous = store.previous_dir(id);
    let parent = previous.parent().unwrap();
    create_dir_durable(parent)?;
    fs::rename(dir, &previous).map_err(|e| Error::io_at(dir, e))?;
    sync_dir(parent)?;
    sync_dir(store.root())?;
    #[cfg(test)]
    tests::install_boundary();
    let staged = previous.join(PARTIAL_DIR);
    if let Err(error) = fs::rename(&staged, dir) {
        let _ = store.recover_replacement(dir, id);
        return Err(Error::io_at(&staged, error));
    }
    sync_dir(store.root())?;
    sync_dir(&previous)?;
    let _ = fs::remove_file(dir.join(MODEL_PARTIAL_RECORD));
    // The verified replacement is committed. A later pull or removal can
    // finish cleanup if the former files are still open.
    let _ = store.recover_replacement(dir, id);
    Ok(())
}

fn clean_download(dir: &Path, mode: ModelCleanup<'_>) -> Result<()> {
    clean_model(dir, mode)?;
    Ok(())
}

/// A download's file name must be a plain name that cannot collide with the
/// store's own entries.
fn check_file_name(entry: &ModelEntry, f: &ModelFile) -> Result<()> {
    let name = f.file_name();
    let ok = !name.is_empty()
        && !name.starts_with('.')
        && safe_model_path(name)
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if ok {
        Ok(())
    } else {
        Err(Error::InvalidInput(format!(
            "model {}: unusable download file name",
            entry.id
        )))
    }
}

fn create(path: &Path) -> Result<BufWriter<File>> {
    File::create_new(path)
        .map(BufWriter::new)
        .map_err(|e| Error::io_at(path, e))
}

fn finish(w: BufWriter<File>, path: &Path) -> Result<()> {
    w.into_inner()
        .map_err(|e| e.into_error())
        .and_then(|f| broscribe_core::fsutil::sync_file(&f))
        .map_err(|e| Error::io_at(path, e))
}

fn copy_file(
    src: &Path,
    source: &resume::Source<'_>,
    stop: Stop<'_>,
    on_bytes: &mut dyn FnMut(u64),
) -> Result<(u64, String)> {
    let reader = Bounded {
        inner: Stopping {
            inner: File::open(src).map_err(|e| Error::io_at(src, e))?,
            stop,
        },
        left: source.pin.bytes,
    };
    let dest = &source.path;
    let mut w = source.create()?;
    let out = copy_hashing(reader, &mut w, on_bytes).map_err(|e| Error::io_at(src, e))?;
    finish(w, dest)?;
    Ok(out)
}

/// Bound both cross-model verification markers and download checkpoints.
const MAX_MARKER_BYTES: u64 = 64 * 1024;

/// Never follow a link, block on a special file or read unbounded bytes.
fn read_marker<T: serde::de::DeserializeOwned>(marker_path: &Path) -> Option<T> {
    let meta = fs::symlink_metadata(marker_path).ok()?;
    if !meta.is_file()
        || broscribe_platform::release_layout::is_reparse(&meta)
        || meta.len() > MAX_MARKER_BYTES
    {
        return None;
    }
    let file =
        broscribe_platform::open_regular_nofollow(File::options().read(true), marker_path).ok()?;
    let mut raw = Vec::new();
    file.take(MAX_MARKER_BYTES + 1).read_to_end(&mut raw).ok()?;
    if raw.len() as u64 > MAX_MARKER_BYTES {
        return None;
    }
    serde_json::from_slice(&raw).ok()
}

/// Resolves a `/`-separated relative path inside `root` while verifying that
/// every intermediate component is a non-reparse directory and the leaf is a
/// non-reparse regular file matching `expected_bytes`.
fn resolve_regular_under_dir(root: &Path, rel: &str, expected_bytes: u64) -> Option<PathBuf> {
    let mut cur = root.to_path_buf();
    let mut parts = rel.split('/').peekable();
    while let Some(part) = parts.next() {
        if part.is_empty() {
            return None;
        }
        cur.push(part);
        let meta = fs::symlink_metadata(&cur).ok()?;
        if broscribe_platform::release_layout::is_reparse(&meta) {
            return None;
        }
        if parts.peek().is_some() {
            if !meta.is_dir() {
                return None;
            }
        } else if !meta.is_file() || meta.len() != expected_bytes {
            return None;
        }
    }
    Some(cur)
}

/// Looks for a verified copy of the source (same filename, exact byte length, and
/// matching SHA-256) in another already-installed model inside `store`. When
/// found, copies it locally into `dest` while re-hashing every byte; if the
/// candidate vanishes or fails verification, removes `dest` and falls back to
/// downloading over the network.
fn try_reuse_installed_file(
    store: &ModelStore,
    current_id: &str,
    source: &resume::Source<'_>,
    stop: Stop<'_>,
    on_bytes: &mut dyn FnMut(u64),
) -> Result<Option<(u64, String)>> {
    let f = source.pin;
    let dest = &source.path;
    if f.archive {
        return Ok(None);
    }
    let Ok(entries) = fs::read_dir(store.root()) else {
        return Ok(None);
    };
    let target_name = f.file_name();
    for dir_entry in entries.flatten() {
        stop.check()
            .map_err(|e| Error::io(format!("checking installed models for {target_name}"), e))?;
        let Ok(other_id) = dir_entry.file_name().into_string() else {
            continue;
        };
        if other_id == current_id
            || other_id.starts_with('.')
            || crate::registry::validate_model_id(&other_id).is_err()
        {
            continue;
        }
        let other_dir = dir_entry.path();
        let Ok(dir_meta) = fs::symlink_metadata(&other_dir) else {
            continue;
        };
        if !dir_meta.is_dir() || broscribe_platform::release_layout::is_reparse(&dir_meta) {
            continue;
        }
        let marker_path = other_dir.join(VERIFIED_MARKER);
        let Some(marker) = read_marker::<VerifiedMarker>(&marker_path) else {
            continue;
        };
        if marker.id != other_id {
            continue;
        }
        for installed in &marker.files {
            if !safe_model_path(&installed.path)
                || installed.bytes != f.bytes
                || !installed.sha256.eq_ignore_ascii_case(&f.sha256)
            {
                continue;
            }
            let file_name = Path::new(&installed.path)
                .file_name()
                .and_then(std::ffi::OsStr::to_str);
            if file_name != Some(target_name) {
                continue;
            }
            let Some(candidate) = resolve_regular_under_dir(&other_dir, &installed.path, f.bytes)
            else {
                continue;
            };
            let src_file = if dest.try_exists().map_err(|e| Error::io_at(dest, e))? {
                // Never give up a resumable prefix for an unverified local
                // copy. Rehash the same handle again as we copy it.
                let checked = verified_file(&candidate, f.bytes, &f.sha256, stop);
                // A stop during verification must not trigger an HTTP fallback.
                stop.check().map_err(|e| Error::io_at(&candidate, e))?;
                let Ok((mut file, _)) = checked else {
                    continue;
                };
                file.rewind().map_err(|e| Error::io_at(&candidate, e))?;
                source.clear()?;
                file
            } else {
                let Ok(file) = broscribe_platform::open_regular_nofollow(
                    File::options().read(true),
                    &candidate,
                ) else {
                    continue;
                };
                file
            };
            if !src_file.metadata().is_ok_and(|m| m.len() == f.bytes) {
                continue;
            }
            let reader = Bounded {
                inner: Stopping {
                    inner: src_file,
                    stop,
                },
                left: f.bytes,
            };
            let mut w = source.create()?;
            let copied = copy_hashing(reader, &mut w, |_| {});
            if let Err(stop_err) = stop.check() {
                drop(w);
                source.clear()?;
                return Err(Error::io(
                    format!("reusing {target_name} for model {current_id}"),
                    stop_err,
                ));
            }
            match copied {
                Ok((bytes, sha)) if bytes == f.bytes && sha.eq_ignore_ascii_case(&f.sha256) => {
                    finish(w, dest)?;
                    on_bytes(bytes);
                    return Ok(Some((bytes, sha)));
                }
                _ => {
                    drop(w);
                    source.clear()?;
                }
            }
        }
    }
    Ok(None)
}

/// Connect and per-read limits of a download (the pull's deadline bounds the
/// whole request).
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const READ_TIMEOUT: Duration = Duration::from_secs(60);
/// Bounded in-call HTTP `Range` resume attempts after transient mid-stream errors.
const MAX_RESUME_RETRIES: usize = 3;
const RESUME_BASE_BACKOFF: Duration = Duration::from_millis(50);

/// Whether the file is binary or already compressed, so sending
/// `Accept-Encoding: identity` avoids useless server compression, preserves
/// `Content-Length` oversize pre-checks, and matches raw byte offsets.
fn prefers_identity_encoding(file_name: &str) -> bool {
    let name = file_name.to_ascii_lowercase();
    [
        ".bz2",
        ".gz",
        ".tgz",
        ".xz",
        ".zst",
        ".zip",
        ".bin",
        ".safetensors",
        ".onnx",
        ".onnx_data",
        ".data",
        ".gguf",
    ]
    .iter()
    .any(|ext| name.ends_with(ext))
}

/// Strong RFC 9110 entity-tag suitable for `If-Range` (never weak `W/` tags).
fn strong_etag(headers: &ureq::http::HeaderMap) -> Option<String> {
    crate::http::header_etag(headers).filter(|tag| !tag.starts_with("W/"))
}

/// Whether any `Content-Encoding` header is non-UTF-8, empty, or names a
/// coding other than `identity` (failing closed).
fn has_non_identity_content_encoding(headers: &ureq::http::HeaderMap) -> bool {
    headers.get_all("content-encoding").iter().any(|value| {
        let Ok(raw) = value.to_str() else {
            return true;
        };
        raw.split(',')
            .any(|tok| !tok.trim().eq_ignore_ascii_case("identity"))
    })
}

/// Strictly parses `Content-Range: bytes <start>-<end>/<total>`.
fn parse_content_range(header: &str) -> Option<(u64, u64, u64)> {
    let trimmed = header.trim();
    let prefix = trimmed.get(..6)?;
    if !prefix.eq_ignore_ascii_case("bytes ") {
        return None;
    }
    let (range, total) = trimmed[6..].split_once('/')?;
    let (start, end) = range.split_once('-')?;
    let start: u64 = start.parse().ok()?;
    let end: u64 = end.parse().ok()?;
    let total: u64 = total.parse().ok()?;
    (start <= end && end < total).then_some((start, end, total))
}

fn is_transient_ureq_error(err: &ureq::Error) -> bool {
    match err {
        ureq::Error::Io(_) | ureq::Error::ConnectionFailed => true,
        ureq::Error::Timeout(t) => !matches!(t, ureq::Timeout::Global),
        _ => false,
    }
}

fn is_transient_read_error(err: &std::io::Error) -> bool {
    if let Some(ue) = err.get_ref().and_then(|e| e.downcast_ref::<ureq::Error>()) {
        return is_transient_ureq_error(ue);
    }
    matches!(
        err.kind(),
        std::io::ErrorKind::UnexpectedEof
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::BrokenPipe
            | std::io::ErrorKind::TimedOut
            | std::io::ErrorKind::WouldBlock
    )
}

fn sleep_with_stop(duration: Duration, stop: Stop<'_>) -> std::io::Result<()> {
    let until = Instant::now() + duration;
    loop {
        stop.check()?;
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(());
        }
        std::thread::sleep(left.min(LOCK_POLL).min(stop.remaining()));
    }
}

fn validate_range(
    headers: &ureq::http::HeaderMap,
    length: Option<u64>,
    written: u64,
    pinned: u64,
) -> std::io::Result<()> {
    let bad = |message| std::io::Error::new(std::io::ErrorKind::InvalidData, message);
    if has_non_identity_content_encoding(headers) || length.is_none() {
        return Err(bad(
            "206 Partial Content reply missing uncompressed Content-Length header",
        ));
    }
    let mut ranges = headers.get_all("content-range").iter();
    let range = ranges
        .next()
        .and_then(|v| v.to_str().ok())
        .and_then(parse_content_range);
    if ranges.next().is_some() || range != Some((written, pinned - 1, pinned)) {
        return Err(bad(
            "206 Partial Content reply has missing or mismatched Content-Range",
        ));
    }
    if length != Some(pinned - written) {
        return Err(bad(
            "size mismatch: 206 remaining bytes differ from the pin",
        ));
    }
    Ok(())
}

/// Resume across pulls only with a verified prefix and a matching strong
/// validator. In-call transient retries still work without a validator.
fn download(
    execution: &ExecutionContext,
    source: &resume::Source<'_>,
    stop: Stop<'_>,
    on_bytes: &mut dyn FnMut(u64),
) -> Result<(u64, String)> {
    use sha2::Digest as _;

    let dest = &source.path;
    let url = &source.pin.url;
    let pinned = source.pin.bytes;
    let context = || format!("downloading {}", source.pin.file_name());
    let https_only = crate::http::is_https(url);
    let mut buf = vec![0u8; 256 * 1024];
    let mut file = None;
    let mut hasher = sha2::Sha256::new();
    let mut written = 0u64;
    let mut reported = 0u64;
    let mut etag = None;
    let mut retries = 0usize;
    let mut restored = false;
    if let Some(prefix) = source.restore(stop, &mut buf)? {
        written = prefix.offset;
        hasher = prefix.hasher;
        if written == pinned {
            on_bytes(written);
            return Ok((written, broscribe_core::schema::hex(&hasher.finalize())));
        }
        file = Some(BufWriter::new(prefix.file));
        etag = prefix.etag;
        restored = true;
    } else {
        source.clear()?;
    }
    let agent = execution.http_agent(url)?;
    let mut saved = written;
    let mut checkpointable = restored;

    loop {
        stop.check().map_err(|e| Error::io(context(), e))?;
        let resuming = written > 0;
        // The whole request, body included, ends by the pull's deadline.
        let mut request = agent
            .get(url)
            .config()
            .http_status_as_error(true)
            .https_only(https_only)
            .timeout_connect(Some(CONNECT_TIMEOUT))
            .timeout_per_read(Some(READ_TIMEOUT))
            .timeout_global(Some(stop.remaining()))
            .build();
        if resuming {
            request = request
                .header("Accept-Encoding", "identity")
                .header("Range", &format!("bytes={written}-"));
            if let Some(tag) = etag.as_deref() {
                request = request.header("If-Range", tag);
            }
        } else if prefers_identity_encoding(source.pin.file_name()) {
            request = request.header("Accept-Encoding", "identity");
        } else {
            request = request.header("Accept-Encoding", "gzip");
        }

        let reply = request.call();
        let stale = match &reply {
            Err(ureq::Error::StatusCode(416)) => resuming,
            Ok(response) if resuming && response.status() == 206 => {
                let headers = response.headers();
                let range =
                    validate_range(headers, response.body().content_length(), written, pinned);
                match range {
                    Err(_) if restored => true,
                    Err(err) => return Err(Error::io(context(), err)),
                    Ok(()) => {
                        (restored || headers.contains_key("etag"))
                            && etag.is_some()
                            && strong_etag(headers) != etag
                    }
                }
            }
            _ => false,
        };
        if stale {
            drop(file.take());
            source.clear()?;
            if retries == MAX_RESUME_RETRIES {
                return Err(Error::io(
                    context(),
                    std::io::Error::other("server rejected download range"),
                ));
            }
            retries += 1;
            written = 0;
            saved = 0;
            restored = false;
            etag = None;
            hasher = sha2::Sha256::new();
            continue;
        }
        let response = match reply {
            Ok(resp) => resp,
            Err(err) => {
                if resuming
                    && written < pinned
                    && retries < MAX_RESUME_RETRIES
                    && is_transient_ureq_error(&err)
                    && stop.check().is_ok()
                    && !stop.remaining().is_zero()
                {
                    retries += 1;
                    let backoff = RESUME_BASE_BACKOFF.saturating_mul(retries as u32);
                    sleep_with_stop(backoff, stop).map_err(|e| Error::io(context(), e))?;
                    continue;
                }
                let err = match err {
                    ureq::Error::RequireHttpsOnly(_) => {
                        std::io::Error::other("refused non-HTTPS download redirect")
                    }
                    other => other.into_io(),
                };
                return Err(Error::io(context(), err));
            }
        };

        let status = response.status().as_u16();
        let is_partial = resuming && status == 206;
        let expected_left = if is_partial {
            // The current call can still finish under the pinned SHA, but a
            // missing validator must not advance any durable partial prefix.
            checkpointable &= response.headers().contains_key("etag");
            pinned - written
        } else if status == 200 {
            if let Some(announced) = response.body().content_length()
                && announced != pinned
            {
                return Err(Error::io(
                    context(),
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!(
                            "size mismatch: the server announces {announced} bytes; {pinned} are pinned"
                        ),
                    ),
                ));
            }
            // ureq removes the length when transparently decompressing.
            // Only raw offsets with a known size can survive a restart.
            etag = strong_etag(response.headers());
            checkpointable = response.body().content_length().is_some()
                && !has_non_identity_content_encoding(response.headers())
                && etag.as_deref().is_some_and(resume::persistable);
            restored = false;
            if resuming {
                // A 200 replaces both the prefix and its old validator.
                drop(file.take());
                source.clear()?;
                hasher = sha2::Sha256::new();
                written = 0;
                saved = 0;
            }
            pinned
        } else {
            return Err(Error::io(
                context(),
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("unexpected HTTP {status} during model download"),
                ),
            ));
        };

        if file.is_none() {
            file = Some(source.create()?);
        }
        let w = file.as_mut().expect("partial file opened");
        let body_reader = if is_partial {
            response
                .into_body()
                .into_with_config()
                .limit(expected_left.saturating_add(1))
                .reader()
        } else {
            response.into_body().into_reader()
        };
        let mut reader = Bounded {
            inner: Stopping {
                inner: body_reader,
                stop,
            },
            left: expected_left,
        };

        let mut stream_err: Option<std::io::Error> = None;
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    hasher.update(&buf[..n]);
                    w.write_all(&buf[..n]).map_err(|e| Error::io_at(dest, e))?;
                    written += n as u64;
                    if checkpointable && written < pinned && written - saved >= resume::INTERVAL {
                        source.save(w, &hasher, written, etag.as_deref())?;
                        saved = written;
                    }
                    if written > reported {
                        let delta = written - reported;
                        reported = written;
                        on_bytes(delta);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    stream_err = Some(e);
                    break;
                }
            }
        }

        if stream_err.is_none() && written < pinned {
            stream_err = Some(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                format!("download ended early after {written} of {pinned} bytes"),
            ));
        }

        match stream_err {
            None => {
                let sha = broscribe_core::schema::hex(&hasher.clone().finalize());
                if sha.eq_ignore_ascii_case(&source.pin.sha256) {
                    source.save(w, &hasher, written, None)?;
                }
                finish(file.take().expect("partial file opened"), dest)?;
                return Ok((written, sha));
            }
            Some(err) => {
                if written > saved
                    && written < pinned
                    && checkpointable
                    && err.kind() != std::io::ErrorKind::InvalidData
                    && !stop.cancel.is_some_and(|c| c())
                {
                    source.save(w, &hasher, written, etag.as_deref())?;
                    saved = written;
                }
                if written > 0
                    && written < pinned
                    && retries < MAX_RESUME_RETRIES
                    && is_transient_read_error(&err)
                    && stop.check().is_ok()
                    && !stop.remaining().is_zero()
                {
                    retries += 1;
                    let backoff = RESUME_BASE_BACKOFF.saturating_mul(retries as u32);
                    sleep_with_stop(backoff, stop).map_err(|e| Error::io(context(), e))?;
                    continue;
                }
                return Err(Error::io(context(), err));
            }
        }
    }
}

fn reserved_staging_name(top: &str) -> bool {
    [
        MODEL_PARTIAL_RECORD,
        PARTIAL_DIR,
        VERIFIED_MARKER,
        resume::DIR,
    ]
    .iter()
    .any(|reserved| top.eq_ignore_ascii_case(reserved))
}

/// Extracts the regular files of a `.tar.bz2` into `dest`, hashing
/// each file and checking `stop` before every entry and read; other entry
/// types are skipped and paths that could leave `dest` are refused.
fn extract_tar_bz2(
    input: &File,
    name: &str,
    dest: &Path,
    downloads: &PinnedDirectory,
    stop: Stop<'_>,
    entries: &mut ModelPartialEntries,
) -> Result<Vec<InstalledFile>> {
    let file = Stopping { inner: input, stop };
    let decoder = bzip2::read::MultiBzDecoder::new(BufReader::new(file));
    let mut tar = tar::Archive::new(decoder);
    let context = || format!("extracting {name}");
    let bad = |msg: String| Error::Io {
        context: context(),
        source: std::io::Error::new(std::io::ErrorKind::InvalidData, msg),
    };
    let mut out = Vec::new();
    for item in tar.entries().map_err(|e| Error::io(context(), e))? {
        stop.check().map_err(|e| Error::io(context(), e))?;
        let mut item = item.map_err(|e| Error::io(context(), e))?;
        // Folders come from the files inside them. An empty folder would
        // outlive the install's file list.
        let kind = item.header().entry_type();
        if !kind.is_file() {
            continue;
        }
        let rel = item
            .path()
            .map_err(|e| Error::io(context(), e))?
            .into_owned();
        let parts: Vec<&str> = rel
            .components()
            .filter(|c| !matches!(c, Component::CurDir))
            .map(|c| match c {
                Component::Normal(s) => s.to_str(),
                _ => None,
            })
            .collect::<Option<_>>()
            .ok_or_else(|| bad(format!("unsafe path {}", rel.display())))?;
        if parts.is_empty() {
            continue;
        }
        if reserved_staging_name(parts[0]) {
            return Err(bad(format!(
                "reserved model download path {}",
                rel.display()
            )));
        }
        let name = parts.join("/");
        if !safe_model_path(&name) {
            return Err(bad(format!("unsafe path {}", rel.display())));
        }
        downloads.check().map_err(|e| Error::io(context(), e))?;
        let target = reserve_destination(dest, &name, entries)?;
        if let Some(parent) = target.parent() {
            create_dir_durable(parent)?;
        }
        let mut w = create(&target)?;
        let reader = Stopping {
            inner: &mut item,
            stop,
        };
        let (bytes, sha256) =
            copy_hashing(reader, &mut w, |_| {}).map_err(|e| Error::io(context(), e))?;
        finish(w, &target)?;
        out.push(InstalledFile {
            path: name,
            bytes,
            sha256,
        });
        #[cfg(test)]
        tests::entry_extracted();
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::{Registry, Role};
    use std::cell::RefCell;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;

    thread_local! {
        /// Runs after each archive file is extracted on this thread: the
        /// barrier of the unpacking cancellation test.
        static ON_ENTRY: RefCell<Option<Box<dyn FnMut()>>> = const { RefCell::new(None) };
        static BEFORE_PUBLISH: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) };
    }

    fn raised(flag: &Arc<AtomicBool>) -> Arc<dyn Fn() -> bool + Send + Sync> {
        let flag = Arc::clone(flag);
        Arc::new(move || flag.load(Ordering::Acquire))
    }

    pub(super) fn install_boundary() {
        if let Some(hook) = BEFORE_PUBLISH.take() {
            hook();
        }
    }

    pub(super) fn entry_extracted() {
        ON_ENTRY.with_borrow_mut(|hook| {
            if let Some(hook) = hook {
                hook();
            }
        });
    }

    fn entry(id: &str, files: Vec<ModelFile>) -> ModelEntry {
        ModelEntry {
            id: id.into(),
            display_name: None,
            roles: Vec::new(),
            runtime: "onnx".into(),
            files,
            platforms: Vec::new(),
            languages: vec!["*".into()],
            license: "MIT".into(),
            license_verified: true,
            accepts_hotwords: false,
            params: toml::Table::new(),
            live_model: None,
            runtime_label: None,
            accuracy: None,
            speed: None,
            language_scores: std::collections::BTreeMap::new(),
            score_proxy_note: None,
        }
    }

    fn plain(name: &str, bytes: &[u8]) -> ModelFile {
        ModelFile {
            url: format!("https://models.invalid/files/{name}"),
            sha256: broscribe_core::schema::hex(&<sha2::Sha256 as sha2::Digest>::digest(bytes)),
            bytes: bytes.len() as u64,
            previous_archive_sha256: Vec::new(),
            archive: false,
            path_in_archive_root: None,
        }
    }

    fn tar_bz2(root: &str, files: &[(&str, &[u8])]) -> Vec<u8> {
        let enc = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::default());
        let mut b = tar::Builder::new(enc);
        for (name, data) in files {
            let mut h = tar::Header::new_gnu();
            h.set_size(data.len() as u64);
            h.set_mode(0o644);
            h.set_cksum();
            b.append_data(&mut h, format!("{root}/{name}"), *data)
                .unwrap();
        }
        b.into_inner().unwrap().finish().unwrap()
    }

    fn opts(mirror: &Path) -> PullOptions {
        PullOptions {
            mirror: Some(mirror.to_path_buf()),
            ..PullOptions::default()
        }
    }

    /// No OS roots: only mirror and loopback `http://` files can install.
    fn x() -> ExecutionContext {
        crate::execution::test_context().1
    }

    #[test]
    fn interrupted_model_pull_cleanup_uses_the_written_file_list() {
        let mirror = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let archive = tar_bz2(
            "synthetic",
            &[("nested/tiny.onnx", b"synthetic"), ("later.onnx", b"later")],
        );
        let mut file = plain("synthetic.tar.bz2", &archive);
        file.archive = true;
        std::fs::write(mirror.path().join(file.file_name()), &archive).unwrap();
        let model = entry("tiny-1.0", vec![file]);
        ON_ENTRY.replace(Some(Box::new(|| {
            panic!("simulated interruption during extraction")
        })));
        let crash = std::panic::catch_unwind(|| {
            pull(
                &model,
                data.path(),
                &opts(mirror.path()),
                &mut |_, _| {},
                &x(),
            )
        });
        ON_ENTRY.replace(None);
        assert!(crash.is_err());
        let partial = ModelStore::new(data.path())
            .model_dir(&model.id)
            .unwrap()
            .join(PARTIAL_DIR);
        assert!(partial.join("synthetic/nested/tiny.onnx").is_file());
        assert!(partial.join(MODEL_PARTIAL_RECORD).is_file());
        let kept = partial.join("synthetic/nested/personal.txt");
        std::fs::write(&kept, "synthetic user file").unwrap();
        let cleanup = broscribe_platform::profile_cleanup::clean(
            data.path(),
            "data",
            true,
            &[],
            cfg!(windows),
        )
        .unwrap();
        assert_eq!(cleanup.kept, vec![kept.clone()]);
        assert!(!partial.join("synthetic/nested/tiny.onnx").exists());
        assert!(!partial.join("synthetic.tar.bz2").exists());
        assert_eq!(
            std::fs::read_to_string(kept).unwrap(),
            "synthetic user file"
        );
    }

    #[test]
    fn pull_never_reads_past_the_pinned_size() {
        let mirror = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let mut grown = b"tiny model".to_vec();
        grown.extend(std::iter::repeat_n(b'!', 1 << 20));
        std::fs::write(mirror.path().join("tiny.onnx"), &grown).unwrap();
        let e = entry("tiny", vec![plain("tiny.onnx", b"tiny model")]);
        let mut most = 0;
        let err = pull(
            &e,
            data.path(),
            &opts(mirror.path()),
            &mut |done, _| most = most.max(done),
            &x(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("pinned"), "{err}");
        assert!(most <= e.total_bytes(), "read {most} bytes past the pin");
        let store = ModelStore::new(data.path());
        assert_eq!(store.doctor(&e, false).unwrap(), Health::Missing);
        assert!(!store.model_dir("tiny").unwrap().join(PARTIAL_DIR).exists());
    }

    #[test]
    fn pull_stops_when_cancelled_or_past_its_deadline() {
        let mirror = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        std::fs::write(mirror.path().join("tiny.onnx"), b"tiny model").unwrap();
        let e = entry("tiny", vec![plain("tiny.onnx", b"tiny model")]);
        let store = ModelStore::new(data.path());

        let cancel = Arc::new(AtomicBool::new(true));
        let cancelled = PullOptions {
            cancel: Some(raised(&cancel)),
            ..opts(mirror.path())
        };
        let err = pull(&e, data.path(), &cancelled, &mut |_, _| {}, &x()).unwrap_err();
        assert!(err.to_string().contains("cancelled"), "{err}");
        assert_eq!(store.doctor(&e, false).unwrap(), Health::Missing);

        let late = PullOptions {
            deadline: Duration::ZERO,
            ..opts(mirror.path())
        };
        let err = pull(&e, data.path(), &late, &mut |_, _| {}, &x()).unwrap_err();
        assert!(err.to_string().contains("deadline"), "{err}");
        assert_eq!(store.doctor(&e, false).unwrap(), Health::Missing);
        assert!(!store.model_dir("tiny").unwrap().join(PARTIAL_DIR).exists());

        cancel.store(false, Ordering::Release);
        assert_eq!(
            pull(&e, data.path(), &cancelled, &mut |_, _| {}, &x()).unwrap(),
            PullOutcome::Installed
        );
    }

    struct MockServer {
        url: String,
        addr: std::net::SocketAddr,
        shutdown: Arc<AtomicBool>,
        accepted: Arc<AtomicBool>,
        wrote_body: Arc<AtomicBool>,
        release: Option<std::sync::mpsc::Sender<()>>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl Drop for MockServer {
        fn drop(&mut self) {
            self.shutdown.store(true, Ordering::SeqCst);
            if let Some(tx) = self.release.take() {
                let _ = tx.send(());
            }
            if !self.accepted.load(Ordering::SeqCst) {
                let _ = std::net::TcpStream::connect(self.addr);
            }
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    /// A loopback server answering one request with `head` then `body`,
    /// then holding the connection open until dropped or `hold` elapses.
    fn serve(head: String, body: Vec<u8>, hold: Duration) -> MockServer {
        use std::io::{BufRead, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let port = addr.port();
        let shutdown = Arc::new(AtomicBool::new(false));
        let accepted = Arc::new(AtomicBool::new(false));
        let wrote_body = Arc::new(AtomicBool::new(false));
        let thread_shutdown = Arc::clone(&shutdown);
        let thread_accepted = Arc::clone(&accepted);
        let thread_wrote_body = Arc::clone(&wrote_body);
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let thread = std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            thread_accepted.store(true, Ordering::SeqCst);
            if thread_shutdown.load(Ordering::SeqCst) {
                return;
            }
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
            let Ok(cloned) = stream.try_clone() else {
                return;
            };
            let mut reader = BufReader::new(cloned);
            let mut line = String::new();
            while reader.read_line(&mut line).is_ok_and(|n| n > 0) && line != "\r\n" {
                line.clear();
            }
            if thread_shutdown.load(Ordering::SeqCst) {
                return;
            }
            let mut response = Vec::with_capacity(head.len() + body.len());
            response.extend_from_slice(head.as_bytes());
            response.extend_from_slice(&body);
            let _ = stream.set_nodelay(true);
            if stream.write_all(&response).is_ok() && stream.flush().is_ok() {
                thread_wrote_body.store(true, Ordering::SeqCst);
            }
            if !hold.is_zero() && !thread_shutdown.load(Ordering::SeqCst) {
                let _ = rx.recv_timeout(hold);
            }
        });
        MockServer {
            url: format!("http://127.0.0.1:{port}/files/tiny.onnx"),
            addr,
            shutdown,
            accepted,
            wrote_body,
            release: Some(tx),
            thread: Some(thread),
        }
    }

    #[test]
    fn download_refuses_an_announced_size_above_the_pin() {
        let data = tempfile::tempdir().unwrap();
        let mut f = plain("tiny.onnx", b"tiny model");
        let server = serve(
            "HTTP/1.1 200 OK\r\nContent-Length: 1048576\r\nConnection: close\r\n\r\n".into(),
            vec![0; 1 << 20],
            Duration::ZERO,
        );
        f.url = server.url.clone();
        let e = entry("tiny", vec![f]);
        let mut most = 0;
        let err = pull(
            &e,
            data.path(),
            &PullOptions::default(),
            &mut |done, _| most = most.max(done),
            &x(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("pinned"), "{err}");
        assert_eq!(most, 0, "nothing of an oversized reply is read");
    }

    #[test]
    fn a_stalled_download_ends_at_the_total_deadline() {
        let data = tempfile::tempdir().unwrap();
        let mut f = plain("tiny.onnx", b"tiny model");
        // Headers and part of the body, then silence well inside the
        // per-read timeout.
        let server = serve(
            "HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\n".into(),
            b"tiny".to_vec(),
            Duration::from_secs(20),
        );
        f.url = server.url.clone();
        let e = entry("tiny", vec![f]);
        let started = Instant::now();
        let opts = PullOptions {
            deadline: Duration::from_millis(400),
            ..PullOptions::default()
        };
        let mut received = 0u64;
        let err = pull(
            &e,
            data.path(),
            &opts,
            &mut |done, _| received = received.max(done),
            &x(),
        )
        .unwrap_err();
        assert!(
            server.wrote_body.load(Ordering::SeqCst),
            "server never wrote its partial body before the deadline: {err}"
        );
        assert_eq!(
            received, 4,
            "client should receive the 4 partial bytes before stalling: {err}"
        );
        assert!(
            matches!(
                &err,
                Error::Io { source, .. }
                    if source.kind() == std::io::ErrorKind::TimedOut
                        || matches!(
                            source
                                .get_ref()
                                .and_then(|e| e.downcast_ref::<ureq::Error>()),
                            Some(ureq::Error::Timeout(_))
                        )
            ),
            "expected timeout error, got: {err:?}"
        );
        assert!(started.elapsed() < Duration::from_secs(10), "{err}");
        let store = ModelStore::new(data.path());
        assert_eq!(store.doctor(&e, false).unwrap(), Health::Missing);
        assert!(!store.model_dir("tiny").unwrap().join(PARTIAL_DIR).exists());
    }

    fn archive_entry(mirror: &Path, archive: &[u8]) -> ModelEntry {
        let mut file = plain("synthetic.tar.bz2", archive);
        file.archive = true;
        std::fs::write(mirror.join(file.file_name()), archive).unwrap();
        entry("tiny", vec![file])
    }

    #[test]
    fn audit_rejects_duplicate_archive_destinations() {
        let data = tempfile::tempdir().unwrap();
        let mirror = tempfile::tempdir().unwrap();
        let archive = tar_bz2("synthetic", &[("w.onnx", b"old"), ("w.onnx", b"new")]);
        let model = archive_entry(mirror.path(), &archive);
        let result = pull(
            &model,
            data.path(),
            &opts(mirror.path()),
            &mut |_, _| {},
            &x(),
        );
        assert!(
            result.is_err(),
            "duplicate archive paths published: {result:?}"
        );
        assert_eq!(
            ModelStore::new(data.path()).doctor(&model, true).unwrap(),
            Health::Missing
        );
    }

    #[test]
    fn audit_missing_plain_inventory_needs_repair() {
        let data = tempfile::tempdir().unwrap();
        let mirror = tempfile::tempdir().unwrap();
        std::fs::write(mirror.path().join("w.onnx"), b"tiny").unwrap();
        let model = entry("tiny", vec![plain("w.onnx", b"tiny")]);
        let options = opts(mirror.path());
        pull(&model, data.path(), &options, &mut |_, _| {}, &x()).unwrap();
        let store = ModelStore::new(data.path());
        let mut marker = store.read_marker(&model.id).unwrap().unwrap();
        marker.files.clear();
        store.mark_verified(&marker).unwrap();
        std::fs::remove_file(store.model_dir(&model.id).unwrap().join("w.onnx")).unwrap();
        for rehash in [false, true] {
            assert!(matches!(
                store.doctor(&model, rehash).unwrap(),
                Health::Corrupt { .. }
            ));
        }
        assert_eq!(
            pull(&model, data.path(), &options, &mut |_, _| {}, &x()).unwrap(),
            PullOutcome::Installed
        );
    }

    #[test]
    fn audit_archive_inventory_requires_runtime_files() {
        let data = tempfile::tempdir().unwrap();
        let mirror = tempfile::tempdir().unwrap();
        let archive = tar_bz2(
            "synthetic",
            &[("model.onnx", b"model"), ("README", b"notes")],
        );
        let mut model = archive_entry(mirror.path(), &archive);
        model.roles = vec![Role::Diarization];
        model.files[0].path_in_archive_root = Some("synthetic".into());
        pull(
            &model,
            data.path(),
            &opts(mirror.path()),
            &mut |_, _| {},
            &x(),
        )
        .unwrap();
        let store = ModelStore::new(data.path());
        let intact = store.read_marker(&model.id).unwrap().unwrap();
        for files in [
            vec![],
            vec![intact.files[1].clone()],
            vec![intact.files[0].clone(); 2],
        ] {
            store
                .mark_verified(&VerifiedMarker {
                    files,
                    ..intact.clone()
                })
                .unwrap();
            assert!(matches!(
                store.doctor(&model, true).unwrap(),
                Health::Corrupt { .. }
            ));
        }
    }

    #[test]
    fn audit_interrupted_reinstall_keeps_the_previous_model_available() {
        let data = tempfile::tempdir().unwrap();
        let mirror = tempfile::tempdir().unwrap();
        let path = mirror.path().join("w.onnx");
        let old = entry("tiny", vec![plain("w.onnx", b"old")]);
        let new = entry("tiny", vec![plain("w.onnx", b"new")]);
        let options = opts(mirror.path());
        std::fs::write(&path, b"old").unwrap();
        pull(&old, data.path(), &options, &mut |_, _| {}, &x()).unwrap();
        std::fs::write(&path, b"new").unwrap();
        BEFORE_PUBLISH.replace(Some(Box::new(|| panic!("interrupted before publication"))));
        let interrupted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            pull(&new, data.path(), &options, &mut |_, _| {}, &x())
        }));
        assert!(interrupted.is_err());

        let store = ModelStore::new(data.path());
        assert!(!store.root().join(&old.id).exists());
        assert_eq!(store.resume_bytes(&new), (0, 3));
        assert_eq!(store.doctor(&old, true).unwrap(), Health::Installed);
        assert_eq!(
            std::fs::read(store.content_dir(&old).unwrap().join("w.onnx")).unwrap(),
            b"old"
        );
        assert_eq!(
            pull(&old, data.path(), &options, &mut |_, _| {}, &x()).unwrap(),
            PullOutcome::AlreadyInstalled
        );
        assert_eq!(
            pull(&new, data.path(), &options, &mut |_, _| {}, &x()).unwrap(),
            PullOutcome::Installed
        );
        assert_eq!(store.doctor(&new, true).unwrap(), Health::Installed);
        assert!(!store.previous_dir(&old.id).exists());
    }

    #[test]
    fn a_root_file_named_like_the_archive_is_not_the_downloads() {
        let data = tempfile::tempdir().unwrap();
        let mirror = tempfile::tempdir().unwrap();
        let model = archive_entry(mirror.path(), &tar_bz2("synthetic", &[("w.onnx", b"w")]));
        let dir = ModelStore::new(data.path()).model_dir(&model.id).unwrap();
        let unknown = dir.join("synthetic.tar.bz2");
        let error = pull(
            &model,
            data.path(),
            &opts(mirror.path()),
            &mut |_, _| std::fs::write(&unknown, b"keep").unwrap(),
            &x(),
        )
        .unwrap_err();
        assert_eq!(error.code(), "model_cache_has_other_files");
        assert_eq!(std::fs::read(&unknown).unwrap(), b"keep");
    }

    #[test]
    fn a_failed_retry_after_an_interrupted_install_can_still_recover() {
        let data = tempfile::tempdir().unwrap();
        let mirror = tempfile::tempdir().unwrap();
        let archive = tar_bz2("synthetic", &[("w.onnx", b"w")]);
        let model = archive_entry(mirror.path(), &archive);
        let dir = ModelStore::new(data.path()).model_dir(&model.id).unwrap();
        // Install moved the payload out of staging, then stopped before the marker.
        let partial = dir.join(PARTIAL_DIR);
        std::fs::create_dir_all(dir.join("synthetic")).unwrap();
        std::fs::create_dir_all(&partial).unwrap();
        std::fs::write(dir.join("synthetic/w.onnx"), b"w").unwrap();
        ModelPartialEntries {
            id: model.id.clone(),
            files: vec!["synthetic/w.onnx".into()],
            dirs: Vec::new(),
            sources: vec!["synthetic.tar.bz2".into()],
            moved: vec!["synthetic".into()],
        }
        .save(&partial)
        .unwrap();
        let mut damaged = archive.clone();
        damaged[0] ^= 1;
        std::fs::write(mirror.path().join("synthetic.tar.bz2"), &damaged).unwrap();
        let options = opts(mirror.path());
        pull(&model, data.path(), &options, &mut |_, _| {}, &x()).unwrap_err();
        std::fs::write(mirror.path().join("synthetic.tar.bz2"), &archive).unwrap();
        assert_eq!(
            pull(&model, data.path(), &options, &mut |_, _| {}, &x()).unwrap(),
            PullOutcome::Installed
        );
    }

    #[test]
    fn an_interrupted_download_keeps_root_files_it_never_installed() {
        let mirror = tempfile::tempdir().unwrap();
        let archive = tar_bz2("synthetic", &[("w.onnx", b"w")]);
        let model = archive_entry(mirror.path(), &archive);
        // A v0.1.0 record with the archive among the files, and a current
        // record whose staged file still sits in `.partial`.
        let records = [
            r#"{"id":"tiny","files":["synthetic.tar.bz2","synthetic/w.onnx"],"dirs":[]}"#,
            r#"{"id":"tiny","files":["synthetic/w.onnx"],"dirs":[],"sources":["synthetic.tar.bz2"]}"#,
        ];
        for record in records {
            for remove in [false, true] {
                let data = tempfile::tempdir().unwrap();
                let store = ModelStore::new(data.path());
                let dir = store.model_dir(&model.id).unwrap();
                let partial = dir.join(PARTIAL_DIR);
                std::fs::create_dir_all(partial.join("synthetic")).unwrap();
                std::fs::create_dir_all(dir.join("synthetic")).unwrap();
                std::fs::write(partial.join("synthetic/w.onnx"), b"w").unwrap();
                std::fs::write(partial.join(MODEL_PARTIAL_RECORD), record).unwrap();
                let kept = ["synthetic.tar.bz2", "synthetic/w.onnx"].map(|name| dir.join(name));
                for path in &kept {
                    std::fs::write(path, b"keep").unwrap();
                }
                if remove {
                    let lock = store.lock_for_id_removal(&model.id).unwrap().unwrap();
                    store.remove_id_files(&model.id).unwrap();
                    drop(lock);
                    assert!(!partial.join("synthetic/w.onnx").exists());
                } else {
                    let error = pull(
                        &model,
                        data.path(),
                        &opts(mirror.path()),
                        &mut |_, _| {},
                        &x(),
                    )
                    .unwrap_err();
                    assert_eq!(error.code(), "model_cache_has_other_files");
                }
                for path in &kept {
                    assert_eq!(
                        std::fs::read(path).unwrap(),
                        b"keep",
                        "{record} {}",
                        path.display()
                    );
                }
            }
        }
    }

    #[test]
    fn a_root_file_restored_before_its_staged_copy_moved_is_kept() {
        let mirror = tempfile::tempdir().unwrap();
        let model = archive_entry(mirror.path(), &tar_bz2("synthetic", &[("w.onnx", b"w")]));
        // Install recorded the entry, then stopped before renaming it. Or an
        // interrupted removal deleted the staged copy of an unrecorded entry.
        for (recorded, remove) in [(true, false), (true, true), (false, false), (false, true)] {
            let data = tempfile::tempdir().unwrap();
            let store = ModelStore::new(data.path());
            let dir = store.model_dir(&model.id).unwrap();
            let partial = dir.join(PARTIAL_DIR);
            std::fs::create_dir_all(&partial).unwrap();
            std::fs::create_dir_all(dir.join("synthetic")).unwrap();
            if recorded {
                std::fs::create_dir_all(partial.join("synthetic")).unwrap();
                std::fs::write(partial.join("synthetic/w.onnx"), b"w").unwrap();
            }
            ModelPartialEntries {
                id: model.id.clone(),
                files: vec!["synthetic/w.onnx".into()],
                dirs: Vec::new(),
                sources: vec!["synthetic.tar.bz2".into()],
                moved: if recorded {
                    vec!["synthetic".into()]
                } else {
                    Vec::new()
                },
            }
            .save(&partial)
            .unwrap();
            let restored = dir.join("synthetic/w.onnx");
            std::fs::write(&restored, b"keep").unwrap();
            if remove {
                let lock = store.lock_for_id_removal(&model.id).unwrap().unwrap();
                store.remove_id_files(&model.id).unwrap();
                drop(lock);
            } else {
                let error = pull(
                    &model,
                    data.path(),
                    &opts(mirror.path()),
                    &mut |_, _| {},
                    &x(),
                )
                .unwrap_err();
                assert_eq!(error.code(), "model_cache_has_other_files");
            }
            assert_eq!(std::fs::read(&restored).unwrap(), b"keep");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_install_rename_never_lets_cleanup_claim_a_restored_file() {
        use std::os::unix::fs::PermissionsExt as _;
        // Root ignores folder permissions, so the failed rename can't be staged.
        let probe = tempfile::tempdir().unwrap();
        std::fs::set_permissions(probe.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
        let writable = std::fs::write(probe.path().join(".write-probe"), b"").is_ok();
        std::fs::set_permissions(probe.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        if writable {
            return;
        }
        let mirror = tempfile::tempdir().unwrap();
        let model = archive_entry(mirror.path(), &tar_bz2("synthetic", &[("w.onnx", b"w")]));
        for operation in ["retry", "remove", "data"] {
            let data = tempfile::tempdir().unwrap();
            let store = ModelStore::new(data.path());
            let dir = store.model_dir(&model.id).unwrap();
            let mode = |mode| {
                std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(mode)).unwrap()
            };
            // The model folder turns read-only once the download has
            // finished, so install's rename out of staging fails.
            let total = model.total_bytes();
            let error = pull(
                &model,
                data.path(),
                &opts(mirror.path()),
                &mut |done, _| {
                    if done == total {
                        mode(0o555);
                    }
                },
                &x(),
            )
            .unwrap_err();
            mode(0o755);
            assert_ne!(error.code(), "model_cache_has_other_files");
            let partial = dir.join(PARTIAL_DIR);
            assert!(partial.join("synthetic/w.onnx").is_file());
            let record: ModelPartialEntries =
                serde_json::from_slice(&std::fs::read(partial.join(MODEL_PARTIAL_RECORD)).unwrap())
                    .unwrap();
            assert!(record.moved.is_empty());
            let restored = dir.join("synthetic/w.onnx");
            std::fs::create_dir_all(restored.parent().unwrap()).unwrap();
            std::fs::write(&restored, b"keep").unwrap();
            match operation {
                "retry" => {
                    let error = pull(
                        &model,
                        data.path(),
                        &opts(mirror.path()),
                        &mut |_, _| {},
                        &x(),
                    )
                    .unwrap_err();
                    assert_eq!(error.code(), "model_cache_has_other_files");
                }
                "remove" => {
                    let lock = store.lock_for_id_removal(&model.id).unwrap().unwrap();
                    store.remove_id_files(&model.id).unwrap();
                    drop(lock);
                }
                _ => {
                    broscribe_platform::profile_cleanup::clean(
                        data.path(),
                        "data",
                        true,
                        &[],
                        false,
                    )
                    .unwrap();
                }
            }
            assert_eq!(std::fs::read(&restored).unwrap(), b"keep", "{operation}");
        }
    }

    #[test]
    fn a_user_file_named_like_a_model_file_is_never_the_downloads() {
        let data = tempfile::tempdir().unwrap();
        let mirror = tempfile::tempdir().unwrap();
        let name = "weights.onnx";
        let model = entry("tiny", vec![plain(name, b"model")]);
        let store = ModelStore::new(data.path());
        let dir = store.model_dir(&model.id).unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        let mine = dir.join(name);
        std::fs::write(&mine, b"mine").unwrap();
        // Nothing BroScribe installed is there to remove.
        assert!(store.lock_for_id_removal(&model.id).unwrap().is_none());
        assert!(!store.remove_id_files(&model.id).unwrap());
        // A download refuses before fetching anything.
        let options = opts(mirror.path());
        std::fs::write(mirror.path().join(name), b"model").unwrap();
        let error = pull(&model, data.path(), &options, &mut |_, _| {}, &x()).unwrap_err();
        assert_eq!(error.code(), "model_cache_has_other_files");
        assert_eq!(std::fs::read(&mine).unwrap(), b"mine");
        // The same file appearing during a download that fails its checksum.
        std::fs::remove_file(&mine).unwrap();
        std::fs::write(mirror.path().join(name), b"bad!!").unwrap();
        let error = pull(
            &model,
            data.path(),
            &options,
            &mut |_, _| {
                let _ = std::fs::write(&mine, b"mine");
            },
            &x(),
        )
        .unwrap_err();
        assert!(error.to_string().contains("SHA-256 mismatch"), "{error}");
        assert_eq!(std::fs::read(&mine).unwrap(), b"mine");
    }

    #[test]
    fn staged_names_in_the_install_marker_do_not_own_staging() {
        let data = tempfile::tempdir().unwrap();
        let mirror = tempfile::tempdir().unwrap();
        let name = "weights.onnx";
        std::fs::write(mirror.path().join(name), b"model").unwrap();
        let model = entry("tiny", vec![plain(name, b"model")]);
        pull(
            &model,
            data.path(),
            &opts(mirror.path()),
            &mut |_, _| {},
            &x(),
        )
        .unwrap();
        let store = ModelStore::new(data.path());
        let mine = store
            .model_dir(&model.id)
            .unwrap()
            .join(PARTIAL_DIR)
            .join(name);
        std::fs::create_dir_all(mine.parent().unwrap()).unwrap();
        std::fs::write(&mine, b"mine").unwrap();
        let lock = store.lock_for_id_removal(&model.id).unwrap().unwrap();
        assert!(store.remove_id_files(&model.id).unwrap());
        drop(lock);
        assert_eq!(std::fs::read(&mine).unwrap(), b"mine");
    }

    #[test]
    fn an_empty_folder_in_an_archive_does_not_block_a_later_download() {
        let data = tempfile::tempdir().unwrap();
        let mirror = tempfile::tempdir().unwrap();
        let enc = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::default());
        let mut builder = tar::Builder::new(enc);
        let mut folder = tar::Header::new_gnu();
        folder.set_entry_type(tar::EntryType::Directory);
        folder.set_size(0);
        folder.set_mode(0o755);
        folder.set_cksum();
        builder
            .append_data(&mut folder, "synthetic/empty/", std::io::empty())
            .unwrap();
        let mut file = tar::Header::new_gnu();
        file.set_size(1);
        file.set_mode(0o644);
        file.set_cksum();
        builder
            .append_data(&mut file, "synthetic/w.onnx", &b"w"[..])
            .unwrap();
        let archive = builder.into_inner().unwrap().finish().unwrap();
        let model = archive_entry(mirror.path(), &archive);
        let store = ModelStore::new(data.path());
        let dir = store.model_dir(&model.id).unwrap();
        let options = opts(mirror.path());
        pull(&model, data.path(), &options, &mut |_, _| {}, &x()).unwrap();
        assert!(dir.join("synthetic/w.onnx").is_file());
        assert!(!dir.join("synthetic/empty").exists());
        let lock = store.lock_for_id_removal(&model.id).unwrap().unwrap();
        assert!(store.remove_id_files(&model.id).unwrap());
        drop(lock);
        assert_eq!(
            pull(&model, data.path(), &options, &mut |_, _| {}, &x()).unwrap(),
            PullOutcome::Installed
        );
    }

    #[test]
    fn finder_and_explorer_files_do_not_block_an_update() {
        let data = tempfile::tempdir().unwrap();
        let mirror = tempfile::tempdir().unwrap();
        let name = "weights.onnx";
        std::fs::write(mirror.path().join(name), b"earlier").unwrap();
        let options = opts(mirror.path());
        pull(
            &entry("tiny", vec![plain(name, b"earlier")]),
            data.path(),
            &options,
            &mut |_, _| {},
            &x(),
        )
        .unwrap();
        let dir = ModelStore::new(data.path()).model_dir("tiny").unwrap();
        for metadata in [".DS_Store", "._weights.onnx", "Thumbs.db", "desktop.ini"] {
            std::fs::write(dir.join(metadata), b"metadata").unwrap();
        }
        std::fs::write(mirror.path().join(name), b"new").unwrap();
        let update = entry("tiny", vec![plain(name, b"new")]);
        assert_eq!(
            pull(&update, data.path(), &options, &mut |_, _| {}, &x()).unwrap(),
            PullOutcome::Installed
        );
        assert_eq!(std::fs::read(dir.join(name)).unwrap(), b"new");
        assert!(!dir.join(".DS_Store").exists());
    }

    #[test]
    fn redownload_keeps_unrelated_files_left_by_removal() {
        let data = tempfile::tempdir().unwrap();
        let mirror = tempfile::tempdir().unwrap();
        let bytes = b"model";
        std::fs::write(mirror.path().join("weights.onnx"), bytes).unwrap();
        let entry = entry("tiny", vec![plain("weights.onnx", bytes)]);
        let store = ModelStore::new(data.path());
        let dir = store.model_dir(&entry.id).unwrap();
        for relative in ["notes.txt", ".partial/notes.txt"] {
            let options = opts(mirror.path());
            assert_eq!(
                pull(&entry, data.path(), &options, &mut |_, _| {}, &x()).unwrap(),
                PullOutcome::Installed
            );
            let unknown = dir.join(relative);
            std::fs::create_dir_all(unknown.parent().unwrap()).unwrap();
            std::fs::write(&unknown, b"keep").unwrap();
            let lock = store.lock_for_id_removal(&entry.id).unwrap().unwrap();
            assert!(store.remove_id_files(&entry.id).unwrap());
            drop(lock);
            let error = pull(&entry, data.path(), &options, &mut |_, _| {}, &x()).unwrap_err();
            assert_eq!(error.code(), "model_cache_has_other_files");
            assert!(error.to_string().contains("notes.txt"));
            assert_eq!(std::fs::read(&unknown).unwrap(), b"keep");
            assert!(!store.is_installed(&entry.id));
            std::fs::remove_file(unknown).unwrap();
        }
        assert_eq!(
            pull(
                &entry,
                data.path(),
                &opts(mirror.path()),
                &mut |_, _| {},
                &x()
            )
            .unwrap(),
            PullOutcome::Installed
        );
    }

    #[test]
    fn an_unrelated_file_added_during_a_pull_preserves_the_previous_install() {
        let data = tempfile::tempdir().unwrap();
        let mirror = tempfile::tempdir().unwrap();
        let old = b"earlier model";
        let new = b"new model";
        let name = "weights.onnx";
        let prior = entry("tiny", vec![plain(name, old)]);
        std::fs::write(mirror.path().join(name), old).unwrap();
        let options = opts(mirror.path());
        pull(&prior, data.path(), &options, &mut |_, _| {}, &x()).unwrap();
        let replacement = entry("tiny", vec![plain(name, new)]);
        std::fs::write(mirror.path().join(name), new).unwrap();
        let store = ModelStore::new(data.path());
        let dir = store.model_dir(&prior.id).unwrap();
        let unknown = dir.join("notes.txt");
        let error = pull(
            &replacement,
            data.path(),
            &options,
            &mut |_, _| std::fs::write(&unknown, b"keep").unwrap(),
            &x(),
        )
        .unwrap_err();
        assert_eq!(error.code(), "model_cache_has_other_files");
        assert_eq!(std::fs::read(&unknown).unwrap(), b"keep");
        assert_eq!(std::fs::read(dir.join(name)).unwrap(), old);
        assert_eq!(store.doctor(&prior, true).unwrap(), Health::Installed);
    }

    #[test]
    fn pull_from_mirror_verifies_and_is_idempotent() {
        let mirror = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        std::fs::write(mirror.path().join("tiny.onnx"), b"tiny model").unwrap();
        let archive = tar_bz2("tiny-root", &[("a.txt", b"alpha"), ("sub/b.bin", b"beta")]);
        std::fs::write(mirror.path().join("tiny-extra.tar.bz2"), &archive).unwrap();
        let mut arch = plain("tiny-extra.tar.bz2", &archive);
        arch.archive = true;
        arch.path_in_archive_root = Some("tiny-root".into());
        let mut e = entry("tiny", vec![plain("tiny.onnx", b"tiny model"), arch]);
        e.params.insert("detection".into(), "tiny.onnx".into());
        e.params.insert("threads".into(), 2.into());

        let mut seen = Vec::new();
        let outcome = pull(
            &e,
            data.path(),
            &opts(mirror.path()),
            &mut |d, t| seen.push((d, t)),
            &x(),
        )
        .unwrap();
        assert_eq!(outcome, PullOutcome::Installed);
        assert_eq!(seen.last(), Some(&(e.total_bytes(), e.total_bytes())));

        let store = ModelStore::new(data.path());
        let dir = store.model_dir("tiny").unwrap();
        assert_eq!(std::fs::read(dir.join("tiny.onnx")).unwrap(), b"tiny model");
        assert_eq!(
            std::fs::read(dir.join("tiny-root/sub/b.bin")).unwrap(),
            b"beta"
        );
        assert!(!dir.join("tiny-extra.tar.bz2").exists());
        assert!(!dir.join(PARTIAL_DIR).exists());
        assert_eq!(store.content_dir(&e).unwrap(), dir.join("tiny-root"));
        let marker = store.read_marker("tiny").unwrap().unwrap();
        assert!(marker.matches(&e));
        assert_eq!(marker.files.len(), 3);
        let params: Vec<_> = marker.params.into_iter().collect();
        assert_eq!(params, [("detection".into(), "tiny.onnx".into())]);
        assert_eq!(store.doctor(&e, true).unwrap(), Health::Installed);

        assert_eq!(
            pull(&e, data.path(), &opts(mirror.path()), &mut |_, _| {}, &x()).unwrap(),
            PullOutcome::AlreadyInstalled
        );

        // Same size, different bytes: only a re-hash notices.
        std::fs::write(dir.join("tiny-root/a.txt"), b"ALPHA").unwrap();
        assert_eq!(store.doctor(&e, false).unwrap(), Health::Installed);
        assert!(matches!(
            store.doctor(&e, true).unwrap(),
            Health::Corrupt { .. }
        ));
        std::fs::remove_file(dir.join("tiny.onnx")).unwrap();
        assert!(matches!(
            store.doctor(&e, false).unwrap(),
            Health::Corrupt { .. }
        ));

        // A corrupt install is repaired by pulling again.
        assert_eq!(
            pull(&e, data.path(), &opts(mirror.path()), &mut |_, _| {}, &x()).unwrap(),
            PullOutcome::Installed
        );
        assert_eq!(store.doctor(&e, false).unwrap(), Health::Installed);
        assert_eq!(
            std::fs::read(dir.join("tiny-root/a.txt")).unwrap(),
            b"alpha"
        );
    }

    #[test]
    fn previous_archive_pins_only_apply_to_verified_installs() {
        let mirror = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let store = ModelStore::new(data.path());
        let mut options = opts(mirror.path());
        let old_bytes = tar_bz2("root", &[("extra.onnx", b"old")]);
        let old = archive_entry(mirror.path(), &old_bytes);
        let install = |model: &ModelEntry, options: &PullOptions| {
            pull(model, data.path(), options, &mut |_, _| {}, &x())
        };
        install(&old, &options).unwrap();
        let new_bytes = tar_bz2("root", &[("extra.onnx", b"new")]);
        let mut current = archive_entry(mirror.path(), &new_bytes);
        assert!(matches!(
            store.doctor(&current, false).unwrap(),
            Health::Corrupt { .. }
        ));
        current.files[0]
            .previous_archive_sha256
            .push(old.files[0].sha256.clone());
        assert_eq!(store.doctor(&current, true).unwrap(), Health::Installed);
        assert_eq!(
            install(&current, &options).unwrap(),
            PullOutcome::AlreadyInstalled
        );
        let file = store.model_dir(&old.id).unwrap().join("root/extra.onnx");
        std::fs::write(&file, b"bad").unwrap();
        assert!(matches!(
            store.doctor(&current, true).unwrap(),
            Health::Corrupt { .. }
        ));
        std::fs::write(&file, b"old").unwrap();

        // Even a forced reinstall from an old mirror must match today's pin.
        options.force = true;
        let path = mirror.path().join(old.files[0].file_name());
        std::fs::write(&path, old_bytes).unwrap();
        assert!(install(&current, &options).is_err());
        assert_eq!(store.doctor(&old, true).unwrap(), Health::Installed);
        std::fs::write(&path, new_bytes).unwrap();
        assert_eq!(install(&current, &options).unwrap(), PullOutcome::Installed);
        assert_eq!(store.doctor(&current, true).unwrap(), Health::Installed);
        assert_eq!(std::fs::read(file).unwrap(), b"new");
    }

    #[test]
    fn pull_rejects_a_bad_hash() {
        let mirror = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        std::fs::write(mirror.path().join("tiny.onnx"), b"tampered").unwrap();
        let e = entry("tiny", vec![plain("tiny.onnx", b"tiny model")]);
        let err = pull(&e, data.path(), &opts(mirror.path()), &mut |_, _| {}, &x()).unwrap_err();
        assert!(err.to_string().contains("SHA-256 mismatch"), "{err}");
        let store = ModelStore::new(data.path());
        assert!(!store.is_installed("tiny"));
        assert!(!store.model_dir("tiny").unwrap().join(PARTIAL_DIR).exists());
        assert_eq!(store.doctor(&e, false).unwrap(), Health::Missing);
    }

    #[test]
    fn pinned_change_marks_install_corrupt() {
        let mirror = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        std::fs::write(mirror.path().join("tiny.onnx"), b"v1").unwrap();
        let v1 = entry("tiny", vec![plain("tiny.onnx", b"v1")]);
        pull(&v1, data.path(), &opts(mirror.path()), &mut |_, _| {}, &x()).unwrap();
        let v2 = entry("tiny", vec![plain("tiny.onnx", b"v2")]);
        let store = ModelStore::new(data.path());
        assert!(matches!(
            store.doctor(&v2, false).unwrap(),
            Health::Corrupt { .. }
        ));
    }

    #[test]
    fn unverified_licence_is_refused_without_the_flag() {
        let mirror = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        std::fs::write(mirror.path().join("tiny.onnx"), b"tiny model").unwrap();
        let mut e = entry("tiny", vec![plain("tiny.onnx", b"tiny model")]);
        e.license_verified = false;
        let mut o = opts(mirror.path());
        assert_eq!(
            pull(&e, data.path(), &o, &mut |_, _| {}, &x())
                .unwrap_err()
                .code(),
            "invalid_input"
        );
        assert!(
            !ModelStore::new(data.path())
                .model_dir("tiny")
                .unwrap()
                .exists()
        );
        o.allow_unverified_license = true;
        assert_eq!(
            pull(&e, data.path(), &o, &mut |_, _| {}, &x()).unwrap(),
            PullOutcome::Installed
        );
    }

    #[test]
    fn unsafe_file_names_are_refused() {
        let data = tempfile::tempdir().unwrap();
        let mut f = plain("x.onnx", b"x");
        f.url = "https://models.invalid/.verified".into();
        let err = pull(
            &entry("tiny", vec![f]),
            data.path(),
            &PullOptions::default(),
            &mut |_, _| {},
            &x(),
        )
        .unwrap_err();
        assert_eq!(err.code(), "invalid_input");
    }

    #[test]
    fn https_downloads_need_the_os_trust_store_and_mirrors_do_not() {
        let data = tempfile::tempdir().unwrap();
        let e = entry("tiny", vec![plain("tiny.onnx", b"tiny model")]);
        let err = pull(
            &e,
            data.path(),
            &PullOptions::default(),
            &mut |_, _| {},
            &x(),
        )
        .unwrap_err();
        assert_eq!(err.code(), crate::TRUST_STORE_UNAVAILABLE, "{err}");
        let store = ModelStore::new(data.path());
        assert_eq!(store.doctor(&e, false).unwrap(), Health::Missing);
        assert!(!store.model_dir("tiny").unwrap().join(PARTIAL_DIR).exists());

        let mirror = tempfile::tempdir().unwrap();
        std::fs::write(mirror.path().join("tiny.onnx"), b"tiny model").unwrap();
        assert_eq!(
            pull(&e, data.path(), &opts(mirror.path()), &mut |_, _| {}, &x()).unwrap(),
            PullOutcome::Installed,
            "an offline mirror needs no trust store"
        );
    }

    #[test]
    fn builtin_file_names_are_usable() {
        for m in Registry::builtin().unwrap().models {
            for f in &m.files {
                check_file_name(&m, f).unwrap();
            }
        }
    }

    #[test]
    fn ids_that_could_leave_the_store_are_refused() {
        let mirror = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        std::fs::write(mirror.path().join("tiny.onnx"), b"tiny model").unwrap();
        let abs = data.path().join("victim").display().to_string();
        for id in [abs.as_str(), "", "..", "a/b"] {
            let e = entry(id, vec![plain("tiny.onnx", b"tiny model")]);
            let err =
                pull(&e, data.path(), &opts(mirror.path()), &mut |_, _| {}, &x()).unwrap_err();
            assert_eq!(err.code(), "invalid_input", "{id:?}");
        }
        assert!(std::fs::read_dir(data.path()).unwrap().next().is_none());
    }

    #[test]
    fn concurrent_pulls_of_one_model_are_serialized() {
        let mirror = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let payload = vec![7u8; 4 << 20];
        std::fs::write(mirror.path().join("big.onnx"), &payload).unwrap();
        let archive = tar_bz2("big-root", &[("a.txt", b"alpha"), ("b.bin", &payload)]);
        std::fs::write(mirror.path().join("big.tar.bz2"), &archive).unwrap();
        let mut arch = plain("big.tar.bz2", &archive);
        arch.archive = true;
        arch.path_in_archive_root = Some("big-root".into());
        let e = entry("big", vec![plain("big.onnx", &payload), arch]);

        let execution = x();
        let outcomes: Vec<PullOutcome> = std::thread::scope(|s| {
            let handles: Vec<_> = (0..2)
                .map(|_| {
                    s.spawn(|| {
                        pull(
                            &e,
                            data.path(),
                            &opts(mirror.path()),
                            &mut |_, _| {},
                            &execution,
                        )
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().unwrap().unwrap())
                .collect()
        });
        let mut sorted = outcomes.clone();
        sorted.sort_by_key(|o| *o == PullOutcome::AlreadyInstalled);
        assert_eq!(
            sorted,
            [PullOutcome::Installed, PullOutcome::AlreadyInstalled],
            "{outcomes:?}"
        );
        let store = ModelStore::new(data.path());
        assert_eq!(store.doctor(&e, true).unwrap(), Health::Installed);
        assert!(!store.model_dir("big").unwrap().join(PARTIAL_DIR).exists());
    }

    #[test]
    fn production_pulls_have_a_finite_bounded_deadline() {
        for o in [PullOptions::default(), PullOptions::from_env(false)] {
            assert!(
                o.deadline > Duration::ZERO && o.deadline <= MAX_PULL_DEADLINE,
                "{:?}",
                o.deadline
            );
        }
        let data = tempfile::tempdir().unwrap();
        let unbounded = PullOptions {
            deadline: Duration::MAX,
            ..PullOptions::default()
        };
        let err = pull(
            &entry("tiny", vec![plain("tiny.onnx", b"tiny model")]),
            data.path(),
            &unbounded,
            &mut |_, _| {},
            &x(),
        )
        .unwrap_err();
        assert_eq!(err.code(), "invalid_input", "{err}");
        assert!(std::fs::read_dir(data.path()).unwrap().next().is_none());
    }

    /// While pull A holds the model's lock (parked in its first progress
    /// report), pulls waiting for that lock end when cancelled or at their
    /// deadline, before A is released.
    #[test]
    fn a_pull_waiting_for_the_model_lock_stops_when_cancelled_or_late() {
        let mirror = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        std::fs::write(mirror.path().join("tiny.onnx"), b"tiny model").unwrap();
        let model = entry("tiny", vec![plain("tiny.onnx", b"tiny model")]);
        let execution = x();
        let (model, data_dir, mirror_dir, execution) =
            (&model, data.path(), mirror.path(), &execution);
        let (held_tx, held_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let (done_tx, done_rx) = mpsc::channel();
        std::thread::scope(|s| {
            let a = s.spawn(move || {
                let mut held = Some(held_tx);
                let mut park = |_: u64, _: u64| {
                    if let Some(tx) = held.take() {
                        tx.send(()).unwrap();
                        release_rx.recv().unwrap();
                    }
                };
                pull(model, data_dir, &opts(mirror_dir), &mut park, execution)
            });
            held_rx.recv().unwrap();

            let cancel = Arc::new(AtomicBool::new(false));
            let waiting = [
                PullOptions {
                    cancel: Some(raised(&cancel)),
                    ..opts(mirror_dir)
                },
                PullOptions {
                    deadline: Duration::from_millis(100),
                    ..opts(mirror_dir)
                },
            ];
            for o in waiting {
                let done_tx = done_tx.clone();
                s.spawn(move || {
                    let _ = done_tx.send(pull(model, data_dir, &o, &mut |_, _| {}, execution));
                });
            }
            cancel.store(true, Ordering::Release);
            // A failure bound, not an ordering claim: a waiter that cannot
            // stop would only return after A is released.
            let ended: Vec<_> = (0..2)
                .map(|_| done_rx.recv_timeout(Duration::from_secs(60)))
                .collect();
            release_tx.send(()).unwrap();
            assert_eq!(a.join().unwrap().unwrap(), PullOutcome::Installed);

            let mut errors: Vec<String> = ended
                .into_iter()
                .map(|r| {
                    r.expect("a waiting pull outlived the lock holder")
                        .unwrap_err()
                        .to_string()
                })
                .collect();
            errors.sort_by_key(|e| e.contains("deadline"));
            assert!(errors[0].contains("cancelled"), "{errors:?}");
            assert!(errors[1].contains("deadline"), "{errors:?}");
        });
        let store = ModelStore::new(data_dir);
        assert_eq!(store.doctor(model, true).unwrap(), Health::Installed);
        assert!(!store.model_dir("tiny").unwrap().join(PARTIAL_DIR).exists());
    }

    /// Cancelling after the first unpacked entry, or after the last one
    /// (right before the install), keeps the earlier install and its marker
    /// and leaves no staged files.
    #[test]
    fn a_pull_cancelled_while_unpacking_keeps_the_earlier_install() {
        let mirror = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let archived = |name: &str, archive: &[u8]| {
            std::fs::write(mirror.path().join(name), archive).unwrap();
            let mut f = plain(name, archive);
            f.archive = true;
            f.path_in_archive_root = Some("tiny-root".into());
            f
        };
        let old = entry(
            "tiny",
            vec![archived(
                "tiny-v1.tar.bz2",
                &tar_bz2("tiny-root", &[("a.txt", b"old")]),
            )],
        );
        let new = entry(
            "tiny",
            vec![archived(
                "tiny-v2.tar.bz2",
                &tar_bz2("tiny-root", &[("a.txt", b"alpha"), ("b.txt", b"beta")]),
            )],
        );
        assert_eq!(
            pull(
                &old,
                data.path(),
                &opts(mirror.path()),
                &mut |_, _| {},
                &x()
            )
            .unwrap(),
            PullOutcome::Installed
        );
        let store = ModelStore::new(data.path());
        let dir = store.model_dir("tiny").unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancellable = PullOptions {
            cancel: Some(raised(&cancel)),
            ..opts(mirror.path())
        };

        for after in [1, 2] {
            cancel.store(false, Ordering::Release);
            let (flag, mut seen) = (Arc::clone(&cancel), 0);
            ON_ENTRY.set(Some(Box::new(move || {
                seen += 1;
                if seen == after {
                    flag.store(true, Ordering::Release);
                }
            })));
            let result = pull(&new, data.path(), &cancellable, &mut |_, _| {}, &x());
            ON_ENTRY.set(None);
            let err = result.unwrap_err();
            assert!(err.to_string().contains("cancelled"), "{after}: {err}");
            assert!(
                store.read_marker("tiny").unwrap().unwrap().matches(&old),
                "{after}"
            );
            assert_eq!(store.doctor(&old, true).unwrap(), Health::Installed);
            assert_eq!(std::fs::read(dir.join("tiny-root/a.txt")).unwrap(), b"old");
            assert!(!dir.join("tiny-root/b.txt").exists(), "{after}");
            assert!(!dir.join(PARTIAL_DIR).exists(), "{after}");
        }

        cancel.store(false, Ordering::Release);
        assert_eq!(
            pull(&new, data.path(), &cancellable, &mut |_, _| {}, &x()).unwrap(),
            PullOutcome::Installed
        );
        assert_eq!(
            std::fs::read(dir.join("tiny-root/a.txt")).unwrap(),
            b"alpha"
        );
    }

    /// Multi-request mock HTTP server returning scripted raw `(headers, body)`
    /// responses in order and recording every request header block received.
    /// Uses a non-blocking listener with a bounded accept deadline and explicit
    /// stop flag so an early client error never hangs `finish()`/`Drop`, while
    /// keeping the listener open until shutdown to catch unexpected retries.
    struct ScriptedServer {
        url: String,
        stop: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<Vec<String>>>,
    }

    impl ScriptedServer {
        fn finish(mut self) -> Vec<String> {
            self.stop.store(true, Ordering::Release);
            self.handle
                .take()
                .expect("scripted server already joined")
                .join()
                .unwrap()
        }

        fn finish_after(self, linger: Duration) -> Vec<String> {
            std::thread::sleep(linger);
            self.finish()
        }
    }

    impl Drop for ScriptedServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    fn serve_scripted(path: &str, responses: Vec<(String, Vec<u8>)>) -> ScriptedServer {
        use std::io::{BufRead, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            let mut seen = Vec::new();
            let mut next = responses.into_iter();
            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_nonblocking(false).unwrap();
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                        let mut reader = BufReader::new(stream.try_clone().unwrap());
                        let mut req_head = String::new();
                        loop {
                            let mut line = String::new();
                            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                                break;
                            }
                            req_head.push_str(&line);
                            if line == "\r\n" {
                                break;
                            }
                        }
                        seen.push(req_head);
                        let _ = stream.set_nodelay(true);
                        if let Some((head, body)) = next.next() {
                            let _ = stream.write_all(head.as_bytes());
                            let _ = stream.write_all(&body);
                        } else {
                            let _ = stream.write_all(
                                b"HTTP/1.1 500 Unexpected Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            );
                        }
                        let _ = stream.flush();
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        if stop_flag.load(Ordering::Acquire) {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
            seen
        });
        ScriptedServer {
            url: format!("http://127.0.0.1:{port}/files/{path}"),
            stop,
            handle: Some(handle),
        }
    }

    #[test]
    fn download_selects_accept_encoding_by_file_type() {
        for (name, want_encoding) in [
            ("weights.bin", "identity"),
            ("archive.tar.bz2", "identity"),
            ("model.onnx", "identity"),
            ("model.onnx_data", "identity"),
            ("weights.data", "identity"),
            ("model.safetensors", "identity"),
            ("tokenizer.json", "gzip"),
            ("tokens.txt", "gzip"),
            ("jfk.wav", "gzip"),
        ] {
            let data = tempfile::tempdir().unwrap();
            let body = b"synthetic file payload".to_vec();
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let server = serve_scripted(name, vec![(head, body.clone())]);
            let mut f = plain(name, &body);
            f.url = server.url.clone();
            let model = entry("enc-test", vec![f]);
            assert_eq!(
                pull(
                    &model,
                    data.path(),
                    &PullOptions::default(),
                    &mut |_, _| {},
                    &x()
                )
                .unwrap(),
                PullOutcome::Installed,
                "{name}"
            );
            let reqs = server.finish();
            assert_eq!(
                reqs.len(),
                1,
                "{name}: expected 1 request, received {}",
                reqs.len()
            );
            let lower = reqs[0].to_ascii_lowercase();
            assert!(
                lower.contains(&format!("accept-encoding: {want_encoding}")),
                "{name}: expected Accept-Encoding: {want_encoding}, got:\n{}",
                reqs[0]
            );
        }
    }

    #[test]
    fn fresh_pull_verifies_completed_sources_and_resumes_only_the_saved_prefix() {
        let data = tempfile::tempdir().unwrap();
        let server = serve_scripted("weights.bin?signature=synthetic", vec![
            ("HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\n".into(), b"one".to_vec()),
            ("HTTP/1.1 200 OK\r\nContent-Length: 8\r\nETag: \"v1\"\r\nConnection: close\r\n\r\n".into(), b"abcd".to_vec()),
            ("HTTP/1.1 503 Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into(), vec![]),
            ("HTTP/1.1 206 Partial Content\r\nContent-Length: 4\r\nContent-Range: bytes 4-7/8\r\nETag: \"v1\"\r\nConnection: close\r\n\r\n".into(), b"efgh".to_vec()),
        ]);
        let mut first = plain("first.bin", b"one");
        first.url = server.url.replace("weights.bin", "first.bin");
        let mut second = plain("weights.bin", b"abcdefgh");
        second.url = server.url.clone();
        let model = entry("pair", vec![first, second]);
        let store = ModelStore::new(data.path());
        let target = store.model_dir(&model.id).unwrap();
        let partial = target.join(PARTIAL_DIR);
        let chunks = partial.join(resume::DIR);
        let options = PullOptions::default();
        pull(&model, data.path(), &options, &mut |_, _| {}, &x()).unwrap_err();
        for marker in [
            partial.join(MODEL_PARTIAL_RECORD),
            chunks.join("0.json"),
            chunks.join("1.json"),
        ] {
            let text = fs::read_to_string(marker).unwrap();
            assert!(!text.contains("signature") && !text.contains("http:"));
        }
        assert_eq!(store.resume_bytes(&model), (7, 7));
        // A crash between writing bytes and committing their checkpoint.
        fs::write(chunks.join("1.next"), b"{").unwrap();
        File::options()
            .append(true)
            .open(chunks.join("1.part"))
            .unwrap()
            .write_all(b"XX")
            .unwrap();
        assert_eq!(store.resume_bytes(&model), (7, 9));
        // The next revision has only one file. Both old slots will free
        // space, even though neither checkpoint can be reused.
        let revised = entry("pair", vec![plain("whole.bin", b"oneabcdefgh")]);
        assert_eq!(store.resume_bytes(&revised), (0, 9));
        let mut points = Vec::new();
        pull(
            &model,
            data.path(),
            &options,
            &mut |n, _| points.push(n),
            &x(),
        )
        .unwrap();
        let requests = server.finish();
        assert_eq!(requests.len(), 4);
        let last = requests.last().unwrap().to_ascii_lowercase();
        assert!(last.contains("range: bytes=4-") && last.contains("if-range: \"v1\""));
        assert!(points.is_sorted());
        assert_eq!(points.last(), Some(&11));
        assert_eq!(store.doctor(&model, true).unwrap(), Health::Installed);
        assert!(!target.join(resume::DIR).exists() && !partial.exists());
    }

    #[test]
    fn unproven_prefix_or_remote_version_restarts_cleanly() {
        for case in [
            "prefix",
            "pins",
            "mutation",
            "416",
            "validator",
            "range",
            "200",
            "remove",
        ] {
            let data = tempfile::tempdir().unwrap();
            let full =
                "HTTP/1.1 200 OK\r\nContent-Length: 8\r\nETag: \"v1\"\r\nConnection: close\r\n\r\n";
            let mut replies = vec![
                (full.into(), b"abcd".to_vec()),
                (
                    "HTTP/1.1 503 Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .into(),
                    vec![],
                ),
            ];
            match case {
                "mutation" => replies.push(("HTTP/1.1 206 Partial Content\r\nContent-Length: 4\r\nContent-Range: bytes 4-7/8\r\nETag: \"v1\"\r\nConnection: close\r\n\r\n".into(),b"efgh".to_vec())),
                "416" => replies.push(("HTTP/1.1 416 Range Not Satisfiable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into(), vec![])),
                "validator" | "range" => {
                    let (tag,start) = if case == "validator" { ("v2",4) } else { ("v1",3) };
                    replies.push((format!("HTTP/1.1 206 Partial Content\r\nContent-Length: 4\r\nContent-Range: bytes {start}-7/8\r\nETag: \"{tag}\"\r\nConnection: close\r\n\r\n"),b"junk".to_vec()));
                }
                _ => {}
            }
            replies.push((full.into(), b"abcdefgh".to_vec()));
            let server = serve_scripted("weights.bin", replies);
            let mut pin = plain("weights.bin", b"abcdefgh");
            pin.url = server.url.clone();
            let mut model = entry("resume", vec![pin]);
            let options = PullOptions::default();
            pull(&model, data.path(), &options, &mut |_, _| {}, &x()).unwrap_err();
            let store = ModelStore::new(data.path());
            let partial = store.model_dir(&model.id).unwrap().join(PARTIAL_DIR);
            let chunks = partial.join(resume::DIR);
            assert!(chunks.join("0.json").exists(), "{case}");
            match case {
                "mutation" => {
                    // After rehashing the prefix, before promotion.
                    let mut change = |done, _| {
                        if done == 8 {
                            fs::write(chunks.join("0.part"), b"XXXXefgh").unwrap();
                        }
                    };
                    let err = pull(&model, data.path(), &options, &mut change, &x()).unwrap_err();
                    assert!(err.to_string().contains("changed before installation"));
                    assert_eq!(store.doctor(&model, true).unwrap(), Health::Missing);
                    continue;
                }
                "prefix" => fs::write(chunks.join("0.part"), b"oops").unwrap(),
                "pins" => model.files[0].url.push_str("?revision=2"),
                "remove" => {
                    let kept = chunks.join("foreign.bin");
                    fs::write(&kept, b"keep").unwrap();
                    let report = broscribe_platform::profile_cleanup::clean(
                        data.path(),
                        "data",
                        true,
                        &[],
                        false,
                    )
                    .unwrap();
                    assert!(report.kept.contains(&kept) && kept.is_file());
                    assert!(!chunks.join("0.part").exists() && !chunks.join("0.json").exists());
                    continue;
                }
                _ => {}
            }
            pull(&model, data.path(), &options, &mut |_, _| {}, &x()).unwrap();
            let requests = server.finish();
            let range = |i: usize| requests[i].to_ascii_lowercase().contains("range: bytes=4-");
            assert_eq!(range(2), !matches!(case, "pins" | "prefix"), "{case}");
            if matches!(case, "validator" | "416" | "range") {
                assert!(!range(3), "{case}");
            }
            assert_eq!(store.doctor(&model, true).unwrap(), Health::Installed);
        }
    }

    #[test]
    fn download_resumes_with_range_and_if_range_without_redownloading_bytes() {
        let data = tempfile::tempdir().unwrap();
        let payload: Vec<u8> = (0..65_536u32)
            .map(|i| ((i * 31 + 7) & 0xff) as u8)
            .collect();
        let split = 28_672usize;
        let total = payload.len();
        let remaining = total - split;

        let server = serve_scripted(
            "weights.bin",
            vec![
                // First response declares full Content-Length + strong ETag,
                // writes `split` bytes, then drops TCP connection mid-stream.
                (
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nETag: \"v1-strong\"\r\nConnection: close\r\n\r\n"
                    ),
                    payload[..split].to_vec(),
                ),
                // Second response serves only the remaining tail as 206 Partial Content.
                (
                    format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {split}-{}/{total}\r\nContent-Length: {remaining}\r\nConnection: close\r\n\r\n",
                        total - 1
                    ),
                    payload[split..].to_vec(),
                ),
            ],
        );

        let mut f = plain("weights.bin", &payload);
        f.url = server.url.clone();
        let model = entry("resumed", vec![f]);
        let mut progress_points = Vec::new();
        assert_eq!(
            pull(
                &model,
                data.path(),
                &PullOptions::default(),
                &mut |done, tot| progress_points.push((done, tot)),
                &x(),
            )
            .unwrap(),
            PullOutcome::Installed
        );

        let reqs = server.finish();
        assert_eq!(
            reqs.len(),
            2,
            "expected 2 requests, received {}",
            reqs.len()
        );
        let req2 = reqs[1].to_ascii_lowercase();
        assert!(req2.contains(&format!("range: bytes={split}-")), "{req2}");
        assert!(req2.contains("if-range: \"v1-strong\""), "{req2}");
        assert!(req2.contains("accept-encoding: identity"), "{req2}");

        let store = ModelStore::new(data.path());
        assert_eq!(store.doctor(&model, true).unwrap(), Health::Installed);
        assert_eq!(
            std::fs::read(store.model_dir("resumed").unwrap().join("weights.bin")).unwrap(),
            payload
        );
        assert!(
            !store
                .model_dir("resumed")
                .unwrap()
                .join(PARTIAL_DIR)
                .exists()
        );
        assert_eq!(
            progress_points.last().copied(),
            Some((total as u64, total as u64))
        );
        assert!(progress_points.iter().all(|(d, t)| d <= t));
    }

    #[test]
    fn download_falls_back_cleanly_to_200_when_server_ignores_range() {
        let data = tempfile::tempdir().unwrap();
        let payload: Vec<u8> = (0..10_000u32)
            .map(|i| ((i * 17 + 3) & 0xff) as u8)
            .collect();
        let split = 4_000usize;
        let total = payload.len();

        let server = serve_scripted(
            "weights.onnx",
            vec![
                (
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nETag: \"old-tag\"\r\nConnection: close\r\n\r\n"
                    ),
                    payload[..split].to_vec(),
                ),
                // Server ignores Range / If-Range mismatched and sends full 200 OK.
                (
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nETag: \"new-tag\"\r\nConnection: close\r\n\r\n"
                    ),
                    payload.clone(),
                ),
            ],
        );

        let mut f = plain("weights.onnx", &payload);
        f.url = server.url.clone();
        let model = entry("fallback200", vec![f]);
        let mut most = 0u64;
        assert_eq!(
            pull(
                &model,
                data.path(),
                &PullOptions::default(),
                &mut |done, _| most = most.max(done),
                &x(),
            )
            .unwrap(),
            PullOutcome::Installed
        );
        let reqs = server.finish();
        assert_eq!(
            reqs.len(),
            2,
            "expected 2 requests, received {}",
            reqs.len()
        );
        assert!(
            reqs[1]
                .to_ascii_lowercase()
                .contains(&format!("range: bytes={split}-"))
        );
        assert_eq!(
            most, total as u64,
            "progress must not double-count on 200 fallback"
        );
        let store = ModelStore::new(data.path());
        assert_eq!(store.doctor(&model, true).unwrap(), Health::Installed);
        assert_eq!(
            std::fs::read(store.model_dir("fallback200").unwrap().join("weights.onnx")).unwrap(),
            payload
        );
    }

    #[test]
    fn download_clears_stale_etag_when_replacement_200_lacks_strong_etag() {
        let payload: Vec<u8> = (0..12_000u32)
            .map(|i| ((i * 23 + 11) & 0xff) as u8)
            .collect();
        let split1 = 3_000usize;
        let split2 = 5_000usize;
        let total = payload.len();
        let remaining2 = total - split2;

        for (case, replacement_etag_hdr) in [
            ("missing_etag", ""),
            ("weak_etag", "ETag: W/\"v2-weak\"\r\n"),
        ] {
            let data = tempfile::tempdir().unwrap();
            let server = serve_scripted(
                "weights.bin",
                vec![
                    // Attempt 1: 200 OK with strong ETag "v1", drops mid-stream.
                    (
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nETag: \"v1\"\r\nConnection: close\r\n\r\n"
                        ),
                        payload[..split1].to_vec(),
                    ),
                    // Attempt 2: replacement 200 OK without a strong ETag, also drops mid-stream.
                    (
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\n{replacement_etag_hdr}Connection: close\r\n\r\n"
                        ),
                        payload[..split2].to_vec(),
                    ),
                    // Attempt 3: resumes from split2 without stale If-Range: "v1".
                    (
                        format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {split2}-{}/{total}\r\nContent-Length: {remaining2}\r\nConnection: close\r\n\r\n",
                            total - 1
                        ),
                        payload[split2..].to_vec(),
                    ),
                ],
            );

            let mut f = plain("weights.bin", &payload);
            f.url = server.url.clone();
            let model = entry("etag-clear", vec![f]);
            assert_eq!(
                pull(
                    &model,
                    data.path(),
                    &PullOptions::default(),
                    &mut |_, _| {},
                    &x(),
                )
                .unwrap(),
                PullOutcome::Installed,
                "{case}"
            );

            let reqs = server.finish();
            assert_eq!(
                reqs.len(),
                3,
                "{case}: expected 3 requests, received {}",
                reqs.len()
            );
            let req2 = reqs[1].to_ascii_lowercase();
            assert!(
                req2.contains(&format!("range: bytes={split1}-")),
                "{case}: {req2}"
            );
            assert!(req2.contains("if-range: \"v1\""), "{case}: {req2}");

            let req3 = reqs[2].to_ascii_lowercase();
            assert!(
                req3.contains(&format!("range: bytes={split2}-")),
                "{case}: {req3}"
            );
            assert!(
                !req3.contains("if-range:"),
                "{case}: stale ETag must be cleared on replacement 200 without strong ETag:\n{req3}"
            );

            let store = ModelStore::new(data.path());
            assert_eq!(store.doctor(&model, true).unwrap(), Health::Installed);
            assert_eq!(
                std::fs::read(store.model_dir("etag-clear").unwrap().join("weights.bin")).unwrap(),
                payload
            );
        }
    }

    #[test]
    fn download_resumes_close_delimited_short_eof_and_fails_cleanly_on_zero_or_exhausted() {
        let payload = b"0123456789".to_vec();
        let total = payload.len();

        // Case 1: Close-delimited 200 (no Content-Length) sends 4 bytes and closes cleanly
        // with EOF -> resumes via Range: bytes=4- and finishes via 206.
        let data = tempfile::tempdir().unwrap();
        let server = serve_scripted(
            "weights.bin",
            vec![
                (
                    "HTTP/1.1 200 OK\r\nETag: \"cd-v1\"\r\nConnection: close\r\n\r\n".into(),
                    payload[..4].to_vec(),
                ),
                (
                    format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 4-{}/{total}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        total - 1,
                        total - 4
                    ),
                    payload[4..].to_vec(),
                ),
            ],
        );
        let mut f = plain("weights.bin", &payload);
        f.url = server.url.clone();
        let model = entry("close-delimited", vec![f]);
        assert_eq!(
            pull(
                &model,
                data.path(),
                &PullOptions::default(),
                &mut |_, _| {},
                &x(),
            )
            .unwrap(),
            PullOutcome::Installed
        );
        let reqs = server.finish();
        assert_eq!(
            reqs.len(),
            2,
            "expected 2 requests, received {}",
            reqs.len()
        );
        let req2 = reqs[1].to_ascii_lowercase();
        assert!(req2.contains("range: bytes=4-"), "{req2}");
        assert!(req2.contains("if-range: \"cd-v1\""), "{req2}");
        let store = ModelStore::new(data.path());
        assert_eq!(store.doctor(&model, true).unwrap(), Health::Installed);
        assert_eq!(
            std::fs::read(
                store
                    .model_dir("close-delimited")
                    .unwrap()
                    .join("weights.bin")
            )
            .unwrap(),
            payload
        );

        // Case 2: Close-delimited 200 with 0 bytes fails immediately without Range retry.
        let data_zero = tempfile::tempdir().unwrap();
        let server_zero = serve_scripted(
            "weights.bin",
            vec![(
                "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n".into(),
                Vec::new(),
            )],
        );
        let mut f_zero = plain("weights.bin", &payload);
        f_zero.url = server_zero.url.clone();
        let model_zero = entry("close-zero", vec![f_zero]);
        let err = pull(
            &model_zero,
            data_zero.path(),
            &PullOptions::default(),
            &mut |_, _| {},
            &x(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("ended early"), "{err}");
        let reqs_zero = server_zero.finish_after(Duration::from_millis(80));
        assert_eq!(
            reqs_zero.len(),
            1,
            "0-byte EOF must not retry, received {} requests",
            reqs_zero.len()
        );
        let store_zero = ModelStore::new(data_zero.path());
        assert_eq!(
            store_zero.doctor(&model_zero, false).unwrap(),
            Health::Missing
        );
        assert!(
            !store_zero
                .model_dir("close-zero")
                .unwrap()
                .join(PARTIAL_DIR)
                .exists()
        );

        // Case 3: Repeated close-delimited short EOFs fail cleanly once retries exhaust.
        let data_exhaust = tempfile::tempdir().unwrap();
        let server_exhaust = serve_scripted(
            "weights.bin",
            vec![
                (
                    "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n".into(),
                    payload[..2].to_vec(),
                ),
                (
                    format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 2-{}/{total}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        total - 1,
                        total - 2
                    ),
                    payload[2..4].to_vec(),
                ),
                (
                    format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 4-{}/{total}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        total - 1,
                        total - 4
                    ),
                    payload[4..6].to_vec(),
                ),
                (
                    format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 6-{}/{total}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        total - 1,
                        total - 6
                    ),
                    payload[6..8].to_vec(),
                ),
            ],
        );
        let mut f_exhaust = plain("weights.bin", &payload);
        f_exhaust.url = server_exhaust.url.clone();
        let model_exhaust = entry("close-exhaust", vec![f_exhaust]);
        let err = pull(
            &model_exhaust,
            data_exhaust.path(),
            &PullOptions::default(),
            &mut |_, _| {},
            &x(),
        )
        .unwrap_err();
        assert!(
            matches!(&err, Error::Io { source, .. } if is_transient_read_error(source)),
            "expected transient read error after exhausting retries, got: {err:?}"
        );
        let reqs_exhaust = server_exhaust.finish();
        assert_eq!(
            reqs_exhaust.len(),
            1 + MAX_RESUME_RETRIES,
            "expected {} requests before exhausting retries, received {}",
            1 + MAX_RESUME_RETRIES,
            reqs_exhaust.len()
        );
        let store_exhaust = ModelStore::new(data_exhaust.path());
        assert_eq!(
            store_exhaust.doctor(&model_exhaust, false).unwrap(),
            Health::Missing
        );
        assert!(
            !store_exhaust
                .model_dir("close-exhaust")
                .unwrap()
                .join(PARTIAL_DIR)
                .exists()
        );
    }

    #[test]
    fn download_rejects_mismatched_206_content_range_and_permanent_4xx_without_retry() {
        // Case 1: Bad 206 Content-Range start fails cleanly and deletes .partial/.
        let data = tempfile::tempdir().unwrap();
        let payload = vec![0x5a_u8; 10_000];
        let server = serve_scripted(
            "weights.bin",
            vec![
                (
                    "HTTP/1.1 200 OK\r\nContent-Length: 10000\r\nConnection: close\r\n\r\n".into(),
                    payload[..4_000].to_vec(),
                ),
                (
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-9999/10000\r\nContent-Length: 10000\r\nConnection: close\r\n\r\n".into(),
                    payload.clone(),
                ),
            ],
        );
        let mut f = plain("weights.bin", &payload);
        f.url = server.url.clone();
        let model = entry("bad206", vec![f]);
        let err = pull(
            &model,
            data.path(),
            &PullOptions::default(),
            &mut |_, _| {},
            &x(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("Content-Range"), "{err}");
        let reqs = server.finish();
        assert_eq!(
            reqs.len(),
            2,
            "expected 2 requests, received {}",
            reqs.len()
        );
        let store = ModelStore::new(data.path());
        assert_eq!(store.doctor(&model, false).unwrap(), Health::Missing);
        assert!(
            !store
                .model_dir("bad206")
                .unwrap()
                .join(PARTIAL_DIR)
                .exists()
        );

        // Case 2: 404 on Range resume preserves status 404 and fails immediately
        // without triggering a 3rd request even while the listener stays open.
        let data2 = tempfile::tempdir().unwrap();
        let server2 = serve_scripted(
            "weights.bin",
            vec![
                (
                    "HTTP/1.1 200 OK\r\nContent-Length: 10000\r\nConnection: close\r\n\r\n".into(),
                    payload[..4_000].to_vec(),
                ),
                (
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .into(),
                    Vec::new(),
                ),
            ],
        );
        let mut f2 = plain("weights.bin", &payload);
        f2.url = server2.url.clone();
        let model2 = entry("notfound", vec![f2]);
        let err = pull(
            &model2,
            data2.path(),
            &PullOptions::default(),
            &mut |_, _| {},
            &x(),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("404")
                && matches!(
                    &err,
                    Error::Io { source, .. }
                        if matches!(
                            source.get_ref().and_then(|e| e.downcast_ref::<ureq::Error>()),
                            Some(ureq::Error::StatusCode(404))
                        )
                ),
            "expected preserved HTTP 404 error, got: {err:?}"
        );
        let reqs2 = server2.finish_after(Duration::from_millis(120));
        assert_eq!(
            reqs2.len(),
            2,
            "404 must not trigger a 3rd request, received {} requests",
            reqs2.len()
        );
        let store2 = ModelStore::new(data2.path());
        assert_eq!(store2.doctor(&model2, false).unwrap(), Health::Missing);
        assert!(
            !store2
                .model_dir("notfound")
                .unwrap()
                .join(PARTIAL_DIR)
                .exists()
        );
    }

    #[test]
    fn pull_reuses_verified_shared_file_from_another_installed_model() {
        let data = tempfile::tempdir().unwrap();
        let mirror = tempfile::tempdir().unwrap();
        let shared_wav: Vec<u8> = (0..16_384u32)
            .map(|i| ((i * 13 + 5) & 0xff) as u8)
            .collect();
        let weights_a = b"whisper base synthetic weights".to_vec();
        let weights_b = b"whisper small synthetic weights".to_vec();

        // Install model A (whisper-base equivalent) with weights-a.bin + jfk.wav.
        std::fs::write(mirror.path().join("weights-a.bin"), &weights_a).unwrap();
        std::fs::write(mirror.path().join("jfk.wav"), &shared_wav).unwrap();
        let model_a = entry(
            "whisper-a",
            vec![
                plain("weights-a.bin", &weights_a),
                plain("jfk.wav", &shared_wav),
            ],
        );
        assert_eq!(
            pull(
                &model_a,
                data.path(),
                &opts(mirror.path()),
                &mut |_, _| {},
                &x()
            )
            .unwrap(),
            PullOutcome::Installed
        );

        // Model B shares the exact pinned jfk.wav. Point jfk.wav at a listener
        // that MUST receive zero connections, and serve only weights-b.bin.
        let untouched = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        untouched.set_nonblocking(true).unwrap();
        let untouched_port = untouched.local_addr().unwrap().port();
        let wb_server = serve_scripted(
            "weights-b.bin",
            vec![(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    weights_b.len()
                ),
                weights_b.clone(),
            )],
        );
        let mut fb = plain("weights-b.bin", &weights_b);
        fb.url = wb_server.url.clone();
        let mut f_wav = plain("jfk.wav", &shared_wav);
        f_wav.url = format!("http://127.0.0.1:{untouched_port}/files/jfk.wav");
        let model_b = entry("whisper-b", vec![fb, f_wav]);

        let mut final_done = 0u64;
        assert_eq!(
            pull(
                &model_b,
                data.path(),
                &PullOptions::default(),
                &mut |done, _| final_done = done,
                &x(),
            )
            .unwrap(),
            PullOutcome::Installed
        );
        let wb_reqs = wb_server.finish();
        assert_eq!(
            wb_reqs.len(),
            1,
            "expected 1 request, received {}",
            wb_reqs.len()
        );
        assert_eq!(
            untouched.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock,
            "shared jfk.wav must be reused locally without any HTTP request"
        );
        assert_eq!(final_done, model_b.total_bytes());
        let store = ModelStore::new(data.path());
        assert_eq!(store.doctor(&model_b, true).unwrap(), Health::Installed);
        assert_eq!(
            std::fs::read(store.model_dir("whisper-b").unwrap().join("jfk.wav")).unwrap(),
            shared_wav
        );

        // Tamper with both installed copies of jfk.wav (same byte length, wrong
        // hash): model C must detect the hash mismatch and fall back to HTTP.
        let mut tampered = shared_wav.clone();
        tampered[0] ^= 0xff;
        std::fs::write(
            store.model_dir("whisper-a").unwrap().join("jfk.wav"),
            &tampered,
        )
        .unwrap();
        std::fs::write(
            store.model_dir("whisper-b").unwrap().join("jfk.wav"),
            &tampered,
        )
        .unwrap();
        let wav_server = serve_scripted(
            "jfk.wav",
            vec![(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    shared_wav.len()
                ),
                shared_wav.clone(),
            )],
        );
        let mut f_wav_c = plain("jfk.wav", &shared_wav);
        f_wav_c.url = wav_server.url.clone();
        let model_c = entry("whisper-c", vec![f_wav_c]);
        assert_eq!(
            pull(
                &model_c,
                data.path(),
                &PullOptions::default(),
                &mut |_, _| {},
                &x()
            )
            .unwrap(),
            PullOutcome::Installed
        );
        let wav_reqs = wav_server.finish();
        assert_eq!(
            wav_reqs.len(),
            1,
            "tampered local copies must be rejected and fetched from network (received {} requests)",
            wav_reqs.len()
        );
        assert_eq!(store.doctor(&model_c, true).unwrap(), Health::Installed);
    }

    #[test]
    fn download_rejects_short_uncompressed_content_length_upfront_without_range_retries() {
        let payload = vec![0x42_u8; 10_000];

        // Case 1: 200 OK with Content-Length: 5000 (pinned = 10000) fails immediately on attempt 1.
        let data = tempfile::tempdir().unwrap();
        let server = serve_scripted(
            "weights.bin",
            vec![(
                "HTTP/1.1 200 OK\r\nContent-Length: 5000\r\nConnection: close\r\n\r\n".into(),
                payload[..5_000].to_vec(),
            )],
        );
        let mut f = plain("weights.bin", &payload);
        f.url = server.url.clone();
        let model = entry("short200", vec![f]);
        let mut most = 0u64;
        let err = pull(
            &model,
            data.path(),
            &PullOptions::default(),
            &mut |done, _| most = most.max(done),
            &x(),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("size mismatch") && err.to_string().contains("pinned"),
            "{err}"
        );
        assert_eq!(most, 0, "short 200 must fail before reading body");
        let reqs = server.finish_after(Duration::from_millis(80));
        assert_eq!(
            reqs.len(),
            1,
            "short 200 must not issue Range retries, received {} requests",
            reqs.len()
        );
        let store = ModelStore::new(data.path());
        assert_eq!(store.doctor(&model, false).unwrap(), Health::Missing);
        assert!(
            !store
                .model_dir("short200")
                .unwrap()
                .join(PARTIAL_DIR)
                .exists()
        );

        // Case 2: 206 Partial Content with Content-Length != expected_left fails upfront.
        let data2 = tempfile::tempdir().unwrap();
        let server2 = serve_scripted(
            "weights.bin",
            vec![
                (
                    "HTTP/1.1 200 OK\r\nContent-Length: 10000\r\nConnection: close\r\n\r\n".into(),
                    payload[..4_000].to_vec(),
                ),
                (
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 4000-9999/10000\r\nContent-Length: 3000\r\nConnection: close\r\n\r\n".into(),
                    payload[4_000..7_000].to_vec(),
                ),
            ],
        );
        let mut f2 = plain("weights.bin", &payload);
        f2.url = server2.url.clone();
        let model2 = entry("short206", vec![f2]);
        let err = pull(
            &model2,
            data2.path(),
            &PullOptions::default(),
            &mut |_, _| {},
            &x(),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("size mismatch") && err.to_string().contains("remaining"),
            "{err}"
        );
        assert_eq!(server2.finish().len(), 2);

        // Case 3: 206 Partial Content compressed with gzip (ureq strips Content-Encoding & Content-Length)
        // is rejected rather than stitching decoded bytes onto a range offset.
        let data3 = tempfile::tempdir().unwrap();
        let gz_tail = crate::http::test_gzip::gzip_repeated_ascii(0x42, 6_000);
        let server3 = serve_scripted(
            "weights.bin",
            vec![
                (
                    "HTTP/1.1 200 OK\r\nContent-Length: 10000\r\nConnection: close\r\n\r\n".into(),
                    payload[..4_000].to_vec(),
                ),
                (
                    format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 4000-9999/10000\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        gz_tail.len()
                    ),
                    gz_tail,
                ),
            ],
        );
        let mut f3 = plain("weights.bin", &payload);
        f3.url = server3.url.clone();
        let model3 = entry("gzip206", vec![f3]);
        let err = pull(
            &model3,
            data3.path(),
            &PullOptions::default(),
            &mut |_, _| {},
            &x(),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("206 Partial Content"),
            "compressed 206 must be rejected: {err}"
        );
        assert_eq!(server3.finish().len(), 2);

        // Case 4: strong_etag rejects weak tags, wildcards, spaces, and internal quotes.
        for (raw, want) in [
            ("\"v1-strong\"", Some("\"v1-strong\"")),
            ("W/\"v1-weak\"", None),
            ("*", None),
            ("\"has space\"", None),
            ("\"inner\"quote\"", None),
            ("unquoted", None),
        ] {
            let mut headers = ureq::http::HeaderMap::new();
            headers.insert("etag", raw.parse().unwrap());
            assert_eq!(strong_etag(&headers).as_deref(), want, "etag={raw}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn pull_skips_unsafe_sibling_markers_and_symlinked_intermediate_dirs() {
        use std::os::unix::fs::symlink;

        let data = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let shared = b"synthetic shared audio bytes".to_vec();
        let outside_file = outside.path().join("jfk.wav");
        std::fs::write(&outside_file, &shared).unwrap();

        let store = ModelStore::new(data.path());
        let sha = plain("jfk.wav", &shared).sha256;

        // Sibling 1: .verified is a symlink to an external JSON file.
        let sib1 = store.root().join("sibling-symlink-marker");
        std::fs::create_dir_all(&sib1).unwrap();
        std::fs::write(sib1.join("jfk.wav"), &shared).unwrap();
        let ext_marker = outside.path().join("marker.json");
        let marker_json = serde_json::to_vec(&VerifiedMarker {
            params: Default::default(),
            id: "sibling-symlink-marker".into(),
            sources: Vec::new(),
            files: vec![InstalledFile {
                path: "jfk.wav".into(),
                bytes: shared.len() as u64,
                sha256: sha.clone(),
            }],
        })
        .unwrap();
        std::fs::write(&ext_marker, &marker_json).unwrap();
        symlink(&ext_marker, sib1.join(VERIFIED_MARKER)).unwrap();

        // Sibling 2: .verified exceeds MAX_MARKER_BYTES.
        let sib2 = store.root().join("sibling-oversized-marker");
        std::fs::create_dir_all(&sib2).unwrap();
        std::fs::write(sib2.join("jfk.wav"), &shared).unwrap();
        let mut huge = vec![b' '; (MAX_MARKER_BYTES as usize) + 128];
        huge[..marker_json.len()].copy_from_slice(&marker_json);
        std::fs::write(sib2.join(VERIFIED_MARKER), &huge).unwrap();

        // Sibling 3: intermediate path component is a symlink outside the model dir.
        let sib3 = store.root().join("sibling-symlink-dir");
        std::fs::create_dir_all(&sib3).unwrap();
        symlink(outside.path(), sib3.join("nested")).unwrap();
        let sib3_marker = serde_json::to_vec(&VerifiedMarker {
            params: Default::default(),
            id: "sibling-symlink-dir".into(),
            sources: Vec::new(),
            files: vec![InstalledFile {
                path: "nested/jfk.wav".into(),
                bytes: shared.len() as u64,
                sha256: sha,
            }],
        })
        .unwrap();
        std::fs::write(sib3.join(VERIFIED_MARKER), &sib3_marker).unwrap();

        // All 3 siblings must be skipped cleanly; pull downloads from HTTP instead.
        let server = serve_scripted(
            "jfk.wav",
            vec![(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    shared.len()
                ),
                shared.clone(),
            )],
        );
        let mut f = plain("jfk.wav", &shared);
        f.url = server.url.clone();
        let target = entry("target-model", vec![f]);
        assert_eq!(
            pull(
                &target,
                data.path(),
                &PullOptions::default(),
                &mut |_, _| {},
                &x()
            )
            .unwrap(),
            PullOutcome::Installed
        );
        assert_eq!(
            server.finish().len(),
            1,
            "all unsafe siblings must be skipped and fetched via HTTP"
        );
        assert_eq!(store.doctor(&target, true).unwrap(), Health::Installed);
    }

    #[test]
    fn pull_builtin_model_is_already_installed_without_network_or_files() {
        let data = tempfile::tempdir().unwrap();
        let reg = crate::Registry::builtin().unwrap();
        let webrtc = reg.get("webrtc-vad").unwrap();
        let outcome = pull(
            webrtc,
            data.path(),
            &PullOptions::default(),
            &mut |_, _| {},
            &x(),
        )
        .unwrap();
        assert_eq!(outcome, PullOutcome::AlreadyInstalled);
        assert!(std::fs::read_dir(data.path()).unwrap().next().is_none());
    }
}
