//! Library change notifications, so views refresh after CLI or worker writes.
//!
//! Implementations feed raw file-system paths to a [`ChangeDebouncer`], which
//! keeps only the paths views care about (see [`LibraryChangeFilter`]) and
//! reports them in batches after [`DEBOUNCE`] of quiet.

use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use broscribe_core::activity::CleanupReceipt;
use broscribe_core::cleanup::PENDING_FILE;
use broscribe_core::config::CONFIG_FILE;
use broscribe_core::paths::{INDEX_DB, INDEX_DIR, PEOPLE_DIR, QUEUE_DIR};
use broscribe_core::queue::JOB_JSON;

use crate::{Error, Result};

/// Quiet period before a batch of changes is reported.
pub const DEBOUNCE: Duration = Duration::from_millis(500);

/// Longest a batch is held while changes keep arriving.
pub const MAX_BATCH_DELAY: Duration = Duration::from_secs(2);

/// Called on a watcher thread with the changed items, deduplicated and sorted:
/// meeting folders (`<root>/YYYY/MM/<name>`), `<root>/people`,
/// `<root>/.index/broscribe.sqlite`, or `<root>` itself when everything should
/// be reloaded (events were dropped).
pub type ChangeCallback = Box<dyn Fn(Vec<PathBuf>) + Send>;

pub trait LibraryWatcher: Send + Sync {
    /// Watches the library at `root` until the handle is stopped or dropped.
    fn watch(&self, root: &Path, on_change: ChangeCallback) -> Result<Box<dyn WatchHandle>>;
}

/// A running watch. Dropping it also stops watching.
pub trait WatchHandle: Send {
    /// Stops watching; no callback runs after this returns.
    fn stop(self: Box<Self>);
}

/// Typed classification of a library or data-dir change, shared between the
/// platform watcher filter and the app's change aggregator so path parsing
/// rules exist in one place.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LibraryChange {
    Root,
    Config,
    ModelsConfig,
    ModelsDir,
    People,
    Pending(PathBuf),
    Index,
    Queue,
    QueueJob(String),
    Meeting(PathBuf),
}

impl LibraryChange {
    /// Reconstructs the canonical path reported by [`ChangeCallback`].
    pub fn to_path(&self, root: &Path) -> PathBuf {
        match self {
            Self::Root => root.to_path_buf(),
            Self::Config => root.join(CONFIG_FILE),
            Self::ModelsConfig => root.join("models.toml"),
            Self::ModelsDir => root.join("models"),
            Self::People => root.join(PEOPLE_DIR),
            Self::Pending(rel) => root.join(rel),
            Self::Index => root.join(INDEX_DB),
            Self::Queue => root.join(QUEUE_DIR),
            Self::QueueJob(job) => root.join(QUEUE_DIR).join(job).join(JOB_JSON),
            Self::Meeting(rel) => root.join(rel),
        }
    }
}

/// Maps raw changed paths to the library items views refresh.
///
/// Queue job directory creation/removal is reported as `.queue` to wake idle
/// workers. Replacements of job.json keep that path so Activity can refresh
/// without waking the scheduler for every lease heartbeat.
#[derive(Clone, Debug)]
pub struct LibraryChangeFilter {
    root: PathBuf,
    /// The root as the OS reports it (symlinks resolved, e.g. `/private/var`).
    canonical_root: PathBuf,
}

impl LibraryChangeFilter {
    pub fn new(root: &Path) -> Self {
        let canonical_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        Self {
            root: root.to_path_buf(),
            canonical_root,
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn canonical_root(&self) -> &Path {
        &self.canonical_root
    }

    /// Classifies a raw filesystem path into a typed [`LibraryChange`], if
    /// relevant to views or workers.
    pub fn classify_change(&self, changed: &Path) -> Option<LibraryChange> {
        let rel = changed
            .strip_prefix(&self.canonical_root)
            .or_else(|_| changed.strip_prefix(&self.root))
            .ok()?;
        let parts: Vec<&str> = rel
            .components()
            .map(|c| match c {
                Component::Normal(s) => s.to_str(),
                _ => None,
            })
            .collect::<Option<_>>()?;
        match parts.as_slice() {
            [file] if *file == CONFIG_FILE => Some(LibraryChange::Config),
            ["models.toml"] => Some(LibraryChange::ModelsConfig),
            ["models"] => Some(LibraryChange::ModelsDir),
            ["models", entry] => {
                if entry.ends_with(".lock") && self.root.join("models").join(entry).is_file() {
                    None
                } else {
                    Some(LibraryChange::ModelsDir)
                }
            }
            ["models", _id, file, ..] if *file != ".partial" => Some(LibraryChange::ModelsDir),
            [".model-replacements"] | [".model-replacements", ..] => Some(LibraryChange::ModelsDir),
            [first, ..] if *first == PEOPLE_DIR => Some(LibraryChange::People),
            // Pending removals (Activity's "needs attention" rows), written
            // and removed by any process.
            [file] if *file == PENDING_FILE => Some(LibraryChange::Pending(PathBuf::from(file))),
            [QUEUE_DIR, job] if !job.starts_with('.') => Some(LibraryChange::Queue),
            [QUEUE_DIR, job, JOB_JSON] if !job.starts_with('.') => {
                Some(LibraryChange::QueueJob((*job).to_owned()))
            }
            [CleanupReceipt::DIR, file] if CleanupReceipt::file_profile(file).is_some() => Some(
                LibraryChange::Pending(Path::new(CleanupReceipt::DIR).join(file)),
            ),
            [dir, file] if *dir == INDEX_DIR => {
                if CleanupReceipt::file_profile(file).is_some() {
                    return Some(LibraryChange::Pending(Path::new(INDEX_DIR).join(file)));
                }
                let db = Path::new(INDEX_DB).file_name()?.to_str()?;
                let base = file
                    .strip_suffix("-wal")
                    .or_else(|| file.strip_suffix("-journal"))
                    .unwrap_or(*file);
                (base == db).then_some(LibraryChange::Index)
            }
            [year, month, name, ..]
                if is_digits(year, 4) && is_digits(month, 2) && !name.starts_with('.') =>
            {
                Some(LibraryChange::Meeting(
                    [*year, *month, *name].iter().collect(),
                ))
            }
            _ => None,
        }
    }

    /// Classifies an already-reported library-relative path (such as one
    /// emitted by [`ChangeDebouncer`], including empty root rescans and
    /// coalesced `.queue` paths) into a typed [`LibraryChange`].
    pub fn classify_reported(rel: &Path) -> Option<LibraryChange> {
        let parts: Vec<&str> = rel
            .components()
            .filter_map(|c| match c {
                Component::Normal(s) => s.to_str(),
                _ => None,
            })
            .collect();
        match parts.as_slice() {
            [] => Some(LibraryChange::Root),
            [first, ..] if *first == PEOPLE_DIR => Some(LibraryChange::People),
            [file] if *file == PENDING_FILE => Some(LibraryChange::Pending(PathBuf::from(file))),
            [dir, file]
                if (*dir == INDEX_DIR || *dir == CleanupReceipt::DIR)
                    && CleanupReceipt::file_profile(file).is_some() =>
            {
                Some(LibraryChange::Pending(Path::new(dir).join(file)))
            }
            [first, file]
                if *first == INDEX_DIR && (file.ends_with("-shm") || *file == ".access.lock") =>
            {
                // SQLite's shared-memory index and the index access lock:
                // readers touch them too, and neither holds data of its own.
                // A commit always changes the database or its `-wal` as well.
                None
            }
            [first, ..] if *first == INDEX_DIR => Some(LibraryChange::Index),
            [QUEUE_DIR, job, JOB_JSON] => Some(LibraryChange::QueueJob((*job).to_owned())),
            [first, ..] if *first == QUEUE_DIR => Some(LibraryChange::Queue),
            [year, month, name, ..] if is_digits(year, 4) && is_digits(month, 2) => Some(
                LibraryChange::Meeting([*year, *month, *name].iter().collect()),
            ),
            _ => None,
        }
    }

    /// The item to report for a change at `changed`, if any.
    pub fn classify(&self, changed: &Path) -> Option<PathBuf> {
        self.classify_change(changed)
            .map(|change| change.to_path(&self.root))
    }
}

fn is_digits(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| b.is_ascii_digit())
}

/// A raw change fed to a [`ChangeDebouncer`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RawChange {
    Path(PathBuf),
    /// Events were lost; everything must be reloaded.
    Rescan,
}

/// Collects raw changes on its own thread and reports filtered batches after
/// [`DEBOUNCE`] of quiet (or [`MAX_BATCH_DELAY`] under constant change).
pub struct ChangeDebouncer {
    tx: Option<Sender<RawChange>>,
    thread: Option<JoinHandle<()>>,
}

impl ChangeDebouncer {
    pub fn spawn(filter: LibraryChangeFilter, on_change: ChangeCallback) -> Result<Self> {
        Self::spawn_with(filter, DEBOUNCE, MAX_BATCH_DELAY, on_change)
    }

    pub fn spawn_with(
        filter: LibraryChangeFilter,
        quiet: Duration,
        max_delay: Duration,
        on_change: ChangeCallback,
    ) -> Result<Self> {
        let (tx, rx) = mpsc::channel::<RawChange>();
        let thread = std::thread::Builder::new()
            .name("broscribe-library-watch".into())
            .spawn(move || {
                let classify = |change: RawChange| match change {
                    RawChange::Path(p) => filter.classify(&p),
                    RawChange::Rescan => Some(filter.root().to_path_buf()),
                };
                loop {
                    let Ok(first) = rx.recv() else { return };
                    let Some(first) = classify(first) else {
                        continue;
                    };
                    let mut batch = BTreeSet::from([first]);
                    let now = Instant::now();
                    let latest = now + max_delay;
                    let mut due = latest.min(now + quiet);
                    let mut disconnected = false;
                    loop {
                        let left = due.saturating_duration_since(Instant::now());
                        if left.is_zero() {
                            break;
                        }
                        match rx.recv_timeout(left) {
                            // An ignored path never extends the quiet period.
                            Ok(change) => {
                                if let Some(item) = classify(change) {
                                    batch.insert(item);
                                    due = latest.min(Instant::now() + quiet);
                                }
                            }
                            Err(RecvTimeoutError::Timeout) => break,
                            Err(RecvTimeoutError::Disconnected) => {
                                disconnected = true;
                                break;
                            }
                        }
                    }
                    if disconnected {
                        // The watch is stopping: no callback after `stop`.
                        return;
                    }
                    on_change(batch.into_iter().collect());
                }
            })
            .map_err(|e| Error::Io {
                context: "starting the library watch thread".into(),
                source: e,
            })?;
        Ok(Self {
            tx: Some(tx),
            thread: Some(thread),
        })
    }

    /// A sender for raw changes; the debouncer ends once every sender
    /// (including its own) is dropped.
    pub fn sender(&self) -> Sender<RawChange> {
        self.tx.clone().expect("sender exists until drop")
    }

    /// Drops the debouncer's own sender and waits for its thread. Every other
    /// sender must already be gone, or this blocks until they are.
    pub fn shutdown(mut self) {
        self.finish();
    }

    fn finish(&mut self) {
        self.tx = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for ChangeDebouncer {
    fn drop(&mut self) {
        self.finish();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_library_paths() {
        let root = Path::new("/lib");
        let f = LibraryChangeFilter {
            root: root.into(),
            canonical_root: "/private/lib".into(),
        };
        let meeting = root.join("2026/11/2026-11-14-1000-sync-abc123");
        assert_eq!(
            f.classify(Path::new(
                "/private/lib/2026/11/2026-11-14-1000-sync-abc123/meeting.json"
            )),
            Some(meeting.clone())
        );
        assert_eq!(
            f.classify(&root.join("2026/11/2026-11-14-1000-sync-abc123")),
            Some(meeting)
        );
        assert_eq!(
            f.classify(&root.join("people/p-1/person.md")),
            Some(root.join("people"))
        );
        assert_eq!(f.classify(&root.join("people")), Some(root.join("people")));
        assert_eq!(
            f.classify(&root.join(".index/broscribe.sqlite-wal")),
            Some(root.join(".index/broscribe.sqlite"))
        );
        for ignored in [
            ".lock",
            ".queue/j-1/lease.tmp",
            ".queue",
            ".index/other.tmp",
            "2026",
            "2026/11",
            "2026/11/.tmp-x",
            "notes/x.md",
        ] {
            assert_eq!(f.classify(&root.join(ignored)), None, "{ignored}");
        }
        assert_eq!(f.classify(Path::new("/elsewhere/2026/11/x")), None);
        // R20B-2: the pending removals (Activity's rows), written and
        // removed by any process, reach the app.
        assert_eq!(
            f.classify(&root.join(PENDING_FILE)),
            Some(root.join(PENDING_FILE))
        );
    }

    #[test]
    fn r55_cleanup_receipt_changes_reach_activity() {
        let filter = LibraryChangeFilter::new(Path::new("/lib"));
        let receipt = PathBuf::from(format!(
            "/lib/.index/cleanup-receipt-future-kind-{}.json",
            "a".repeat(64)
        ));
        assert_eq!(filter.classify(&receipt), Some(receipt));
    }

    #[test]
    fn queue_directory_changes_wake_workers_without_heartbeat_noise() {
        let filter = LibraryChangeFilter::new(Path::new("/lib"));
        assert_eq!(
            filter.classify(Path::new("/lib/.queue/j-123")),
            Some("/lib/.queue".into())
        );
        assert_eq!(
            filter.classify(Path::new("/lib/.queue/j-123/job.json")),
            Some("/lib/.queue/j-123/job.json".into())
        );
        assert_eq!(filter.classify(Path::new("/lib/.queue/.lock")), None);
    }

    #[test]
    fn debouncer_batches_and_filters() {
        let (tx, rx) = mpsc::channel();
        let deb = ChangeDebouncer::spawn_with(
            LibraryChangeFilter::new(Path::new("/lib")),
            Duration::from_millis(50),
            Duration::from_secs(5),
            Box::new(move |paths| tx.send(paths).unwrap()),
        )
        .unwrap();
        let s = deb.sender();
        s.send(RawChange::Path("/lib/.lock".into())).unwrap();
        s.send(RawChange::Path("/lib/people/a/person.md".into()))
            .unwrap();
        s.send(RawChange::Path("/lib/people/b/person.md".into()))
            .unwrap();
        s.send(RawChange::Path("/lib/2026/01/m/meeting.json".into()))
            .unwrap();
        let batch = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(
            batch,
            vec![
                PathBuf::from("/lib/2026/01/m"),
                PathBuf::from("/lib/people")
            ]
        );
        let record = PathBuf::from("/lib/.queue/j/job.json");
        s.send(RawChange::Path(record.clone())).unwrap();
        s.send(RawChange::Rescan).unwrap();
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            vec![PathBuf::from("/lib"), record]
        );
        drop(s);
        deb.shutdown();
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn ignored_changes_do_not_delay_a_batch() {
        let (tx, rx) = mpsc::channel();
        let deb = ChangeDebouncer::spawn_with(
            LibraryChangeFilter::new(Path::new("/lib")),
            Duration::from_millis(300),
            Duration::from_secs(60),
            Box::new(move |paths| tx.send(paths).unwrap()),
        )
        .unwrap();
        let s = deb.sender();
        s.send(RawChange::Path("/lib/people/a/person.md".into()))
            .unwrap();
        let started = Instant::now();
        let batch = loop {
            assert!(started.elapsed() < Duration::from_secs(5), "still held");
            s.send(RawChange::Path("/lib/.lock".into())).unwrap();
            if let Ok(batch) = rx.recv_timeout(Duration::from_millis(10)) {
                break batch;
            }
        };
        assert_eq!(batch, vec![PathBuf::from("/lib/people")]);
    }

    #[test]
    fn classifies_profile_data_dir_config_and_model_paths() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("models/speech.lock")).unwrap();
        std::fs::write(root.join("models/parakeet.lock"), b"").unwrap();
        let f = LibraryChangeFilter::new(root);

        assert_eq!(
            f.classify(&root.join(CONFIG_FILE)),
            Some(root.join(CONFIG_FILE))
        );
        assert_eq!(
            f.classify(&root.join("models.toml")),
            Some(root.join("models.toml"))
        );
        assert_eq!(f.classify(&root.join("models")), Some(root.join("models")));
        assert_eq!(
            f.classify(&root.join("models/parakeet/.verified")),
            Some(root.join("models"))
        );
        assert_eq!(
            f.classify(&root.join("models/.custom/.verified")),
            Some(root.join("models"))
        );
        assert_eq!(
            f.classify(&root.join("models/speech.lock/.verified")),
            Some(root.join("models"))
        );
        // Existing directory whose custom ID ends with `.lock` is NOT a standalone lock file.
        assert_eq!(
            f.classify(&root.join("models/speech.lock")),
            Some(root.join("models"))
        );
        // Deleted directory whose custom ID ends with `.lock` still reports model change.
        std::fs::remove_dir(root.join("models/speech.lock")).unwrap();
        assert_eq!(
            f.classify(&root.join("models/speech.lock")),
            Some(root.join("models"))
        );
        assert_eq!(
            f.classify(&root.join(".model-replacements/parakeet")),
            Some(root.join("models"))
        );
        assert_eq!(
            f.classify(&root.join(".model-replacements")),
            Some(root.join("models"))
        );

        // Existing standalone regular `.lock` file, `.partial` staging, and `config.lock` are ignored.
        assert_eq!(f.classify(&root.join("models/parakeet.lock")), None);
        assert_eq!(
            f.classify(&root.join("models/parakeet/.partial/tmp.bin")),
            None
        );
        assert_eq!(f.classify(&root.join("config.lock")), None);
    }
}
