//! File locks: the single-writer library lock on `<library>/.lock` (design
//! §3.1 "Before M4"), the queue lock, and the desktop app's instance lock.
//!
//! A lock is an OS file lock on one open handle, so it must be taken at most
//! once per process at a time: use [`crate::Library::write`], which holds the
//! library lock for one write transaction only.

use std::fs::{File, OpenOptions, TryLockError};
use std::path::Path;
use std::time::{Duration, Instant};

use crate::{Error, Result, paths};

pub struct LibraryLock;

impl LibraryLock {
    pub const DEFAULT_WAIT: Duration = Duration::from_secs(5);

    /// Takes the exclusive lock, polling for up to `wait`, else `Error::LibraryBusy`.
    pub fn acquire(root: &Path, wait: Duration) -> Result<LockGuard> {
        Self::acquire_with_priority(root, wait, false)
    }

    /// Take one turn in a batch, after any writers already waiting.
    pub(crate) fn acquire_batch_turn(root: &Path, wait: Duration) -> Result<LockGuard> {
        Self::acquire_with_priority(root, wait, true)
    }

    fn acquire_with_priority(root: &Path, wait: Duration, batch: bool) -> Result<LockGuard> {
        let path = root.join(".lock-waiters");
        let deadline = Instant::now() + wait;
        let gate = open_lock_file(&path)?;
        // Ordinary writers register together while waiting for .lock. Before
        // retaking .lock the batch waits for those writers to acquire it.
        lock_until(&path, root, deadline, || {
            if batch {
                gate.try_lock()
            } else {
                gate.try_lock_shared()
            }
        })?;
        let guard = acquire_file(
            &root.join(paths::LOCK_FILE),
            root,
            deadline.saturating_duration_since(Instant::now()),
        );
        // A child forked by another thread may hold a copy of the open file.
        let _ = gate.unlock();
        guard
    }
}

/// Non-blocking probe for whether a writer holds `<library>/.lock`.
/// Opens the existing lock file read-only without creating it.
pub(crate) struct WriterProbe {
    path: std::path::PathBuf,
    file: Option<File>,
}

impl WriterProbe {
    pub(crate) fn new(root: &Path) -> Self {
        let path = root.join(paths::LOCK_FILE);
        let file = OpenOptions::new().read(true).open(&path).ok();
        Self { path, file }
    }

    pub(crate) fn is_active(&mut self) -> bool {
        if self.file.is_none() {
            self.file = OpenOptions::new().read(true).open(&self.path).ok();
        }
        let Some(file) = &self.file else {
            return false;
        };
        match file.try_lock_shared() {
            Ok(()) => {
                let _ = file.unlock();
                false
            }
            Err(TryLockError::WouldBlock) | Err(TryLockError::Error(_)) => true,
        }
    }
}

/// Lease bookkeeping lock on `<library>/.queue/.lock`, separate from the
/// library lock so heartbeats and fresh claims can run during library writes.
///
/// Lock order is always library → queue: code holding the queue lock must
/// never take the library lock.
pub struct QueueLock;

impl QueueLock {
    /// Default wait: lease bookkeeping holds this lock only for one small
    /// file write.
    pub const DEFAULT_WAIT: Duration = Duration::from_secs(2);

    /// Takes the exclusive queue lock of the library at `root`, polling for up
    /// to `wait`, else `Error::LibraryBusy`.
    pub fn acquire(root: &Path, wait: Duration) -> Result<LockGuard> {
        let dir = root.join(paths::QUEUE_DIR);
        std::fs::create_dir_all(&dir).map_err(|e| Error::io_at(&dir, e))?;
        acquire_file(&dir.join(paths::LOCK_FILE), &dir, wait)
    }

    /// [`QueueLock::acquire`] that creates nothing (for reads such as a dry
    /// run): `None` when the library has no queue lock file, in which case
    /// no job was ever queued (enqueuing takes this lock).
    pub fn acquire_existing(root: &Path, wait: Duration) -> Result<Option<LockGuard>> {
        let dir = root.join(paths::QUEUE_DIR);
        let path = dir.join(paths::LOCK_FILE);
        let file = match OpenOptions::new().read(true).write(true).open(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(Error::io_at(&path, e)),
        };
        lock_file(file, &path, &dir, wait).map(Some)
    }
}

/// The cleanup fence on `<library>/.queue/.cleanup-fence` (design.md,
/// "Deletion and cleanup invariants", 6): a cleanup that removes
/// recording-derived files holds it from its plan through its last unlink,
/// and every queue claim takes it before the queue lock, so no job can be
/// claimed between the plan that decided a recording may go and the commit
/// that removes it (R19A-1). An OS lock: a crashed holder releases it.
///
/// Lock order is library → fence → queue.
pub struct CleanupFence;

impl CleanupFence {
    /// How long a claim waits for a cleanup to finish: one meeting's plan
    /// and commit.
    pub const CLAIM_WAIT: Duration = Duration::from_secs(10);
    /// The fence's file inside the queue folder.
    pub const FILE: &str = ".cleanup-fence";

    /// Takes the fence of the library at `root`, polling for up to `wait`,
    /// else `Error::LibraryBusy`.
    pub fn acquire(root: &Path, wait: Duration) -> Result<LockGuard> {
        let dir = root.join(paths::QUEUE_DIR);
        std::fs::create_dir_all(&dir).map_err(|e| Error::io_at(&dir, e))?;
        acquire_file(&dir.join(Self::FILE), &dir, wait)
    }
}

/// Folder of run-time files inside the data folder; the agent's socket and
/// pid file live there too (`broscribe_platform_unix::RUN_DIR`).
const RUN_DIR: &str = "run";
const APP_LOCK_FILE: &str = "app.lock";

/// One desktop app per data folder: held by the running app for its whole
/// life; the OS releases it when the process ends, however it ends.
pub struct AppInstanceLock;

impl AppInstanceLock {
    /// Takes `<data_dir>/run/app.lock` without waiting; `Ok(None)` when
    /// another process holds it.
    pub fn try_acquire(data_dir: &Path) -> Result<Option<LockGuard>> {
        let dir = data_dir.join(RUN_DIR);
        crate::fsutil::create_private_dirs(&dir).map_err(|e| Error::io_at(&dir, e))?;
        let path = dir.join(APP_LOCK_FILE);
        let file = open_lock_file(&path)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(LockGuard { file })),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(e)) => Err(Error::io_at(&path, e)),
        }
    }
}

/// Serializes binding an agent endpoint with stopping the profile's login
/// job. The agent releases it after binding, while `daemon stop` holds it
/// from before its first connection through unload. The inode stays in place
/// and the OS releases the reservation even if its owner exits unexpectedly.
pub struct DaemonStartupLock;

impl DaemonStartupLock {
    pub fn try_acquire(data_dir: &Path) -> Result<Option<LockGuard>> {
        let path = data_dir.join("daemon-start.lock");
        let file = open_lock_file(&path)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(LockGuard { file })),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(e)) => Err(Error::io_at(&path, e)),
        }
    }
}

/// Serializes installing and removing the BroScribe agent skill and link
/// (`agents install|uninstall` and the app's automatic refresh), plus
/// `mcp enable|disable|register|unregister` and `mcp-registrations.json`
/// updates on `<data_dir>/agents.lock`, so a refresh rechecks `[agents]
/// skill_enabled` after any opt-out saved meanwhile and concurrent
/// registrations cannot overwrite each other.
pub struct AgentsLock;

impl AgentsLock {
    pub const WAIT: Duration = Duration::from_secs(30);

    /// Takes the lock, polling for up to `wait`, else `Error::LibraryBusy`.
    pub fn acquire(data_dir: &Path, wait: Duration) -> Result<LockGuard> {
        std::fs::create_dir_all(data_dir).map_err(|e| Error::io_at(data_dir, e))?;
        let path = data_dir.join("agents.lock");
        acquire_file(&path, &path, wait)
    }
}

const INITIAL_POLL: Duration = Duration::from_millis(1);
const MAX_POLL: Duration = Duration::from_millis(50);

pub(crate) fn open_lock_file(path: &Path) -> Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .map_err(|e| Error::io_at(path, e))
}

pub(crate) fn acquire_file(path: &Path, busy: &Path, wait: Duration) -> Result<LockGuard> {
    lock_file(open_lock_file(path)?, path, busy, wait)
}

/// Locks `file` (at `path`), polling for up to `wait`, else `library_busy`
/// naming `busy`.
fn lock_file(file: File, path: &Path, busy: &Path, wait: Duration) -> Result<LockGuard> {
    lock_until(path, busy, Instant::now() + wait, || file.try_lock())?;
    Ok(LockGuard { file })
}

fn lock_until(
    path: &Path,
    busy: &Path,
    deadline: Instant,
    try_lock: impl Fn() -> std::result::Result<(), TryLockError>,
) -> Result<()> {
    let mut poll = INITIAL_POLL;
    loop {
        match try_lock() {
            Ok(()) => return Ok(()),
            Err(TryLockError::WouldBlock) => {
                let now = Instant::now();
                if now >= deadline {
                    return Err(Error::LibraryBusy(busy.display().to_string()));
                }
                std::thread::sleep(poll.min(deadline - now));
                poll = (poll * 2).min(MAX_POLL);
            }
            Err(TryLockError::Error(e)) => return Err(Error::io_at(path, e)),
        }
    }
}

/// Shared/exclusive access lock on `<library>/.index/.access.lock`.
/// Normal reads, writes, probes and in-place rebuilds hold a shared lock
/// (zero contention between concurrent readers and writers). Only destructive
/// corrupt-index retirement and recreation acquires a non-blocking exclusive
/// lock, returning `Error::LibraryBusy` before any unlink if any connection
/// or probe is still active.
pub(crate) struct IndexAccessLock;

impl IndexAccessLock {
    pub(crate) const FILE: &str = ".access.lock";

    fn path(root: &Path) -> std::path::PathBuf {
        root.join(paths::INDEX_DIR).join(Self::FILE)
    }

    fn verify_path(root: &Path) -> Result<Option<std::path::PathBuf>> {
        let Some(store) = crate::cleanup::StoreRoot::open(root)? else {
            return Ok(None);
        };
        let path = Self::path(root);
        store
            .recheck(&path, std::fs::Metadata::is_file)
            .map_err(|(bad, why)| crate::cleanup::unproven(&bad, why.words()))?;
        Ok(Some(path))
    }

    /// Acquires a shared lock for reading or probing an existing database.
    /// Never creates `.index/`; returns `Ok(None)` if `.index/` is missing
    /// or read-only without an existing lock file.
    pub(crate) fn acquire_shared_existing(
        root: &Path,
        wait: Duration,
    ) -> Result<Option<LockGuard>> {
        let Some(path) = Self::verify_path(root)? else {
            return Ok(None);
        };
        if !root.join(paths::INDEX_DIR).is_dir() {
            return Ok(None);
        }
        let file = match OpenOptions::new().read(true).open(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => match open_lock_file(&path) {
                Ok(file) => file,
                Err(Error::Io { source, .. })
                    if matches!(
                        source.kind(),
                        std::io::ErrorKind::PermissionDenied
                            | std::io::ErrorKind::ReadOnlyFilesystem
                    ) =>
                {
                    return Ok(None);
                }
                Err(e) => return Err(e),
            },
            Err(e) => return Err(Error::io_at(&path, e)),
        };
        lock_until(
            &path,
            Path::new("search index"),
            Instant::now() + wait,
            || file.try_lock_shared(),
        )?;
        Ok(Some(LockGuard { file }))
    }

    /// Acquires a shared lock for a writable open or in-place rebuild,
    /// creating `.index/` and `.index/.access.lock` if needed.
    pub(crate) fn acquire_shared(root: &Path, wait: Duration) -> Result<LockGuard> {
        let path = Self::verify_path(root)?.unwrap_or_else(|| Self::path(root));
        let dir = root.join(paths::INDEX_DIR);
        crate::fsutil::create_dir_durable(&dir)?;
        let file = open_lock_file(&path)?;
        lock_until(
            &path,
            Path::new("search index"),
            Instant::now() + wait,
            || file.try_lock_shared(),
        )?;
        Ok(LockGuard { file })
    }

    /// Takes a non-blocking exclusive lock for destructive corrupt-index
    /// retirement and recreation. Returns `Error::LibraryBusy` immediately
    /// when any reader, writer, or probe still holds a shared lock.
    pub(crate) fn try_exclusive(root: &Path) -> Result<LockGuard> {
        let path = Self::verify_path(root)?.unwrap_or_else(|| Self::path(root));
        let dir = root.join(paths::INDEX_DIR);
        crate::fsutil::create_dir_durable(&dir)?;
        let file = open_lock_file(&path)?;
        match file.try_lock() {
            Ok(()) => Ok(LockGuard { file }),
            Err(TryLockError::WouldBlock) => Err(Error::LibraryBusy("search index".into())),
            Err(TryLockError::Error(e)) => Err(Error::io_at(&path, e)),
        }
    }
}

/// Proof that a lock (library, queue or app instance) is held; releases it on drop.
#[derive(Debug)]
pub struct LockGuard {
    file: File,
}

impl Drop for LockGuard {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn busy_after_wait_then_free_after_drop() {
        let dir = tempfile::tempdir().unwrap();
        let guard = LibraryLock::acquire(dir.path(), Duration::ZERO).unwrap();
        let start = Instant::now();
        let err = LibraryLock::acquire(dir.path(), Duration::from_millis(200)).unwrap_err();
        assert_eq!(err.code(), "library_busy");
        assert!(start.elapsed() >= Duration::from_millis(200));
        drop(guard);
        LibraryLock::acquire(dir.path(), Duration::ZERO).unwrap();
    }

    #[test]
    fn writer_probe_observes_library_lock_without_creating_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut probe = WriterProbe::new(dir.path());
        assert!(!probe.is_active());
        assert!(!dir.path().join(paths::LOCK_FILE).exists());

        let guard = LibraryLock::acquire(dir.path(), Duration::ZERO).unwrap();
        assert!(probe.is_active());
        drop(guard);
        assert!(!probe.is_active());
    }

    #[test]
    fn queue_lock_is_independent_of_library_lock() {
        let dir = tempfile::tempdir().unwrap();
        let lib = LibraryLock::acquire(dir.path(), Duration::ZERO).unwrap();
        let q = QueueLock::acquire(dir.path(), Duration::ZERO).unwrap();
        assert!(dir.path().join(".queue/.lock").is_file());
        let err = QueueLock::acquire(dir.path(), Duration::ZERO).unwrap_err();
        assert_eq!(err.code(), "library_busy");
        drop((lib, q));
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_run_folder_is_refused_and_its_target_keeps_its_mode() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let (data, shared) = (dir.path().join("data"), dir.path().join("shared"));
        std::fs::create_dir(&data).unwrap();
        std::fs::create_dir(&shared).unwrap();
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink(&shared, data.join(RUN_DIR)).unwrap();

        let refused = AppInstanceLock::try_acquire(&data).err().unwrap();
        assert!(refused.to_string().ends_with("is not a plain folder"));
        let mode = std::fs::metadata(&shared).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755);
        assert_eq!(std::fs::read_dir(&shared).unwrap().count(), 0);
    }

    #[test]
    fn second_app_instance_is_refused_until_the_first_drops() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let first = AppInstanceLock::try_acquire(&data).unwrap().unwrap();
        assert!(data.join("run/app.lock").is_file());
        let start = Instant::now();
        assert!(AppInstanceLock::try_acquire(&data).unwrap().is_none());
        assert!(start.elapsed() < Duration::from_secs(1), "zero wait");
        drop(first);
        assert!(AppInstanceLock::try_acquire(&data).unwrap().is_some());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(data.join("run"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o700);
        }
    }
}
