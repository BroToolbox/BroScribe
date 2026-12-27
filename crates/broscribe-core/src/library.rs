//! The library folder: meetings, people and voiceprints on disk.
//!
//! Reads never lock. A read that loads many meetings lists the meeting
//! folders once ([`MeetingLookup`]) and still reads each `meeting.json` as
//! it is when loaded. Every write goes through [`Library::write`], which
//! holds the single-writer lock for one transaction ([`WriteTx`]).
//!
//! A transaction remembers what it looked up, as hints it re-validates
//! against the files before use: meeting folders by ID (one folder scan per
//! transaction instead of one per lookup) and the people lookup used to
//! render `meeting.md` (re-read only when a `person.md` changed). It also
//! lists the meetings and people it changes in the index's pending-repair
//! list before changing them (see [`crate::index::Index::repair_pending`]).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::OsString;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

mod merge_recovery;

use crate::index::IndexItem;
use crate::lock::{LibraryLock, LockGuard};
use crate::process::ProcessProbe;
use crate::render::{
    MeetingMdIdentity, PeopleLookup, parse_person_md, read_meeting_md_identity, render_meeting_md,
    render_pending_meeting_md, render_person_md,
};
use crate::schema::{
    self, Meeting, Person, RecordingState, SCHEMA_VERSION, VOICEPRINTS_SCHEMA_VERSION, Voiceprint,
    Voiceprints,
};
use crate::{Error, MeetingId, PersonId, Result, fsutil, ledger, paths};

#[cfg(test)]
thread_local! {
    /// Test hook: the next [`WriteTx::save_meeting`] on this thread stops
    /// right after writing `meeting.json`, as a crash there would.
    pub(crate) static FAIL_AFTER_MEETING_JSON: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The same, but the writer dies there instead of returning.
    pub(crate) static CRASH_AFTER_MEETING_JSON: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Test hook: runs once right after writing `meeting.md` and before writing/skipping templates.
    static AFTER_MEETING_MD: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    static PERSON_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(any(test, all(debug_assertions, feature = "test-no-fsync")))]
thread_local! {
    static MEETING_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static TRANSCRIPT_READS: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
    static SCAN_MEETING_FOLDERS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static MONTH_LISTINGS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[doc(hidden)]
#[cfg(any(test, all(debug_assertions, feature = "test-no-fsync")))]
pub fn meeting_reads() -> usize {
    MEETING_READS.get()
}

/// How many segments and words this thread's meeting loads kept.
#[doc(hidden)]
#[cfg(any(test, all(debug_assertions, feature = "test-no-fsync")))]
pub fn transcript_reads() -> (usize, usize) {
    TRANSCRIPT_READS.get()
}

#[cfg(any(test, all(debug_assertions, feature = "test-no-fsync")))]
pub(crate) fn add_meeting_reads(n: usize) {
    MEETING_READS.set(MEETING_READS.get() + n);
}

#[cfg(any(test, all(debug_assertions, feature = "test-no-fsync")))]
pub(crate) fn add_transcript_reads(segments: usize, words: usize) {
    let (s, w) = TRANSCRIPT_READS.get();
    TRANSCRIPT_READS.set((s + segments, w + words));
}

#[doc(hidden)]
#[cfg(any(test, all(debug_assertions, feature = "test-no-fsync")))]
pub fn scan_meeting_folders_count() -> usize {
    SCAN_MEETING_FOLDERS.get()
}

#[doc(hidden)]
#[cfg(any(test, all(debug_assertions, feature = "test-no-fsync")))]
pub fn month_listings_count() -> usize {
    MONTH_LISTINGS.get()
}

#[doc(hidden)]
#[cfg(any(test, all(debug_assertions, feature = "test-no-fsync")))]
pub fn reset_read_counters() {
    MEETING_READS.set(0);
    TRANSCRIPT_READS.set((0, 0));
    SCAN_MEETING_FOLDERS.set(0);
    MONTH_LISTINGS.set(0);
}

#[doc(hidden)]
#[cfg(any(test, all(debug_assertions, feature = "test-no-fsync")))]
pub(crate) fn note_month_listing() {
    MONTH_LISTINGS.set(MONTH_LISTINGS.get() + 1);
}

#[cfg(test)]
pub(crate) fn person_reads() -> usize {
    PERSON_READS.get()
}

/// Runs `read` over `dirs` on up to 8 threads. The results keep their order.
pub(crate) fn read_each<T: Send>(dirs: &[PathBuf], read: impl Fn(&Path) -> T + Sync) -> Vec<T> {
    let workers = if dirs.len() >= 16 {
        std::thread::available_parallelism()
            .map_or(1, |n| n.get())
            .clamp(1, 8)
    } else {
        1
    };
    if workers == 1 {
        return dirs.iter().map(|dir| read(dir)).collect();
    }
    let read = &read;
    let chunks = dirs.chunks(dirs.len().div_ceil(workers));
    let mut results: Vec<(Vec<T>, usize, (usize, usize))> =
        chunks.clone().map(|_| (Vec::new(), 0, (0, 0))).collect();
    std::thread::scope(|s| {
        for (chunk, slot) in chunks.zip(&mut results) {
            s.spawn(move || {
                #[cfg(any(test, all(debug_assertions, feature = "test-no-fsync")))]
                let (reads_before, (segs_before, words_before)) =
                    (meeting_reads(), transcript_reads());
                slot.0 = chunk.iter().map(|dir| read(dir)).collect();
                #[cfg(any(test, all(debug_assertions, feature = "test-no-fsync")))]
                {
                    slot.1 = meeting_reads() - reads_before;
                    let (segs_after, words_after) = transcript_reads();
                    slot.2 = (segs_after - segs_before, words_after - words_before);
                }
            });
        }
    });
    let mut out = Vec::with_capacity(dirs.len());
    for (items, _reads, _transcript) in results {
        #[cfg(any(test, all(debug_assertions, feature = "test-no-fsync")))]
        {
            add_meeting_reads(_reads);
            add_transcript_reads(_transcript.0, _transcript.1);
        }
        out.extend(items);
    }
    out
}

/// A file that could not be read and was left out of a listing.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct SkippedFile {
    pub path: PathBuf,
    pub error: String,
}

#[derive(Clone, Debug)]
pub struct Library {
    root: PathBuf,
    lock_wait: Duration,
    cleanup_profile: Option<PathBuf>,
    pub(crate) cleanup_data_dir: Option<PathBuf>,
    copied_profile: bool,
    profile_binding: (bool, Option<crate::maintenance::ProfileLocation>),
    queue_profile: Option<String>,
    playback_destination: Option<String>,
    pub(crate) playback_cache_root: Option<PathBuf>,
    previous_playback_destinations: Vec<String>,
    managed_media_roots: Vec<PathBuf>,
    // Library clones moved into background writers retain their profile admission.
    _mode_lease: Option<std::sync::Arc<crate::maintenance::ModeLease>>,
}

impl Library {
    /// Opens (and creates if needed) the library at `root`. For commands that
    /// write. Read-only commands should use [`Library::open_existing`] so a
    /// mistyped path does not create an empty library.
    pub fn open(root: impl Into<PathBuf>) -> Result<Self> {
        let root = root.into();
        for dir in [paths::PEOPLE_DIR, paths::QUEUE_DIR, paths::INDEX_DIR] {
            fsutil::create_dir_durable(&root.join(dir))?;
        }
        Ok(Self::at(root))
    }

    /// Opens an existing library without creating anything; `not_found` when
    /// `root` has no people, meeting tree, index or library ledgers.
    /// Read-only commands should use this instead of [`Library::open`].
    pub fn open_existing(root: impl Into<PathBuf>) -> Result<Self> {
        let root = root.into();
        let exists = root.join(paths::PEOPLE_DIR).is_dir()
            || root.join(paths::ACTIONS_JSON).is_file()
            || root.join(paths::INDEX_DIR).is_dir()
            || subdirs(&root)?.iter().any(|d| is_digits(d, 4))
            || has_library_ledgers(&root)?;
        if exists {
            Ok(Self::at(root))
        } else {
            Err(Error::NotFound(format!("library {}", root.display())))
        }
    }

    fn at(root: PathBuf) -> Self {
        Self {
            root,
            lock_wait: LibraryLock::DEFAULT_WAIT,
            _mode_lease: None,
            cleanup_profile: None,
            cleanup_data_dir: None,
            copied_profile: false,
            profile_binding: (true, None),
            queue_profile: None,
            playback_destination: None,
            playback_cache_root: None,
            previous_playback_destinations: Vec::new(),
            managed_media_roots: Vec::new(),
        }
    }

    /// Keeps normal-profile admission through every clone, including a clone
    /// made after coercion to `&Library` by a background-writing helper.
    pub fn with_mode_lease(
        mut self,
        admission: std::sync::Arc<crate::maintenance::ModeLease>,
    ) -> Result<Self> {
        admission.require_normal()?;
        self = self.with_cleanup_profile(admission.data_dir());
        self._mode_lease = Some(admission);
        Ok(self)
    }

    pub fn with_cleanup_profile(mut self, data_dir: &Path) -> Self {
        let path = crate::fsutil::stable_path(data_dir);
        self.cleanup_data_dir = Some(path.clone());
        let journals = crate::lifecycle::journal_root(&path);
        self.copied_profile = journals != path.join(crate::lifecycle::JOURNAL_DIR);
        self.profile_binding = crate::maintenance::profile_binding(&path).unwrap_or((false, None));
        self.cleanup_profile = Some(journals);
        self.queue_profile = crate::maintenance::profile_id(&path)
            .ok()
            .flatten()
            .map(|id| crate::schema::sha256_hex(id.as_bytes()));
        self.playback_destination = None;
        self.playback_cache_root = None;
        self.previous_playback_destinations.clear();
        self
    }

    /// Binds playback to the cache's stable path, even if it is not created yet.
    pub fn with_playback_cache(mut self, cache: &Path) -> Self {
        self.playback_cache_root = Some(cache.to_owned());
        if let Some(profile) = &self.queue_profile {
            let destination = |path: &Path| {
                let mut identity = profile.as_bytes().to_vec();
                identity.extend_from_slice(path.as_os_str().as_encoded_bytes());
                crate::schema::sha256_hex(&identity)
            };
            self.playback_destination = Some(destination(cache));
            self.previous_playback_destinations = self
                .profile_binding
                .1
                .iter()
                .flat_map(|binding| binding.previous_locations(cache))
                .map(|path| destination(&path))
                .collect();
        }
        self
    }

    pub(crate) fn job_profile(&self) -> Option<&str> {
        self.queue_profile.as_deref()
    }

    pub(crate) fn playback_destination(&self) -> Option<&str> {
        self.playback_destination.as_deref().or(self.job_profile())
    }

    pub fn cleanup_data_dir(&self) -> Option<&Path> {
        self.cleanup_data_dir.as_deref()
    }

    /// `[calendar] use_invitees_for_suggestions` of the profile this library
    /// is bound to, for library operations that rank speakers without a
    /// config in hand. On (the default) when unbound or the config doesn't
    /// load, as before the setting existed.
    pub fn invitees_for_suggestions(&self) -> bool {
        self.cleanup_data_dir
            .as_deref()
            .and_then(|data_dir| crate::config::Config::load(data_dir).ok())
            .is_none_or(|config| config.calendar.invitees_for_suggestions())
    }

    pub(crate) fn cleanup_profile(&self) -> Option<&Path> {
        self.cleanup_profile.as_deref()
    }

    pub(crate) fn copied_profile(&self) -> bool {
        self.copied_profile
    }

    pub fn profile_location_confirmed(&self) -> bool {
        self.profile_binding.0
    }

    pub fn require_confirmed_profile_location(&self) -> Result<()> {
        if self.profile_location_confirmed() {
            return Ok(());
        }
        Err(crate::Error::Service {
            code: "profile_location_unconfirmed",
            message: "BroScribe couldn't confirm which folder owns these recordings. Restore access to the original profile, then restart BroScribe Agent.".into(),
        })
    }

    pub(crate) fn profile_copied_at(&self) -> Option<chrono::DateTime<chrono::FixedOffset>> {
        self.profile_binding
            .1
            .as_ref()
            .and_then(|binding| binding.copied_at)
    }

    /// Resolves an owned recording job against its current journal root.
    /// Keep the original queue input intact so its ledger mark stays valid.
    pub fn recording_job_journal(&self, job: &crate::queue::Job, session: &str) -> Option<PathBuf> {
        if !self.can_run_job(job) {
            return None;
        }
        self.resolve_recording_job_journal(job, session)
    }

    fn resolve_recording_job_journal(
        &self,
        job: &crate::queue::Job,
        session: &str,
    ) -> Option<PathBuf> {
        let journal = job.recording_journal(session)?;
        let Some(root) = self.cleanup_profile() else {
            return Some(journal.to_owned());
        };
        if job.profile.is_some()
            && let Some(binding) = &self.profile_binding.1
        {
            let current = root.join(session);
            let mut stable = None;
            if binding.previous_locations(&current).any(|old| {
                old == journal || old == *stable.get_or_insert_with(|| fsutil::stable_path(journal))
            }) {
                return (fsutil::stable_path(&current) == current).then_some(current);
            }
        }
        crate::cleanup::journal_in_profile(journal, root).then(|| journal.to_owned())
    }

    pub fn matches_recording_job_journal(
        &self,
        job: &crate::queue::Job,
        session: &str,
        dir: &Path,
    ) -> bool {
        self.recording_job_journal(job, session)
            .is_some_and(|path| fsutil::stable_path(&path) == fsutil::stable_path(dir))
    }

    pub(crate) fn profile_claims_error(&self) -> Option<&'static str> {
        self._mode_lease
            .as_ref()
            .and_then(|lease| lease.profile_claims_error())
    }

    pub(crate) fn previous_cleanup_profiles(&self) -> impl Iterator<Item = PathBuf> + '_ {
        self.profile_binding
            .1
            .iter()
            .flat_map(|binding| {
                self.cleanup_profile()
                    .into_iter()
                    .flat_map(|path| binding.previous_locations(path))
            })
            .filter(|journal| {
                // Path-only records may use a proven former location only while
                // it is vacant. A new profile there can have written new records.
                let depth = if self.copied_profile() { 3 } else { 1 };
                journal.ancestors().nth(depth).is_some_and(|root| {
                    std::fs::symlink_metadata(root)
                        .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
                })
            })
    }

    pub(crate) fn for_cleanup_journal(root: &Path, journal: &Path) -> Self {
        let lib = Self::at(root.to_owned());
        for data_dir in [journal.parent(), journal.ancestors().nth(3)]
            .into_iter()
            .flatten()
        {
            let data_dir_path = fsutil::stable_path(data_dir);
            let expected = data_dir_path.join(journal.strip_prefix(data_dir).expect("ancestor"));
            let bound = lib.clone().with_cleanup_profile(&data_dir_path);
            if bound.cleanup_profile() == Some(&expected) && bound.profile_location_confirmed() {
                return bound;
            }
        }
        lib
    }

    /// Old recording jobs still name their owning journal. A non-copy
    /// profile can resume other jobs that predate profile ownership.
    pub fn can_run_job(&self, job: &crate::queue::Job) -> bool {
        if !self.profile_location_confirmed()
            || job
                .profile
                .as_deref()
                .is_some_and(|owner| Some(owner) != self.job_profile())
        {
            return false;
        }
        // A playback key is meeting/hash[/destination]. The cache destination
        // scopes the request independently of its owner.
        if job.kind == crate::queue::PLAYBACK_KIND
            && job.key.splitn(3, '/').nth(2).is_some_and(|destination| {
                Some(destination) != self.playback_destination()
                    && !(job.profile.is_some()
                        && self
                            .previous_playback_destinations
                            .iter()
                            .any(|old| old == destination))
            })
        {
            return false;
        }
        if !matches!(
            job.kind.as_str(),
            crate::queue::RECORD_FINAL_KIND | crate::queue::RECORD_PROVISIONAL_KIND
        ) {
            return job.profile.is_some() || !self.copied_profile();
        }
        if self.cleanup_profile().is_none() {
            return true;
        }
        job.input["session_id"]
            .as_str()
            .is_some_and(|session| self.resolve_recording_job_journal(job, session).is_some())
    }

    pub fn with_managed_media_roots(mut self, roots: impl IntoIterator<Item = PathBuf>) -> Self {
        self.managed_media_roots.extend(roots);
        self
    }

    /// Media in a library or app storage can disappear during cleanup.
    pub fn is_managed_media(&self, path: &Path) -> Result<bool> {
        let path = path
            .canonicalize()
            .map_err(|error| Error::io_at(path, error))?;
        for root in std::iter::once(&self.root).chain(&self.managed_media_roots) {
            if crate::cleanup::canonical_if_present(root)?
                .is_some_and(|root| path.starts_with(root))
            {
                return Ok(true);
            }
        }
        // A closed library can still own the file while its index is being
        // rebuilt. Look for its storage directories or durable records.
        for parent in path.ancestors().skip(1) {
            if [paths::PEOPLE_DIR, paths::QUEUE_DIR]
                .iter()
                .all(|dir| parent.join(dir).is_dir())
                || has_library_ledgers(parent)?
                || (parent.parent().is_some_and(|month| {
                    is_digits(month, 2) && month.parent().is_some_and(|year| is_digits(year, 4))
                }) && canonical_file_present(&parent.join(paths::MEETING_JSON))?)
                || crate::maintenance::profile_id(parent)?.is_some()
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// How long [`Library::write`] waits for the lock (default 5 s).
    pub fn with_lock_wait(mut self, wait: Duration) -> Self {
        self.lock_wait = wait;
        self
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Runs `f` while holding the library lock (waits up to the lock wait, then
    /// `library_busy`). Never nest calls: the lock is per open file handle.
    /// When `f` ends (with a result or an error), the meetings and people it
    /// changed and then indexed come off the index's pending-repair list.
    pub fn write<T>(&self, f: impl FnOnce(&mut WriteTx<'_>) -> Result<T>) -> Result<T> {
        self.write_checked(|| Ok(()), f)
    }

    /// Checks request admission after acquiring the writer lock, before any
    /// index bootstrap or durable mutation. `check` must only inspect the
    /// caller's cancellation/admission state; it must not acquire other locks.
    /// Once admitted, the transaction and its durable follow-ups may finish.
    pub fn write_checked<T>(
        &self,
        check: impl FnOnce() -> Result<()>,
        f: impl FnOnce(&mut WriteTx<'_>) -> Result<T>,
    ) -> Result<T> {
        self.write_admitted(check, |tx, ()| f(tx))
    }

    /// Admit a multi-step operation before it starts taking its own writer
    /// transactions. The check is read-only and cannot take the writer again.
    pub fn admit<A>(&self, check: impl FnOnce() -> Result<A>) -> Result<A> {
        let _guard = LibraryLock::acquire(&self.root, self.lock_wait)?;
        check()
    }

    /// Resolve writer admission before index bootstrap, then use that
    /// exact snapshot in the transaction.
    pub fn write_admitted<A, T>(
        &self,
        check: impl FnOnce() -> Result<A>,
        f: impl FnOnce(&mut WriteTx<'_>, A) -> Result<T>,
    ) -> Result<T> {
        let guard = LibraryLock::acquire(&self.root, self.lock_wait)?;
        self.write_locked(guard, None, check, f)
    }

    /// Take a batch turn without passing ordinary writers queued at .lock.
    pub fn write_batch_turn<T>(&self, f: impl FnOnce(&mut WriteTx<'_>) -> Result<T>) -> Result<T> {
        let guard = LibraryLock::acquire_batch_turn(&self.root, self.lock_wait)?;
        self.write_locked(guard, None, || Ok(()), |tx, ()| f(tx))
    }

    /// Only the deletion planner and executor for this exact meeting can
    /// proceed when its missing meeting.json prevents merge recovery.
    pub(crate) fn write_for_meeting_cleanup<T>(
        &self,
        id: &MeetingId,
        check: impl FnOnce() -> Result<()>,
        f: impl FnOnce(&mut WriteTx<'_>) -> Result<T>,
    ) -> Result<T> {
        let guard = LibraryLock::acquire(&self.root, self.lock_wait)?;
        self.write_locked(guard, Some(id), check, |tx, ()| f(tx))
    }

    fn write_locked<A, T>(
        &self,
        guard: LockGuard,
        cleanup: Option<&MeetingId>,
        check: impl FnOnce() -> Result<A>,
        f: impl FnOnce(&mut WriteTx<'_>, A) -> Result<T>,
    ) -> Result<T> {
        let admitted = check()?;
        // Bootstrap before the first mutation: opening after the first meeting
        // is saved would mistake a new library for a deleted-index recovery.
        // Existing meeting files still make a recreated index incomplete.
        if !crate::index::Index::path(&self.root).is_file() {
            crate::index::Index::open(&self.root)?;
        }
        let mut tx = WriteTx {
            lib: self,
            _guard: guard,
            state: Mutex::new(TxState::default()),
            review_edit: None,
            learning_search_confirmation: None,
        };
        merge_recovery::recover(&tx, cleanup)?;
        if let Err(error) = crate::ledger::migrate_library(&tx) {
            tracing::warn!(
                code = error.code(),
                "couldn't build the library's file ledgers yet"
            );
        }
        let out = f(&mut tx, admitted);
        tx.finish_index();
        out
    }

    // ---- meetings (read) ----

    /// Every meeting folder (`YYYY/MM/<name>/` containing `meeting.json`), sorted.
    pub fn list_meeting_dirs(&self) -> Result<Vec<PathBuf>> {
        let mut out = Vec::new();
        for dir in self.list_meeting_folders()? {
            if canonical_file_present(&dir.join(paths::MEETING_JSON))? {
                out.push(dir);
            }
        }
        Ok(out)
    }

    /// Every meeting with its own folder, in ID order, for callers that go on
    /// to change what they find. Saves go by ID, so a folder that is not the
    /// meeting's own ([`is_meeting_home`]) is left out: what it holds would
    /// replace the current meeting. One without an ID in its name is not even
    /// read. A meeting or calendar branch that cannot be read is an error
    /// item, so each caller decides whether to go on.
    pub fn meeting_homes<'a>(
        &'a self,
        load: impl Fn(&Self, &Path) -> Result<Meeting> + 'a,
    ) -> Result<impl Iterator<Item = Result<(PathBuf, Meeting)>> + 'a> {
        let (skipped, dirs) = self.home_dirs()?;
        let homes = dirs.into_iter().filter_map(move |dir| {
            let home = Self::load_home(&dir, |dir| load(self, dir)).transpose()?;
            Some(home.map(|meeting| (dir, meeting)))
        });
        Ok(skipped.into_iter().map(Err).chain(homes))
    }

    /// What `pick` keeps of each meeting [`Self::meeting_homes`] lists, in
    /// the same order. Read in parallel, without their segments.
    pub(crate) fn pick_meeting_homes<T: Send>(
        &self,
        pick: impl Fn(Meeting) -> Option<T> + Sync,
    ) -> Result<Vec<Result<T>>> {
        let (skipped, dirs) = self.home_dirs()?;
        let picked = read_each(&dirs, |dir| {
            Self::load_home(dir, |dir| self.load_meeting_without_segments_at(dir))
                .map(|home| home.and_then(&pick))
                .transpose()
        });
        Ok(skipped
            .into_iter()
            .map(Err)
            .chain(picked.into_iter().flatten())
            .collect())
    }

    /// What `pick` keeps of each meeting [`Self::meeting_homes`] lists, in the
    /// same deterministic ID order. Probed and transformed in bounded parallel
    /// waves; branch-listing and per-meeting errors are returned as `Err`
    /// items so callers can collect or skip them without aborting the scan.
    pub fn filter_map_meeting_homes<T: Send>(
        &self,
        probe: impl Fn(&Self, &Path) -> Result<Meeting> + Sync,
        pick: impl Fn(&Self, &Path, Meeting) -> Result<Option<T>> + Sync,
    ) -> Result<Vec<Result<T>>> {
        let (skipped, dirs) = self.home_dirs()?;
        let picked = read_each(&dirs, |dir| {
            Self::load_home(dir, |dir| probe(self, dir))
                .and_then(|home| {
                    home.map(|meeting| pick(self, dir, meeting))
                        .transpose()
                        .map(Option::flatten)
                })
                .transpose()
        });
        Ok(skipped
            .into_iter()
            .map(Err)
            .chain(picked.into_iter().flatten())
            .collect())
    }

    fn load_home(
        dir: &Path,
        load: impl FnOnce(&Path) -> Result<Meeting>,
    ) -> Result<Option<Meeting>> {
        let found = Self::load_meeting_candidate_with(dir, load)?;
        Ok(found.filter(|meeting| is_meeting_home(dir, &meeting.id)))
    }

    /// The branches that cannot be read, and every folder named after a
    /// meeting ID, in ID order.
    fn home_dirs(&self) -> Result<(Vec<Error>, Vec<PathBuf>)> {
        let mut skipped = Vec::new();
        let mut dirs = self.scan_meeting_folders(&mut skipped)?;
        dirs.retain(|dir| {
            let named = crate::lifecycle::meeting_id_of_folder(dir).is_some();
            if !named {
                tracing::warn!("skipping a meeting folder without an ID in its name");
            }
            named
        });
        dirs.sort_by_cached_key(|dir| crate::lifecycle::meeting_id_of_folder(dir));
        Ok((skipped, dirs))
    }

    /// The folders that keep a save of one of `ids` from choosing its own, by
    /// the writer's rule ([`WriteTx::meeting_dir`]), for a plan that names
    /// them all.
    pub(crate) fn conflicting_homes<'a>(
        &self,
        ids: impl IntoIterator<Item = &'a MeetingId>,
    ) -> Result<Vec<PathBuf>> {
        let lookup = self.meeting_lookup_for_repair(&mut Vec::new())?;
        let mut out = Vec::new();
        for id in ids {
            let mut homes: Vec<_> = lookup.candidate_dirs(id).map(Path::to_owned).collect();
            if homes.len() > 1 {
                homes.retain(|dir| {
                    self.load_meeting_candidate_without_segments(dir)
                        .map_or(true, |meeting| may_hold_meeting(dir, id, meeting.as_ref()))
                });
            }
            if homes.len() > 1 {
                out.append(&mut homes);
            }
        }
        Ok(out)
    }

    /// The meeting tree's folders, sorted, including unpublished folders
    /// and folders whose canonical file cannot be inspected.
    pub fn list_meeting_folders(&self) -> Result<Vec<PathBuf>> {
        let mut skipped = Vec::new();
        let folders = self.scan_meeting_folders(&mut skipped)?;
        skipped.into_iter().next().map_or(Ok(folders), Err)
    }

    /// Keep readable branches available for scoped lookups and retention.
    pub fn scan_meeting_folders(&self, skipped: &mut Vec<Error>) -> Result<Vec<PathBuf>> {
        self.scan_meeting_folders_since(None, skipped)
    }

    /// Meeting folders from `(year, month)` onward, recording any unreadable
    /// year or month directory in `skipped` without touching older branches.
    pub fn scan_meeting_folders_since(
        &self,
        since: Option<(i32, u32)>,
        skipped: &mut Vec<Error>,
    ) -> Result<Vec<PathBuf>> {
        #[cfg(any(test, all(debug_assertions, feature = "test-no-fsync")))]
        SCAN_MEETING_FOLDERS.set(SCAN_MEETING_FOLDERS.get() + 1);
        let mut out = Vec::new();
        for year in subdirs(&self.root)? {
            let Some(year_num) = dir_digits(&year, 4) else {
                continue;
            };
            if since.is_some_and(|(y, _)| (year_num as i32) < y) {
                continue;
            }
            let months = match subdirs(&year) {
                Ok(months) => months,
                Err(error) => {
                    skipped.push(error);
                    continue;
                }
            };
            for month in months {
                let Some(month_num) = dir_digits(&month, 2) else {
                    continue;
                };
                if since.is_some_and(|(y, m)| (year_num as i32, month_num) < (y, m)) {
                    continue;
                }
                #[cfg(any(test, all(debug_assertions, feature = "test-no-fsync")))]
                note_month_listing();
                match subdirs(&month) {
                    Ok(dirs) => out.extend(dirs),
                    Err(error) => skipped.push(error),
                }
            }
        }
        out.sort();
        Ok(out)
    }

    /// The meeting IDs the meeting folders' names end with (`-<6 hex>`),
    /// sorted and deduplicated, without reading any `meeting.json`; loading
    /// one ([`Self::load_meeting`]) verifies it.
    pub fn list_meeting_ids(&self) -> Result<Vec<MeetingId>> {
        let mut out: Vec<MeetingId> = self
            .list_meeting_dirs()?
            .iter()
            .filter_map(|dir| {
                let name = dir.file_name()?.to_str()?;
                let (_, hex) = name.rsplit_once('-')?;
                MeetingId::parse(&format!("m-{hex}")).ok()
            })
            .collect();
        out.sort();
        out.dedup();
        Ok(out)
    }

    fn find_meeting_with<T>(
        &self,
        id: &MeetingId,
        load: impl Fn(&Path) -> Result<Option<Meeting>>,
        extract: impl FnOnce(PathBuf, Meeting) -> T,
    ) -> Result<T> {
        let suffix = format!("-{}", id.short_hex());
        let mut skipped = Vec::new();
        for dir in self.scan_meeting_folders(&mut skipped)? {
            let matches_name = dir
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(&suffix));
            if matches_name
                && let Some(meeting) = load(&dir)?
                && meeting.id == *id
            {
                return Ok(extract(dir, meeting));
            }
        }
        Err(skipped
            .into_iter()
            .next()
            .unwrap_or_else(|| Error::NotFound(format!("meeting {id}"))))
    }

    /// The folder of meeting `id` (matched by the short ID suffix, verified
    /// against `meeting.json`).
    pub fn meeting_dir(&self, id: &MeetingId) -> Result<PathBuf> {
        self.find_meeting_with(
            id,
            |d| self.load_meeting_candidate_without_segments(d),
            |d, _| d,
        )
    }

    pub fn meeting_exists(&self, id: &MeetingId) -> Result<bool> {
        match self.meeting_dir(id) {
            Ok(_) => Ok(true),
            Err(Error::NotFound(_)) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Whether no meeting folder matching `id` exists on disk (even one
    /// without `meeting.json`, e.g., mid-restore) and no calendar branch was
    /// unreadable. Returns `Ok(false)` whenever the folder exists or absence
    /// cannot be proved.
    pub fn meeting_folder_absent(&self, id: &MeetingId) -> Result<bool> {
        let mut skipped = Vec::new();
        let folders = self.scan_meeting_folders(&mut skipped)?;
        if !skipped.is_empty() {
            return Ok(false);
        }
        Ok(!folders
            .iter()
            .any(|dir| crate::lifecycle::meeting_id_of_folder(dir).as_ref() == Some(id)))
    }

    /// The lexicographically first candidate meeting folder matching `id`'s
    /// short hex suffix without opening `meeting.json`, or `None` when none
    /// exists or a calendar branch could not be listed (callers fall back to
    /// authoritative lookup).
    pub fn first_meeting_candidate_dir(&self, id: &MeetingId) -> Result<Option<PathBuf>> {
        let suffix = format!("-{}", id.short_hex());
        let mut skipped = Vec::new();
        let folders = self.scan_meeting_folders(&mut skipped)?;
        if !skipped.is_empty() {
            return Ok(None);
        }
        Ok(folders.into_iter().find(|dir| {
            dir.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(&suffix))
        }))
    }

    pub fn load_meeting(&self, id: &MeetingId) -> Result<Meeting> {
        self.find_meeting_with(id, |d| self.load_meeting_candidate(d), |_, m| m)
    }

    /// [`Self::load_meeting`] without retaining `segments[*].words`, for
    /// read-only consumers that never inspect word timestamps or save back.
    /// Scans candidate folders and returns the verified record in a single read.
    pub fn load_meeting_without_words(&self, id: &MeetingId) -> Result<Meeting> {
        self.find_meeting_without_words(id).map(|(_, m)| m)
    }

    /// Like [`Self::load_meeting_without_words`], also returning the meeting's
    /// folder from the same single read.
    pub fn find_meeting_without_words(&self, id: &MeetingId) -> Result<(PathBuf, Meeting)> {
        self.find_meeting_with(
            id,
            |d| self.load_meeting_candidate_without_words(d),
            |d, m| (d, m),
        )
    }

    fn find_meeting_versioned(
        &self,
        id: &MeetingId,
        load: impl Fn(&Path) -> Result<Option<Meeting>>,
    ) -> Result<(PathBuf, Option<crate::cleanup::FileVersion>, Meeting)> {
        let root = crate::cleanup::StoreRoot::open(&self.root).ok().flatten();
        let version_of = |dir: &Path| {
            root.as_ref()
                .and_then(|root| root.file_version(&dir.join(paths::MEETING_JSON)))
        };
        let version = std::cell::Cell::new(None);
        self.find_meeting_with(
            id,
            |d| {
                let before = version_of(d);
                let loaded = load(d)?;
                if loaded.as_ref().is_some_and(|m| m.id == *id) {
                    let after = version_of(d);
                    version.set(before.filter(|v| after == Some(*v)));
                }
                Ok(loaded)
            },
            |d, m| (d, version.get(), m),
        )
    }

    /// Like [`Self::find_meeting_without_words`], also returning the
    /// `meeting.json` [`crate::cleanup::FileVersion`] when the same regular
    /// file inside the library root bracketed the read.
    pub fn find_meeting_without_words_versioned(
        &self,
        id: &MeetingId,
    ) -> Result<(PathBuf, Option<crate::cleanup::FileVersion>, Meeting)> {
        self.find_meeting_versioned(id, |d| self.load_meeting_candidate_without_words(d))
    }

    /// [`Self::load_meeting`] without retaining `segments` (validates every
    /// segment, word, and overlap entry while discarding allocations). Never
    /// save the returned [`Meeting`] back to disk.
    pub fn load_meeting_without_segments(&self, id: &MeetingId) -> Result<Meeting> {
        self.find_meeting_without_segments(id).map(|(_, m)| m)
    }

    /// Regular-file version of `dir/meeting.json` reached inside the library
    /// root without following symlinks.
    pub fn meeting_json_version(&self, dir: &Path) -> Option<crate::cleanup::FileVersion> {
        crate::cleanup::StoreRoot::open(&self.root)
            .ok()
            .flatten()
            .and_then(|root| root.file_version(&dir.join(paths::MEETING_JSON)))
    }

    /// Like [`Self::find_meeting_without_segments`], also returning the
    /// `meeting.json` [`crate::cleanup::FileVersion`] when the same regular
    /// file inside the library root bracketed the read.
    pub fn find_meeting_without_segments_versioned(
        &self,
        id: &MeetingId,
    ) -> Result<(PathBuf, Option<crate::cleanup::FileVersion>, Meeting)> {
        self.find_meeting_versioned(id, |d| self.load_meeting_candidate_without_segments(d))
    }

    /// Like [`Self::load_meeting_without_segments`], also returning the
    /// meeting's folder from the same single read.
    pub fn find_meeting_without_segments(&self, id: &MeetingId) -> Result<(PathBuf, Meeting)> {
        self.find_meeting_with(
            id,
            |d| self.load_meeting_candidate_without_segments(d),
            |d, m| (d, m),
        )
    }

    fn load_meeting_candidate_with(
        dir: &Path,
        load: impl FnOnce(&Path) -> Result<Meeting>,
    ) -> Result<Option<Meeting>> {
        if !canonical_file_present(&dir.join(paths::MEETING_JSON))? {
            return Ok(None);
        }
        match load(dir) {
            Ok(meeting) => Ok(Some(meeting)),
            Err(Error::NotFound(_)) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Reads a canonical meeting when present. An unpublished folder
    /// returns `None`; a failure to inspect or read the record is an error.
    pub fn load_meeting_candidate(&self, dir: &Path) -> Result<Option<Meeting>> {
        Self::load_meeting_candidate_with(dir, |d| self.load_meeting_at(d))
    }

    /// Reads a canonical meeting when present, skipping word-level timestamps.
    /// Read-only callers that never persist the returned [`Meeting`] avoid
    /// allocating millions of [`schema::Word`] entries while preserving full
    /// JSON and schema validation.
    pub fn load_meeting_candidate_without_words(&self, dir: &Path) -> Result<Option<Meeting>> {
        Self::load_meeting_candidate_with(dir, |d| self.load_meeting_without_words_at(d))
    }

    /// Reads a canonical meeting when present, validating and discarding
    /// `segments` (including `words` and `speech_overlap`) to avoid allocating
    /// transcript text when only metadata or identity references are inspected.
    pub fn load_meeting_candidate_without_segments(&self, dir: &Path) -> Result<Option<Meeting>> {
        Self::load_meeting_candidate_with(dir, |d| self.load_meeting_without_segments_at(d))
    }

    /// Reads `meeting.json`, migrated in memory to the current schema;
    /// `schema` error if a newer BroScribe wrote it. Speaker groups that break
    /// an invariant (a hand-edited file) are ignored with a review note,
    /// never an error (`ops::sanitize_overlay`).
    pub fn load_meeting_at(&self, dir: &Path) -> Result<Meeting> {
        #[cfg(any(test, all(debug_assertions, feature = "test-no-fsync")))]
        MEETING_READS.set(MEETING_READS.get() + 1);
        let path = dir.join(paths::MEETING_JSON);
        let mut meeting =
            schema::migrate_meeting(fsutil::read_json(&path)?).map_err(|error| match error {
                Error::Schema(why) => Error::Schema(format!("{}: {why}", path.display())),
                error => error,
            })?;
        #[cfg(any(test, all(debug_assertions, feature = "test-no-fsync")))]
        {
            let (segments, words) = TRANSCRIPT_READS.get();
            TRANSCRIPT_READS.set((
                segments + meeting.segments.len(),
                words
                    + meeting
                        .segments
                        .iter()
                        .map(|s| s.words.len())
                        .sum::<usize>(),
            ));
        }
        crate::ops::sanitize_overlay(&mut meeting);
        Ok(meeting)
    }

    /// [`Self::load_meeting_at`] without retaining `segments[*].words`.
    /// Validates every word entry while discarding allocations; never save the
    /// returned [`Meeting`] back to disk.
    pub fn load_meeting_without_words_at(&self, dir: &Path) -> Result<Meeting> {
        let mut meeting = schema::with_skip_segment_words(|| self.load_meeting_at(dir))?;
        meeting.words_stripped = true;
        Ok(meeting)
    }

    /// [`Self::load_meeting_at`] without retaining `segments` (validates every
    /// segment, word, and overlap entry while discarding allocations). Never
    /// save the returned [`Meeting`] back to disk.
    pub fn load_meeting_without_segments_at(&self, dir: &Path) -> Result<Meeting> {
        let mut meeting = schema::with_skip_segments(|| self.load_meeting_at(dir))?;
        meeting.words_stripped = true;
        Ok(meeting)
    }

    /// A lookup of meetings by ID for one read operation that loads many
    /// (see [`MeetingLookup`]): lists the meeting folders once, now.
    pub fn meeting_lookup(&self) -> Result<MeetingLookup<'_>> {
        Ok(MeetingLookup {
            lib: self,
            dirs: dirs_by_hex(self.list_meeting_dirs()?),
        })
    }

    /// A repair must still be able to inspect candidates in accessible branches.
    pub(crate) fn meeting_lookup_for_repair(
        &self,
        skipped: &mut Vec<Error>,
    ) -> Result<MeetingLookup<'_>> {
        Ok(MeetingLookup {
            lib: self,
            dirs: dirs_by_hex(self.scan_meeting_folders(skipped)?),
        })
    }

    /// Scans the meeting tree once into a lookup that serves accessible
    /// meetings in O(1) while preserving inspection errors for inaccessible
    /// year/month branches and retaining each scanned month's entry names.
    pub fn meeting_lookup_tolerant(&self) -> Result<TolerantMeetingLookup<'_>> {
        #[cfg(any(test, all(debug_assertions, feature = "test-no-fsync")))]
        SCAN_MEETING_FOLDERS.set(SCAN_MEETING_FOLDERS.get() + 1);
        let mut dirs = Vec::new();
        let mut skipped_error: Option<Arc<Error>> = None;
        let mut year_errors: HashMap<String, Arc<Error>> = HashMap::new();
        let mut month_entries: HashMap<
            (String, String),
            std::result::Result<Vec<OsString>, Arc<Error>>,
        > = HashMap::new();

        for year in subdirs(&self.root)? {
            if !is_digits(&year, 4) {
                continue;
            }
            let year_name = year
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let months = match subdirs(&year) {
                Ok(months) => months,
                Err(error) => {
                    let stored = Arc::new(error);
                    if skipped_error.is_none() {
                        skipped_error = Some(Arc::clone(&stored));
                    }
                    year_errors.insert(year_name, stored);
                    continue;
                }
            };
            for month in months {
                if !is_digits(&month, 2) {
                    continue;
                }
                let month_name = month
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                #[cfg(any(test, all(debug_assertions, feature = "test-no-fsync")))]
                note_month_listing();
                match read_month_dir(&month) {
                    Ok((child_dirs, names)) => {
                        dirs.extend(child_dirs);
                        month_entries.insert((year_name.clone(), month_name), Ok(names));
                    }
                    Err(error) => {
                        let stored = Arc::new(error);
                        if skipped_error.is_none() {
                            skipped_error = Some(Arc::clone(&stored));
                        }
                        month_entries.insert((year_name.clone(), month_name), Err(stored));
                    }
                }
            }
        }
        dirs.sort();
        Ok(TolerantMeetingLookup {
            lookup: MeetingLookup {
                lib: self,
                dirs: dirs_by_hex(dirs),
            },
            skipped_error,
            year_errors,
            month_entries,
        })
    }

    /// A random meeting ID not used in this library: no meeting folder ends
    /// with it, no older marker reserves it, and no readable pending entry
    /// names it for deletion. A damaged pending list remains in Activity for
    /// repair while new meetings can still be imported.
    pub fn new_meeting_id(&self) -> Result<MeetingId> {
        let used: Vec<String> = self
            .list_meeting_folders()?
            .iter()
            .filter_map(|d| d.file_name()?.to_str().map(str::to_owned))
            .collect();
        let pending = crate::cleanup::pending_entries(self.root()).unwrap_or_else(|error| {
            tracing::warn!(
                code = error.code(),
                "The pending removal list couldn't be read. Continuing with a new meeting."
            );
            Vec::new()
        });
        loop {
            let id = MeetingId::random();
            let suffix = format!("-{}", id.short_hex());
            if !used.iter().any(|n| n.ends_with(&suffix))
                && !crate::lifecycle::legacy_deletion_pending(self.root(), &id)?
                && !pending.iter().any(|entry| {
                    matches!(&entry.target, crate::cleanup::Target::Meeting(reserved) if reserved == &id)
                })
            {
                return Ok(id);
            }
        }
    }

    /// Path of the meeting's recording while it is available.
    pub fn meeting_audio_path(&self, meeting: &Meeting) -> Result<Option<PathBuf>> {
        let Some(rec) = meeting.recording.as_ref() else {
            return Ok(None);
        };
        if rec.state != RecordingState::Available {
            return Ok(None);
        }
        if rec.path.is_absolute() {
            return Ok(Some(rec.path.clone()));
        }
        Ok(Some(self.meeting_dir(&meeting.id)?.join(&rec.path)))
    }

    // ---- people (read) ----

    pub fn people_dir(&self) -> PathBuf {
        self.root.join(paths::PEOPLE_DIR)
    }

    pub fn person_dir(&self, id: &PersonId) -> PathBuf {
        self.people_dir().join(id.as_str())
    }

    /// Every readable person with a `person.md`, sorted by ID. Unreadable or
    /// invalid files are skipped and logged; see
    /// [`Library::list_people_with_skipped`].
    pub fn list_people(&self) -> Result<Vec<Person>> {
        let (people, skipped) = self.list_people_with_skipped()?;
        for s in &skipped {
            let person = s
                .path
                .parent()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str())
                .unwrap_or("unknown");
            tracing::warn!(person, "skipping unreadable person file");
        }
        Ok(people)
    }

    /// Every readable person, sorted by ID, plus the `person.md` files that
    /// could not be read or parsed.
    pub fn list_people_with_skipped(&self) -> Result<(Vec<Person>, Vec<SkippedFile>)> {
        let mut out = Vec::new();
        let mut skipped = Vec::new();
        for dir in subdirs(&self.people_dir())? {
            let Some(id) = dir
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| PersonId::parse(n).ok())
            else {
                continue;
            };
            let path = dir.join(paths::PERSON_MD);
            let person = canonical_file_present(&path)
                .and_then(|present| present.then(|| self.load_person(&id)).transpose());
            match person {
                Ok(Some(person)) => out.push(person),
                Ok(None) => {}
                Err(error) => skipped.push(SkippedFile {
                    path,
                    error: error.to_string(),
                }),
            }
        }
        out.sort_by(|a, b| a.id.cmp(&b.id));
        Ok((out, skipped))
    }

    pub fn load_person(&self, id: &PersonId) -> Result<Person> {
        Ok(self.load_person_with_notes(id)?.0)
    }

    pub fn load_person_with_notes(&self, id: &PersonId) -> Result<(Person, String)> {
        #[cfg(test)]
        PERSON_READS.set(PERSON_READS.get() + 1);
        let path = self.person_dir(id).join(paths::PERSON_MD);
        let text = match fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                return Err(Error::NotFound(format!("person {id}")));
            }
            Err(e) => return Err(Error::io_at(&path, e)),
        };
        let (person, notes) = parse_person_md(&text)?;
        if person.id != *id {
            return Err(Error::Schema(format!(
                "{} holds person {}",
                path.display(),
                person.id
            )));
        }
        Ok((person, notes))
    }

    /// A random person ID not used in this library.
    pub fn new_person_id(&self) -> PersonId {
        loop {
            let id = PersonId::random();
            if !self.person_dir(&id).exists()
                && !crate::ops::merge_redirect_path(self.root(), &id).exists()
            {
                return id;
            }
        }
    }

    /// The person's voiceprints; empty when the file does not exist; `schema`
    /// error if a newer BroScribe wrote it.
    pub fn load_voiceprints(&self, id: &PersonId) -> Result<Voiceprints> {
        let path = self.person_dir(id).join(paths::VOICEPRINTS_JSON);
        match fsutil::read_json::<Voiceprints>(&path) {
            Ok(v) => {
                schema::check_voiceprints_schema_version(v.schema_version)?;
                Ok(v)
            }
            Err(Error::NotFound(_)) => Ok(Voiceprints::empty(id.clone())),
            Err(e) => Err(e),
        }
    }

    /// [`Self::load_voiceprints`] to change and save them. A save goes to the
    /// person the file names, so one that names somebody else is refused.
    pub fn load_own_voiceprints(&self, id: &PersonId) -> Result<Voiceprints> {
        let voiceprints = self.load_voiceprints(id)?;
        crate::ops::validate_voiceprints_owner(id, &voiceprints)?;
        Ok(voiceprints)
    }

    /// Counts a person's stored voiceprints without allocating base64 vectors,
    /// using the same schema-version default and field validation as
    /// [`Self::voiceprint_summary`].
    pub fn voiceprint_count(&self, id: &PersonId) -> Result<usize> {
        self.voiceprint_summary(id).map(|(_, count, _)| count)
    }

    /// Lightweight voiceprint metadata summary `(owner_id, count, has_enrollment)`
    /// without allocating base64 embedding vectors, while preserving the
    /// canonical `Voiceprints` v1 schema default and required-field validation.
    pub fn voiceprint_summary(&self, id: &PersonId) -> Result<(PersonId, usize, bool)> {
        #[derive(Default)]
        struct IgnoredStr;
        impl<'de> serde::Deserialize<'de> for IgnoredStr {
            fn deserialize<D: serde::Deserializer<'de>>(
                deserializer: D,
            ) -> std::result::Result<Self, D::Error> {
                struct StrVisitor;
                impl serde::de::Visitor<'_> for StrVisitor {
                    type Value = IgnoredStr;
                    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                        f.write_str("a string")
                    }
                    fn visit_str<E: serde::de::Error>(
                        self,
                        _v: &str,
                    ) -> std::result::Result<IgnoredStr, E> {
                        Ok(IgnoredStr)
                    }
                }
                deserializer.deserialize_str(StrVisitor)
            }
        }
        #[derive(serde::Deserialize)]
        struct SourceSummary {
            kind: schema::VoiceprintKind,
            #[serde(default, rename = "meeting_id")]
            _meeting_id: Option<MeetingId>,
            #[serde(default, rename = "sha256")]
            _sha256: Option<IgnoredStr>,
            #[serde(rename = "start")]
            _start: f64,
            #[serde(rename = "end")]
            _end: f64,
            #[serde(default, rename = "ranges")]
            _ranges: Vec<[f32; 2]>,
            #[serde(default, rename = "speaker_id")]
            _speaker_id: Option<crate::SpeakerId>,
            #[serde(default, rename = "speaker_track")]
            _speaker_track: Option<IgnoredStr>,
            #[serde(default, rename = "speaker_namespace")]
            _speaker_namespace: IgnoredStr,
            #[serde(default, rename = "line")]
            _line: Option<schema::SegmentFingerprint>,
        }
        #[derive(serde::Deserialize)]
        struct VoiceprintEntrySummary {
            #[serde(rename = "id")]
            _id: IgnoredStr,
            #[serde(rename = "model")]
            _model: IgnoredStr,
            #[serde(rename = "dim")]
            _dim: usize,
            #[serde(rename = "vector_b64")]
            _vector_b64: IgnoredStr,
            source: SourceSummary,
            #[serde(default, rename = "device")]
            _device: Option<IgnoredStr>,
            #[serde(rename = "strength")]
            _strength: schema::Strength,
            #[serde(rename = "created_at")]
            _created_at: chrono::DateTime<chrono::FixedOffset>,
        }
        #[derive(serde::Deserialize)]
        struct VoiceprintsSummary {
            #[serde(default = "schema::v1")]
            schema_version: u32,
            person_id: PersonId,
            #[serde(default)]
            embeddings: Vec<VoiceprintEntrySummary>,
            #[serde(default, rename = "removed_confirmations")]
            _removed_confirmations: BTreeMap<String, schema::ConfirmationRemoval>,
        }
        let path = self.person_dir(id).join(paths::VOICEPRINTS_JSON);
        match fsutil::read_json::<VoiceprintsSummary>(&path) {
            Ok(v) => {
                schema::check_voiceprints_schema_version(v.schema_version)?;
                let count = v.embeddings.len();
                let enrolled = v
                    .embeddings
                    .iter()
                    .any(|e| e.source.kind == schema::VoiceprintKind::Enrollment);
                Ok((v.person_id, count, enrolled))
            }
            Err(Error::NotFound(_)) => Ok((id.clone(), 0, false)),
            Err(e) => Err(e),
        }
    }

    /// Case-insensitive e-mail match.
    pub fn find_person_by_email(&self, email: &str) -> Result<Option<Person>> {
        let email = fold(email);
        if email.is_empty() {
            return Ok(None);
        }
        Ok(self
            .list_people()?
            .into_iter()
            .find(|p| p.emails.iter().any(|e| fold(e) == email)))
    }

    /// Case-folded match on the name or an alias.
    pub fn find_person_by_name(&self, name: &str) -> Result<Option<Person>> {
        let name = fold(name);
        if name.is_empty() {
            return Ok(None);
        }
        Ok(self
            .list_people()?
            .into_iter()
            .find(|p| fold(&p.name) == name || p.aliases.iter().any(|a| fold(a) == name)))
    }

    /// The person flagged `is_self` ("Me"), if any.
    pub fn self_person(&self) -> Result<Option<Person>> {
        Ok(self.list_people()?.into_iter().find(|p| p.is_self))
    }

    pub fn people_lookup(&self) -> Result<PeopleLookup> {
        Ok(PeopleLookup::new(self.list_people()?))
    }

    /// Loads only the specified person profiles, matching [`Self::list_people`]
    /// semantics: checks that each `person.md` is a regular file and skips
    /// unreadable or malformed profiles so one broken profile never blocks a
    /// readable view.
    pub fn people_lookup_for_ids<'a>(
        &self,
        ids: impl IntoIterator<Item = &'a PersonId>,
    ) -> Result<PeopleLookup> {
        let unique: BTreeSet<&PersonId> = ids.into_iter().collect();
        let mut people = Vec::with_capacity(unique.len());
        for pid in unique {
            let path = self.person_dir(pid).join(paths::PERSON_MD);
            let person = canonical_file_present(&path)
                .and_then(|present| present.then(|| self.load_person(pid)).transpose());
            match person {
                Ok(Some(person)) => people.push(person),
                Ok(None) => {}
                Err(_) => {
                    tracing::warn!(person = pid.as_str(), "skipping unreadable person file");
                }
            }
        }
        Ok(PeopleLookup::new(people))
    }

    /// Collects every distinct [`PersonId`] referenced anywhere in `meeting`
    /// (speakers, suggestions, line attributions, participants, live
    /// attributions, enrichments and template results).
    pub fn referenced_person_ids(meeting: &Meeting) -> BTreeSet<PersonId> {
        let mut ids: BTreeSet<PersonId> = BTreeSet::new();
        for s in &meeting.speakers {
            if let Some(pid) = &s.person_id {
                ids.insert(pid.clone());
            }
            if let Some(sug) = &s.suggestion {
                ids.insert(sug.person_id.clone());
            }
            if let Some(promo) = &s.live_promotion {
                ids.insert(promo.person_id.clone());
            }
            if let Some(conflict) = &s.identity_conflict {
                ids.extend(conflict.people().cloned());
            }
            ids.extend(s.rejected_person_ids.iter().cloned());
        }
        for u in &meeting.utterance_people {
            ids.insert(u.person_id.clone());
        }
        for p in &meeting.participants {
            if let Some(pid) = &p.person_id {
                ids.insert(pid.clone());
            }
        }
        for r in &meeting.live_attributions {
            if let Some(pid) = &r.person_id {
                ids.insert(pid.clone());
            }
        }
        fn visit_placeholder_people(text: &str, ids: &mut BTreeSet<PersonId>) {
            // Mirror `render::map_placeholders` brace stepping: on a non-match
            // advance one byte past the opening `{` so malformed outer braces
            // (e.g. `{{{p-xxxxxx}}}` or `{{foo {{p-xxxxxx}}}}`) still discover
            // valid inner person placeholders.
            let mut rest = text;
            while let Some(start) = rest.find("{{") {
                let after = &rest[start + 2..];
                if let Some(end) = after.find("}}")
                    && let Ok(pid) = PersonId::parse(&after[..end])
                {
                    ids.insert(pid);
                    rest = &after[end + 2..];
                } else {
                    rest = &rest[start + 1..];
                }
            }
        }
        for enrichment in meeting
            .enrichment
            .iter()
            .chain(meeting.previous_enrichment.iter())
        {
            ids.extend(enrichment.line_people.values().cloned());
            visit_placeholder_people(&enrichment.summary, &mut ids);
            for decision in &enrichment.decisions {
                visit_placeholder_people(&decision.text, &mut ids);
                if let Some(by) = &decision.by_name {
                    visit_placeholder_people(by, &mut ids);
                }
            }
            for action in &enrichment.actions {
                visit_placeholder_people(&action.text, &mut ids);
                if let Some(owner) = &action.owner_name {
                    visit_placeholder_people(owner, &mut ids);
                }
            }
        }
        for template in meeting
            .template_results
            .iter()
            .chain(meeting.previous_template_results.values())
        {
            ids.extend(template.line_people.values().cloned());
            visit_placeholder_people(&template.markdown, &mut ids);
        }
        ids
    }

    /// Loads only the person profiles referenced anywhere by `meeting`,
    /// avoiding reading every `people/*/person.md` in large libraries when no
    /// name-based cross-library filter is active.
    pub fn people_lookup_for_meeting(&self, meeting: &Meeting) -> Result<PeopleLookup> {
        let ids = Self::referenced_person_ids(meeting);
        self.people_lookup_for_ids(ids.iter())
    }

    /// Prepares library-wide checks once for batch [`Self::preflight_meeting_record_update_with`]
    /// calls so planning across many meetings avoids reloading every `person.md`,
    /// reading the pending merge file, and canonicalizing the store root per meeting.
    pub fn prepare_meeting_update_preflight(&self) -> MeetingUpdatePreflight {
        MeetingUpdatePreflight {
            pending_source: crate::ops::pending_meeting_write_source(self),
            people_ok: self.people_lookup().map(|_| ()),
            store: crate::cleanup::StoreRoot::open(self.root()),
        }
    }

    /// Records predictable blockers to updating `meeting`'s canonical record.
    pub fn preflight_meeting_record_update(
        &self,
        dir: &Path,
        meeting: &Meeting,
        removal: &mut crate::cleanup::Removal,
    ) {
        let preflight = self.prepare_meeting_update_preflight();
        self.preflight_meeting_record_update_with(dir, meeting, removal, &preflight);
    }

    /// [`Self::preflight_meeting_record_update`] reusing hoisted library-wide checks.
    pub fn preflight_meeting_record_update_with(
        &self,
        dir: &Path,
        meeting: &Meeting,
        removal: &mut crate::cleanup::Removal,
        preflight: &MeetingUpdatePreflight,
    ) {
        removal.prepare_meeting_index(meeting.id.clone());
        let record = dir.join(paths::MEETING_JSON);
        if let Err(error) = &preflight.pending_source {
            removal.failed(error, &record);
        } else if let Err(error) = crate::ops::check_meeting_write_against(
            preflight
                .pending_source
                .as_ref()
                .ok()
                .and_then(Option::as_ref),
            meeting,
        )
        .and_then(|()| {
            crate::ops::check_overlay(meeting, None).map_err(|e| {
                Error::Internal(format!("{}: invalid speaker grouping: {e}", meeting.id))
            })
        }) {
            removal.failed(&error, &record);
        } else if let Err(error) = &preflight.people_ok {
            removal.failed(error, &record);
        }
        match &preflight.store {
            Ok(Some(store)) => {
                if let Err((path, reason)) = check_record_outputs(store, dir) {
                    removal.doubt(path, reason);
                } else if !matches!(removal.target(), crate::cleanup::Target::Recording(_)) {
                    // Person and voice removal still rewrite meetings after unlinking.
                    for name in [paths::MEETING_JSON, paths::MEETING_MD] {
                        let path = dir.join(name);
                        if let Ok(Some(file)) = store.check(&path, fs::Metadata::is_file)
                            && !fs::OpenOptions::new()
                                .write(true)
                                .open(file)
                                .and_then(|file| file.metadata())
                                .is_ok_and(|metadata| !metadata.permissions().readonly())
                        {
                            removal.doubt(path, crate::cleanup::Doubt::NotUpdated);
                        }
                    }
                }
            }
            Ok(None) => removal.doubt(&record, crate::cleanup::Doubt::NotUpdated),
            Err(error) => removal.failed(error, &record),
        }
    }

    /// The folders the library writes atomically into, where interrupted
    /// writes leave temporaries ([`fsutil::orphan_temps`]): the library
    /// root (the re-resolution checkpoint), each meeting folder and its
    /// `templates/`, each `people/<id>/`, the forget tombstones
    /// (`people/.forgotten`), the live-decision sidecars (`.live/`) and
    /// `.index/`, all written under the library lock. Read only: takes no
    /// lock and creates nothing (listed folders may be missing).
    pub fn temp_dirs(&self) -> Result<Vec<PathBuf>> {
        let mut dirs = vec![self.root.clone()];
        for dir in self.list_meeting_dirs()? {
            dirs.push(dir.join(paths::MEETING_TEMPLATES_DIR));
            dirs.push(dir);
        }
        dirs.push(self.people_dir());
        dirs.extend(subdirs(&self.people_dir())?);
        dirs.push(self.root.join(crate::ops::FORGOTTEN_DIR));
        dirs.push(self.root.join(crate::live_identity::LIVE_DIR));
        dirs.push(self.root.join(paths::INDEX_DIR));
        Ok(dirs)
    }
}

/// Meeting folders by ID, listed once for one read operation that loads many
/// meetings ([`Library::meeting_lookup`]), so each load does not scan every
/// meeting folder again as [`Library::load_meeting`] does. Takes no lock.
///
/// Only the folder listing is kept: every [`Self::load`] reads the
/// meeting's `meeting.json` as it is then, so writes made while the lookup
/// is held are seen. Meetings created after the listing are not found;
/// take a new lookup for each operation.
pub struct MeetingLookup<'a> {
    lib: &'a Library,
    dirs: HashMap<String, Vec<PathBuf>>,
}

impl MeetingLookup<'_> {
    /// Canonical-file candidates by directory suffix, before verifying their
    /// contents. Repair fingerprints these even when it cannot read a meeting.
    pub(crate) fn candidate_dirs(&self, id: &MeetingId) -> impl Iterator<Item = &Path> {
        self.dirs
            .get(id.short_hex())
            .into_iter()
            .flatten()
            .map(PathBuf::as_path)
    }

    /// The meeting as [`Library::load_meeting`] reads it: the listed
    /// folders whose names end with its short ID are read in order, and
    /// only one whose `meeting.json` holds this ID is returned (an
    /// unreadable candidate is an error, as there). `not_found` when none
    /// does, including when its folder was removed since the listing.
    pub fn load(&self, id: &MeetingId) -> Result<Meeting> {
        Ok(self.find(id)?.1)
    }

    /// [`Self::load`] with the folder the meeting was read from.
    pub fn find(&self, id: &MeetingId) -> Result<(PathBuf, Meeting)> {
        self.find_with(id, |dir| self.lib.load_meeting_at(dir))
    }

    /// [`Self::find`] without deserializing `segments[*].words`, for read-only
    /// consumers (index repair, review snapshots).
    pub fn find_without_words(&self, id: &MeetingId) -> Result<(PathBuf, Meeting)> {
        self.find_with(id, |dir| self.lib.load_meeting_without_words_at(dir))
    }

    /// [`Self::find`] without retaining `segments`, for read-only consumers
    /// that need only metadata.
    pub fn find_without_segments(&self, id: &MeetingId) -> Result<(PathBuf, Meeting)> {
        self.find_with(id, |dir| self.lib.load_meeting_without_segments_at(dir))
    }

    fn find_with(
        &self,
        id: &MeetingId,
        load: impl Fn(&Path) -> Result<Meeting>,
    ) -> Result<(PathBuf, Meeting)> {
        for dir in self.candidate_dirs(id) {
            if !canonical_file_present(&dir.join(paths::MEETING_JSON))? {
                continue;
            }
            let meeting = load(dir)?;
            if meeting.id == *id {
                return Ok((dir.to_owned(), meeting));
            }
        }
        Err(Error::NotFound(format!("meeting {id}")))
    }
}

/// Cached outcome of loading one candidate meeting folder within a single
/// batched read operation.
pub(crate) enum CachedCandidate {
    Absent,
    NotRegularFile,
    Loaded(Box<Meeting>),
    LoadError(Arc<Error>),
}

/// Per-batch cache of candidate meeting folders so mixed journal-less and
/// journal-backed lookups never call [`Library::load_meeting_at`] more than
/// once per folder.
#[derive(Default)]
pub struct MeetingCandidateCache {
    pub(crate) entries: HashMap<PathBuf, CachedCandidate>,
}

impl MeetingCandidateCache {
    pub fn new() -> Self {
        Self::default()
    }
}

/// Tolerant meeting-folder lookup built in one scan of the meeting tree
/// ([`Library::meeting_lookup_tolerant`]). Accessible meetings resolve in O(1);
/// unresolved IDs surface the preserved inspection error when any year or month
/// branch could not be scanned, and scanned month entry listings are retained
/// for batched session-meeting lookups.
pub struct TolerantMeetingLookup<'a> {
    lookup: MeetingLookup<'a>,
    skipped_error: Option<Arc<Error>>,
    year_errors: HashMap<String, Arc<Error>>,
    month_entries: HashMap<(String, String), std::result::Result<Vec<OsString>, Arc<Error>>>,
}

impl TolerantMeetingLookup<'_> {
    fn or_skipped<T>(&self, res: Result<T>) -> Result<T> {
        match res {
            Err(Error::NotFound(msg)) => match &self.skipped_error {
                Some(error) => Err(error.copy_for_lookup()),
                None => Err(Error::NotFound(msg)),
            },
            other => other,
        }
    }

    /// Resolves `id` to `(folder, meeting)` in O(1) folder lookup, returning
    /// the preserved scan error when no accessible candidate matched and a
    /// branch was skipped during scanning.
    pub fn find(&self, id: &MeetingId) -> Result<(PathBuf, Meeting)> {
        self.or_skipped(self.lookup.find(id))
    }

    /// Loads `id` from this lookup.
    pub fn load(&self, id: &MeetingId) -> Result<Meeting> {
        Ok(self.find(id)?.1)
    }

    /// Loads `id` without deserializing `segments[*].words`, for read-only
    /// views (Today, People) that never inspect word-level timestamps.
    pub fn load_without_words(&self, id: &MeetingId) -> Result<Meeting> {
        self.find_without_words(id).map(|(_, meeting)| meeting)
    }

    /// Like [`Self::load_without_words`], also returning the verified folder path.
    pub fn find_without_words(&self, id: &MeetingId) -> Result<(PathBuf, Meeting)> {
        self.or_skipped(self.lookup.find_without_words(id))
    }

    /// [`Library::meeting_exists`], from the single scan that built this lookup.
    pub fn exists(&self, id: &MeetingId) -> Result<bool> {
        let lib = self.lookup.lib;
        let found = self
            .lookup
            .find_with(id, |dir| lib.load_meeting_without_segments_at(dir));
        match self.or_skipped(found) {
            Ok(_) => Ok(true),
            Err(Error::NotFound(_)) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Loads `id` without retaining `segments`, for read-only views that need
    /// only metadata (Activity, job titles).
    pub fn load_without_segments(&self, id: &MeetingId) -> Result<Meeting> {
        self.or_skipped(self.lookup.find_without_segments(id))
            .map(|(_, meeting)| meeting)
    }

    /// Candidate folders on disk whose name matches `id`, from the single scan
    /// that built this lookup (zero extra directory walks or JSON parses).
    pub(crate) fn candidate_dirs(&self, id: &MeetingId) -> impl Iterator<Item = &Path> {
        self.lookup.candidate_dirs(id)
    }

    /// Whether any year or month branch could not be scanned when building this lookup.
    pub(crate) fn has_skipped_error(&self) -> bool {
        self.skipped_error.is_some()
    }

    /// Returns a copy of the first year/month scan error recorded while building
    /// this lookup, for callers that require complete meeting discovery.
    pub(crate) fn skipped_error(&self) -> Option<Error> {
        self.skipped_error.as_ref().map(|e| e.copy_for_lookup())
    }

    /// Returns the verified folder path for `id`.
    pub fn dir(&self, id: &MeetingId) -> Result<PathBuf> {
        self.or_skipped(self.lookup.find_without_segments(id))
            .map(|(dir, _)| dir)
    }

    /// Loads `id` through `cache`, reading each candidate folder's
    /// `meeting.json` at most once across the entire batch.
    pub fn load_cached(
        &self,
        id: &MeetingId,
        cache: &mut MeetingCandidateCache,
    ) -> Result<Meeting> {
        for dir in self.lookup.candidate_dirs(id) {
            if !cache.entries.contains_key(dir) {
                let meeting_json = dir.join(paths::MEETING_JSON);
                let outcome = match fs::metadata(&meeting_json) {
                    Ok(metadata) if metadata.is_file() => {
                        match self.lookup.lib.load_meeting_at(dir) {
                            Ok(meeting) => CachedCandidate::Loaded(Box::new(meeting)),
                            Err(error) => CachedCandidate::LoadError(Arc::new(error)),
                        }
                    }
                    Ok(_) => CachedCandidate::NotRegularFile,
                    Err(error) if error.kind() == ErrorKind::NotFound => CachedCandidate::Absent,
                    Err(error) => {
                        CachedCandidate::LoadError(Arc::new(Error::io_at(&meeting_json, error)))
                    }
                };
                cache.entries.insert(dir.to_owned(), outcome);
            }
            match cache.entries.get(dir) {
                Some(CachedCandidate::Absent | CachedCandidate::NotRegularFile) => {}
                Some(CachedCandidate::Loaded(meeting)) if meeting.id == *id => {
                    return Ok((**meeting).clone());
                }
                Some(CachedCandidate::Loaded(_)) => {}
                Some(CachedCandidate::LoadError(error)) => return Err(error.copy_for_lookup()),
                None => {}
            }
        }
        match &self.skipped_error {
            Some(error) => Err(error.copy_for_lookup()),
            None => Err(Error::NotFound(format!("meeting {id}"))),
        }
    }

    /// Returns the sorted valid-UTF-8 entry names of `YYYY/MM` from the
    /// initial scan, or the preserved year/month inspection error if that
    /// branch could not be listed.
    pub(crate) fn month_names(&self, year: &str, month: &str) -> Result<Vec<String>> {
        if let Some(error) = self.year_errors.get(year) {
            return Err(error.copy_for_lookup());
        }
        match self.month_entries.get(&(year.to_owned(), month.to_owned())) {
            Some(Ok(names)) => {
                let mut out: Vec<String> = names
                    .iter()
                    .filter_map(|name| name.to_str().map(str::to_owned))
                    .collect();
                out.sort();
                Ok(out)
            }
            Some(Err(error)) => Err(error.copy_for_lookup()),
            None => Ok(Vec::new()),
        }
    }
}

/// One write transaction: holds the library lock until dropped. All mutating
/// operations live here.
pub struct WriteTx<'a> {
    lib: &'a Library,
    /// Held, never read: the lock lasts as long as the transaction.
    _guard: LockGuard,
    state: Mutex<TxState>,
    pub(crate) review_edit: Option<crate::ops::ReviewCapture>,
    pub(crate) learning_search_confirmation: Option<String>,
}

/// What a transaction remembers between its operations.
#[derive(Default)]
struct TxState {
    merge: Option<merge_recovery::Pending>,
    /// Meeting folders by the short hex ID their names end with, sorted as
    /// [`Library::list_meeting_dirs`] lists them; `None` until the first
    /// lookup or after a lookup found them out of date.
    meeting_dirs: Option<HashMap<String, Vec<PathBuf>>>,
    /// The people lookup with the `person.md` files it was read from.
    people: Option<(PeopleStamp, PeopleLookup)>,
    /// Items this transaction listed in the index's pending-repair list.
    index_marked: BTreeSet<IndexItem>,
    /// Marked items indexed after their last change in this transaction.
    index_synced: BTreeSet<IndexItem>,
    /// Canonical record mutations performed on disk during this transaction.
    record_writes: usize,
}

/// Each `person.md`'s path, size and modification time, sorted.
type PeopleStamp = Vec<(PathBuf, u64, Option<SystemTime>)>;

impl WriteTx<'_> {
    /// Applies this publication's Search approval to every speaker learning
    /// request made inside the write, including indirect sample edits.
    pub fn bind_learning_search(&mut self, confirmation: &str) {
        let bound = self
            .learning_search_confirmation
            .get_or_insert_with(|| confirmation.to_owned());
        if bound != confirmation {
            bound.clear();
        }
    }

    pub fn root(&self) -> &Path {
        self.lib.root()
    }

    /// The read side, for lookups inside the transaction.
    pub fn library(&self) -> &Library {
        self.lib
    }

    /// Rechecks roster links resolved before this write. A completed forget
    /// removes the profile, while the explicitly supplied roster text stays.
    pub fn clear_missing_participant_links(
        &self,
        participants: &mut [schema::Participant],
    ) -> Result<()> {
        for participant in participants {
            if let Some(id) = &participant.person_id
                && !canonical_file_present(&self.lib.person_dir(id).join(paths::PERSON_MD))?
            {
                participant.person_id = None;
            }
        }
        Ok(())
    }

    fn state(&self) -> MutexGuard<'_, TxState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The folder of meeting `id`, as [`Library::meeting_dir`] finds it,
    /// without scanning every meeting folder on each call: the folders are
    /// listed once per transaction, and a listing that no longer finds the
    /// meeting is taken again before `not_found`. The folder found is
    /// always verified against its `meeting.json`. A write transaction
    /// refuses to choose between folders that could both hold that meeting.
    pub fn meeting_dir(&self, id: &MeetingId) -> Result<PathBuf> {
        Ok(self.find_meeting(id)?.0)
    }

    /// The meeting as [`Library::load_meeting`] reads it, found as
    /// [`Self::meeting_dir`] finds it.
    pub fn load_meeting(&self, id: &MeetingId) -> Result<Meeting> {
        Ok(self.find_meeting(id)?.1)
    }

    /// [`Self::load_meeting`] without retaining `segments[*].words`, for
    /// checks that compare transcript text.
    pub fn load_meeting_without_words(&self, id: &MeetingId) -> Result<Meeting> {
        self.find_meeting_with(id, |d| self.lib.load_meeting_candidate_without_words(d))
            .map(|(_, meeting)| meeting)
    }

    /// [`Self::load_meeting`] without retaining `segments`, for checks that
    /// need only metadata.
    pub fn load_meeting_without_segments(&self, id: &MeetingId) -> Result<Meeting> {
        self.find_meeting_without_segments(id)
            .map(|(_, meeting)| meeting)
    }

    /// Authoritative folder and metadata-only record for `id` (skipping
    /// `segments`/`words`), with the same conflicting-folder checks as
    /// [`Self::meeting_dir`].
    pub fn find_meeting_without_segments(&self, id: &MeetingId) -> Result<(PathBuf, Meeting)> {
        self.find_meeting_with(id, |d| self.lib.load_meeting_candidate_without_segments(d))
    }

    fn find_meeting(&self, id: &MeetingId) -> Result<(PathBuf, Meeting)> {
        self.find_meeting_with(id, |d| self.lib.load_meeting_candidate(d))
    }

    fn find_meeting_with(
        &self,
        id: &MeetingId,
        load: impl Fn(&Path) -> Result<Option<Meeting>>,
    ) -> Result<(PathBuf, Meeting)> {
        let hex = id.short_hex();
        let mut fresh = false;
        let mut skipped = Vec::new();
        loop {
            let candidates = {
                let mut st = self.state();
                if st.meeting_dirs.is_none() {
                    skipped.clear();
                    st.meeting_dirs =
                        Some(dirs_by_hex(self.lib.scan_meeting_folders(&mut skipped)?));
                    fresh = true;
                }
                st.meeting_dirs
                    .as_ref()
                    .and_then(|m| m.get(hex))
                    .cloned()
                    .unwrap_or_default()
            };
            let mut selected: Option<(PathBuf, Option<Meeting>)> = None;
            for dir in candidates {
                let meeting = load(&dir)?;
                if !may_hold_meeting(&dir, id, meeting.as_ref()) {
                    continue;
                }
                if let Some((first, _)) = &selected {
                    return Err(Error::InvalidInput(format!(
                        "meeting {id} has conflicting folders: {} and {}",
                        first.display(),
                        dir.display()
                    )));
                }
                selected = Some((dir, meeting));
            }
            if let Some((dir, Some(meeting))) = selected {
                return Ok((dir, meeting));
            }
            if fresh {
                return Err(skipped
                    .into_iter()
                    .next()
                    .unwrap_or_else(|| Error::NotFound(format!("meeting {id}"))));
            }
            self.state().meeting_dirs = None;
        }
    }

    /// Every readable person, as [`Library::people_lookup`] reads them; read
    /// again only when a `person.md` changed since this transaction last
    /// read them.
    pub fn people_lookup(&self) -> Result<PeopleLookup> {
        let stamp = people_stamp(&self.lib.people_dir())?;
        let mut st = self.state();
        if let Some((seen, lookup)) = &st.people
            && *seen == stamp
        {
            return Ok(lookup.clone());
        }
        let lookup = self.lib.people_lookup()?;
        st.people = Some((stamp, lookup.clone()));
        Ok(lookup)
    }

    /// Lists `item` in the index's pending-repair list before its files
    /// change (once per transaction). Returns `true` when this call newly
    /// added `item` to `.index/pending.json`.
    pub(crate) fn index_changed(&self, item: IndexItem) -> Result<bool> {
        Ok(!self.index_changed_batch(&[item])?.is_empty())
    }

    /// Batch variant of [`Self::index_changed`] that records all newly marked
    /// items in `.index/pending.json` with a single atomic write.
    pub(crate) fn index_changed_batch(&self, items: &[IndexItem]) -> Result<Vec<IndexItem>> {
        if items.is_empty() {
            return Ok(Vec::new());
        }
        let mut st = self.state();
        let mut seen = BTreeSet::new();
        let mut to_mark = Vec::new();
        for item in items {
            st.index_synced.remove(item);
            if !st.index_marked.contains(item) && seen.insert(item.clone()) {
                to_mark.push(item.clone());
            }
        }
        if to_mark.is_empty() {
            return Ok(Vec::new());
        }
        let added = crate::index::mark_pending_batch(self.root(), &to_mark)?;
        for item in to_mark {
            st.index_marked.insert(item);
        }
        Ok(added)
    }

    /// Rolls back a pending-repair mark that this transaction newly added when
    /// the write failed before changing any canonical file.
    pub(crate) fn index_unmark(&self, item: &IndexItem) {
        self.index_unmark_batch(std::slice::from_ref(item));
    }

    /// Batch variant of [`Self::index_unmark`] removing all listed items in a
    /// single `.index/pending.json` update.
    pub(crate) fn index_unmark_batch(&self, items: &[IndexItem]) {
        if items.is_empty() {
            return;
        }
        {
            let mut st = self.state();
            for item in items {
                st.index_marked.remove(item);
                st.index_synced.remove(item);
            }
        }
        let batch: BTreeSet<IndexItem> = items.iter().cloned().collect();
        if let Err(e) = crate::index::clear_pending(self.root(), &batch) {
            tracing::warn!(
                code = e.code(),
                "could not roll back the index's pending-repair list"
            );
        }
    }

    pub(crate) fn record_writes(&self) -> usize {
        self.state().record_writes
    }

    /// `item`'s index rows now match its files: when the write ends it
    /// comes off the pending-repair list this transaction put it on.
    pub(crate) fn index_synced(&self, item: &IndexItem) {
        let mut st = self.state();
        if st.index_marked.contains(item) {
            st.index_synced.insert(item.clone());
        }
    }

    /// `items` came off the pending-repair list (a repair).
    pub(crate) fn index_forget(&self, items: &BTreeSet<IndexItem>) {
        let mut st = self.state();
        st.index_marked.retain(|i| !items.contains(i));
        st.index_synced.retain(|i| !items.contains(i));
    }

    /// A rebuild rewrote the repair list to only the inputs it skipped.
    pub(crate) fn index_forget_all(&self) {
        let mut st = self.state();
        st.index_marked.clear();
        st.index_synced.clear();
    }

    /// Takes what this transaction indexed off the pending-repair list. A
    /// failure leaves them listed: a later repair re-indexes them, which
    /// is redundant but harmless.
    fn finish_index(&self) {
        let synced = std::mem::take(&mut self.state().index_synced);
        if let Err(e) = crate::index::clear_pending(self.root(), &synced) {
            tracing::warn!(
                code = e.code(),
                "could not update the index's pending-repair list"
            );
        }
    }

    /// Creates the meeting's folder; fails if its ID is already used.
    pub fn create_meeting_dir(&mut self, meeting: &Meeting) -> Result<PathBuf> {
        match self.find_meeting(&meeting.id) {
            Ok(_) => return Err(Error::AlreadyExists(format!("meeting {}", meeting.id))),
            Err(Error::NotFound(_)) => {}
            Err(e) => return Err(e),
        }
        let rel =
            paths::meeting_rel_dir(&meeting.started_at, meeting.title.as_deref(), &meeting.id);
        let dir = self.lib.root.join(rel);
        let parent = dir.parent().unwrap_or(&self.lib.root);
        fsutil::create_dir_durable(parent)?;
        fs::create_dir(&dir).map_err(|e| match e.kind() {
            ErrorKind::AlreadyExists => Error::AlreadyExists(dir.display().to_string()),
            _ => Error::io_at(&dir, e),
        })?;
        fsutil::sync_dir(parent)?;
        crate::ledger::Store::library(&self.lib.root).record_mark(
            &crate::ledger::Owner::Meeting(meeting.id.clone()),
            &dir,
            crate::ledger::Kind::Folder,
            crate::ledger::Mark::Folder,
        )?;
        if let Some(dirs) = self.state().meeting_dirs.as_mut() {
            let found = dirs.entry(meeting.id.short_hex().to_owned()).or_default();
            found.push(dir.clone());
            found.sort();
        }
        Ok(dir)
    }

    /// Writes `meeting.json` (always at this crate's schema version), then
    /// re-renders `meeting.md` and `templates/<id>.md` for each template
    /// result, removing the copies of results that are gone (all atomic).
    ///
    /// `meeting.md` vouches for the meeting's identity to lookups that cannot
    /// read `meeting.json` (refusal-only, see
    /// [`crate::render::parse_meeting_md_identity`]). When this save changes
    /// an identity the current `meeting.md` vouches for (e.g. a manifest
    /// adopting a file import gives it a `source_id`), that file is first
    /// replaced, durably, by one marked `pending` that vouches for nothing,
    /// so an interruption before the complete `meeting.md` is written never
    /// leaves the old identity as proof. A save that keeps the identity
    /// writes `meeting.md` once.
    ///
    /// An invalid speaker grouping overlay is never persisted: `internal`
    /// error, nothing written.
    pub fn save_meeting(&mut self, meeting: &Meeting) -> Result<()> {
        self.save_meeting_keeping_templates(meeting, None)
    }

    /// Only the non-indexed confirmation queue changed since the meeting
    /// was saved. Preserve the index state, including any earlier failed upsert.
    pub(crate) fn save_confirmation_queue(&mut self, meeting: &Meeting) -> Result<()> {
        let item = IndexItem::Meeting(meeting.id.clone());
        let synced = self.state().index_synced.contains(&item);
        let dir = self.save_dir(meeting)?;
        self.write_meeting_at(
            meeting,
            dir,
            MeetingWrite::QueueOnly { synced },
            None,
            &mut false,
        )
    }

    /// Checks the generated Markdown under the writer lock so a retried edit
    /// can finish publishing a record without changing its edit timestamp.
    pub(crate) fn meeting_markdown_is_current(&self, meeting: &Meeting) -> Result<bool> {
        let path = self.meeting_dir(&meeting.id)?.join(paths::MEETING_MD);
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_file() => {
                let expected = render_meeting_md(meeting, &self.people_lookup()?)?;
                Ok(meta.len() == expected.len() as u64
                    && fs::read(&path).is_ok_and(|found| found == expected.as_bytes()))
            }
            _ => Ok(false),
        }
    }

    /// Collects conflicting template files into `kept` (or reports them in
    /// Activity when `kept` is `None`) and leaves their bytes in place.
    pub fn save_meeting_keeping_templates(
        &mut self,
        meeting: &Meeting,
        kept: Option<&mut Vec<crate::cleanup::LeftItem>>,
    ) -> Result<()> {
        let dir = self.save_dir(meeting)?;
        self.write_meeting_at(meeting, dir, MeetingWrite::KeepAll, kept, &mut false)
    }

    /// Lists `meetings` for repair in one write. Call it before the first
    /// change that leaves their files out of date.
    pub fn mark_meetings<'a>(
        &self,
        meetings: impl IntoIterator<Item = &'a MeetingId>,
    ) -> Result<()> {
        let items: Vec<_> = meetings
            .into_iter()
            .cloned()
            .map(IndexItem::Meeting)
            .collect();
        self.index_changed_batch(&items).map(drop)
    }

    /// No rendered file and no index row shows a word timing.
    fn find_to_render(&self, id: &MeetingId) -> Result<(PathBuf, Meeting)> {
        self.find_meeting_with(id, |d| self.lib.load_meeting_candidate_without_words(d))
    }

    /// Writes `meeting.md` and the template files again from the saved
    /// record, which changes only where a review note shows an older name.
    /// The meeting must be listed for repair ([`Self::mark_meetings`]) until
    /// its index update.
    pub(crate) fn rerender_meeting(
        &self,
        id: &MeetingId,
        kept: &mut Vec<crate::cleanup::LeftItem>,
    ) -> Result<Meeting> {
        let (dir, mut meeting) = self.find_to_render(id)?;
        let mut policy = MeetingWrite::RenderedOnly;
        let mut notes = meeting.review_notes.iter();
        if notes.any(|n| n.source == schema::ReviewSource::LivePreview) {
            let people = self.people_lookup()?;
            if crate::live_identity::rename_in_review_notes(&mut meeting, &people) {
                // Saving the record needs its word timings.
                meeting = self.lib.load_meeting_at(&dir)?;
                crate::live_identity::rename_in_review_notes(&mut meeting, &people);
                policy = MeetingWrite::KeepAll;
            }
        }
        self.write_meeting_at(&meeting, dir, policy, Some(kept), &mut false)?;
        Ok(meeting)
    }

    /// Finishes the save of a meeting listed for repair: it may have stopped
    /// with a new `meeting.json` or person beside an older `meeting.md` or
    /// template file. Refused while the profile of someone it names cannot be
    /// read: a fallback name would stay once the mark is gone.
    pub(crate) fn finish_listed_save(&self, id: &MeetingId) -> Result<()> {
        let (dir, meeting) = self.find_to_render(id)?;
        for person in Library::referenced_person_ids(&meeting) {
            match self.lib.load_person(&person) {
                Ok(_) | Err(Error::NotFound(_)) => {}
                Err(error @ Error::Schema(_)) => {
                    // Say whose profile it is.
                    let path = self.lib.person_dir(&person).join(paths::PERSON_MD);
                    return Err(Error::io_at(&path, std::io::Error::other(error)));
                }
                Err(error) => return Err(error),
            }
        }
        self.write_meeting_at(&meeting, dir, MeetingWrite::RenderedOnly, None, &mut false)
    }

    /// [`Self::finish_listed_save`] of each `listed` meeting. Returns the
    /// ones that must stay listed.
    pub(crate) fn finish_listed_saves(
        &self,
        listed: &BTreeSet<MeetingId>,
    ) -> BTreeMap<MeetingId, SkippedFile> {
        let mut unfinished = BTreeMap::new();
        for id in listed {
            match self.finish_listed_save(id) {
                Ok(()) | Err(Error::NotFound(_)) => {}
                Err(error) => {
                    tracing::warn!(code = error.code(), "couldn't finish a meeting's files");
                    let path = self.meeting_dir(id).map_or_else(
                        |_| self.root().join(id.as_str()),
                        |dir| dir.join(paths::MEETING_MD),
                    );
                    let error = error.to_string();
                    unfinished.insert(id.clone(), SkippedFile { path, error });
                }
            }
        }
        unfinished
    }

    /// An explicit template run refuses a conflict at that template's path.
    pub fn save_meeting_for_template(
        &mut self,
        meeting: &Meeting,
        template_id: &str,
    ) -> Result<()> {
        let dir = self.save_dir(meeting)?;
        self.write_meeting_at(
            meeting,
            dir,
            MeetingWrite::Refuse(template_id),
            None,
            &mut false,
        )
    }

    /// Loads the manual run's snapshot after checking its output before any provider call.
    pub fn load_meeting_for_template(&self, id: &MeetingId, template_id: &str) -> Result<Meeting> {
        crate::templates::validate_id(template_id)?;
        let dir = self.meeting_dir(id)?;
        let meeting = self.lib.load_meeting_at(&dir)?;
        let templates = dir.join(paths::MEETING_TEMPLATES_DIR);
        let store = crate::cleanup::StoreRoot::open(self.root())?
            .ok_or_else(|| Error::NotFound(self.root().display().to_string()))?;
        check_record_outputs(&store, &dir)
            .map_err(|(path, reason)| crate::cleanup::unproven(&path, reason.words()))?;
        let path = templates.join(format!("{template_id}.md"));
        let files = ledger::Store::library(self.root());
        let owner = ledger::Owner::Meeting(id.clone());
        let mut ledger = files.read(&owner)?;
        if let Some(ledger) = &mut ledger {
            files.relocate_meeting_ledger(ledger, &dir)?;
        }
        let awaiting_repair = files.awaiting_repair(&files.file(&owner));
        files.template_preflight_mark(&store, ledger.as_ref(), awaiting_repair, &path, || {
            Ok(ledger::prove_template_file(
                &store,
                &path,
                &meeting,
                template_id,
                &self.people_lookup()?,
            ))
        })?;
        Ok(meeting)
    }

    /// The folder `meeting` is saved in. An edit with an Undo first keeps the
    /// meeting as it is there.
    fn save_dir(&mut self, meeting: &Meeting) -> Result<PathBuf> {
        let dir = self.meeting_dir(&meeting.id).or_else(|e| match e {
            // A folder created but not yet holding meeting.json.
            Error::NotFound(_) => {
                let rel = paths::meeting_rel_dir(
                    &meeting.started_at,
                    meeting.title.as_deref(),
                    &meeting.id,
                );
                let dir = self.lib.root.join(rel);
                if dir.is_dir() { Ok(dir) } else { Err(e) }
            }
            e => Err(e),
        })?;
        if let Some(edit) = &mut self.review_edit {
            edit.meeting(self.lib, &meeting.id, &dir)?;
        }
        Ok(dir)
    }

    /// Publishes an interrupted save in its original folder, even after a title edit.
    pub fn save_recovered_meeting(&mut self, meeting: &Meeting, dir: PathBuf) -> Result<()> {
        let started = meeting.started_at.format("%Y-%m-%d-%H%M").to_string();
        if self.lib.meeting_exists(&meeting.id)?
            || crate::lifecycle::unpublished_meeting_dirs(self.root(), &meeting.id, Some(&started))?
                != [dir.clone()]
        {
            return Err(Error::InvalidInput(
                "the recovered meeting folder changed".into(),
            ));
        }
        self.write_meeting_at(meeting, dir, MeetingWrite::KeepAll, None, &mut false)
    }

    /// The JSON rename is the point at which the edit becomes visible.
    /// A later sync or rendered-output failure still leaves an undoable edit.
    pub(crate) fn publish_meeting_edit(&mut self, meeting: &Meeting) -> Result<Option<Error>> {
        let dir = self.save_dir(meeting)?;
        let mut published = false;
        match self.write_meeting_at(meeting, dir, MeetingWrite::KeepAll, None, &mut published) {
            Ok(()) => Ok(None),
            Err(error) if published => Ok(Some(error)),
            Err(error) => Err(error),
        }
    }

    fn write_meeting_at(
        &self,
        meeting: &Meeting,
        dir: PathBuf,
        policy: MeetingWrite,
        out_kept: Option<&mut Vec<crate::cleanup::LeftItem>>,
        published: &mut bool,
    ) -> Result<()> {
        let rendered_only = policy == MeetingWrite::RenderedOnly;
        if meeting.words_stripped && !rendered_only {
            return Err(Error::Internal(format!(
                "{}: cannot save a meeting loaded without words",
                meeting.id
            )));
        }
        crate::ops::check_meeting_write(self.lib, meeting)?;
        crate::ops::check_overlay(meeting, None).map_err(|e| {
            Error::Internal(format!("{}: invalid speaker grouping: {e}", meeting.id))
        })?;
        let fixed;
        let meeting = if meeting.schema_version == SCHEMA_VERSION {
            meeting
        } else {
            fixed = Meeting {
                schema_version: SCHEMA_VERSION,
                ..meeting.clone()
            };
            &fixed
        };
        let people = self.people_lookup()?;
        let md = render_meeting_md(meeting, &people)?;
        let md_path = dir.join(paths::MEETING_MD);
        let templates = dir.join(paths::MEETING_TEMPLATES_DIR);
        let store = crate::cleanup::StoreRoot::open(self.root())?
            .ok_or_else(|| Error::NotFound(self.root().display().to_string()))?;
        check_record_outputs(&store, &dir)
            .map_err(|(path, reason)| crate::cleanup::unproven(&path, reason.words()))?;
        let owner = ledger::Owner::Meeting(meeting.id.clone());
        let files = ledger::Store::library(self.root());
        let outputs = meeting
            .template_results
            .iter()
            .filter(|r| crate::templates::validate_id(&r.template_id).is_ok())
            .map(|r| (templates.join(format!("{}.md", r.template_id)), r))
            .collect::<BTreeMap<_, _>>();
        let mut ledger = if !outputs.is_empty() {
            files.read(&owner)?
        } else {
            None
        };
        if let Some(ledger) = &mut ledger
            && ledger.meeting_folders().next().is_some()
        {
            files.relocate_meeting_ledger(ledger, &dir)?;
        }
        let awaiting_repair = !outputs.is_empty() && files.awaiting_repair(&files.file(&owner));
        let kept_reason = |path: &Path| -> crate::cleanup::Left {
            let listed = ledger.as_ref().is_some_and(|ledger| {
                ledger
                    .entries
                    .iter()
                    .any(|entry| files.resolve(entry) == path)
            });
            if listed {
                crate::cleanup::Left::Changed
            } else {
                crate::cleanup::Left::Unlisted
            }
        };
        let mut stored: Option<Option<(Meeting, String, String)>> = None;
        let mut to_write = Vec::with_capacity(outputs.len());
        let mut kept = Vec::new();
        for (path, result) in outputs {
            let keep_conflict = policy != MeetingWrite::Refuse(&result.template_id);
            match files.template_preflight_mark(
                &store,
                ledger.as_ref(),
                awaiting_repair,
                &path,
                || {
                    let saved = stored.get_or_insert_with(|| {
                        let old = self.lib.load_meeting_at(&dir).ok()?;
                        let window_rev = crate::index::meeting_window_revision(&old);
                        let attr_rev = crate::ops::attribution_revision(&old);
                        Some((old, window_rev, attr_rev))
                    });
                    Ok(saved.as_ref().and_then(|(old, window_rev, attr_rev)| {
                        ledger::prove_template_file_with_revisions(
                            &store,
                            &path,
                            old,
                            &result.template_id,
                            &people,
                            window_rev,
                            attr_rev,
                        )
                    }))
                },
            ) {
                Ok(preflight) => to_write.push((path, result, preflight, keep_conflict)),
                Err(Error::AlreadyExists(_)) if keep_conflict => {
                    let reason = kept_reason(&path);
                    kept.push(crate::cleanup::LeftItem { path, reason });
                }
                Err(e) => return Err(e),
            }
        }
        let vouches_falsely = match read_meeting_md_identity(&md_path) {
            Ok(Some(old)) => !old.holds_for(&MeetingMdIdentity::of(meeting)),
            // Vouches for nothing already.
            Ok(None) => false,
            Err(e) if e.kind() == ErrorKind::NotFound => false,
            // It may vouch for the old identity once readable again.
            Err(_) => true,
        };
        let index_item = IndexItem::Meeting(meeting.id.clone());
        let marked_index = !rendered_only && self.index_changed(index_item.clone())?;
        let mut wrote_record = false;
        let write_result = (|| -> Result<()> {
            if vouches_falsely {
                // The meeting as it still is, unless that cannot be read or
                // rendered.
                let pending = self
                    .lib
                    .load_meeting_at(&dir)
                    .and_then(|old| render_pending_meeting_md(&old, &people))
                    .or_else(|_| render_pending_meeting_md(meeting, &people))?;
                fsutil::write_atomic_tracked(&md_path, pending.as_bytes(), &mut wrote_record)?;
            }
            if !rendered_only {
                let record = dir.join(paths::MEETING_JSON);
                if !crate::cleanup::present(&record)? {
                    crate::ledger::reserve_meeting_record(self.root(), &dir, &meeting.id)?;
                    wrote_record = true;
                }
                fsutil::write_json_atomic_tracked(&record, meeting, published)?;
            }
            #[cfg(test)]
            assert!(!CRASH_AFTER_MEETING_JSON.replace(false), "test crash");
            #[cfg(test)]
            if FAIL_AFTER_MEETING_JSON.replace(false) {
                return Err(Error::Internal("failpoint after meeting.json".into()));
            }
            fsutil::write_atomic(&md_path, md.as_bytes())?;
            #[cfg(test)]
            if let Some(hook) = AFTER_MEETING_MD.with(|cell| cell.borrow_mut().take()) {
                hook();
            }
            if !to_write.is_empty() {
                let window_rev = crate::index::meeting_window_revision(meeting);
                let attr_rev = crate::ops::attribution_revision(meeting);
                for (path, result, preflight, keep_conflict) in to_write {
                    let text = crate::render::render_template_file_with_revisions(
                        meeting,
                        result,
                        &people,
                        &window_rev,
                        &attr_rev,
                    );
                    let new_mark = ledger::full_bytes_mark(text.as_bytes());
                    if keep_conflict
                        && preflight.version.is_some()
                        && preflight.mark.as_ref() == Some(&new_mark)
                        && store.file_version(&path) == preflight.version
                    {
                        continue;
                    }
                    let checked_templates = store
                        .check(&templates, fs::Metadata::is_dir)
                        .map_err(|(at, reason)| crate::cleanup::unproven(&at, reason.words()))?;
                    let present = checked_templates.is_some() && crate::cleanup::present(&path)?;
                    let write_res = if !present {
                        store.create_marked_file(&path, text.as_bytes()).map(|_| ())
                    } else {
                        fsutil::write_atomic_checked(&path, text.as_bytes(), || {
                            store.check(&templates, fs::Metadata::is_dir).map_err(
                                |(at, reason)| crate::cleanup::unproven(&at, reason.words()),
                            )?;
                            ledger::check_file_write(&path, preflight.mark.as_ref())
                        })
                    };
                    match write_res {
                        Ok(()) => {
                            files.record_mark(&owner, &path, ledger::Kind::Record, new_mark)?
                        }
                        Err(Error::AlreadyExists(_)) if keep_conflict => {
                            let reason = kept_reason(&path);
                            kept.push(crate::cleanup::LeftItem { path, reason });
                        }
                        Err(e) => return Err(e),
                    }
                }
            }
            ledger::list_meeting_files(&self.lib.root, &dir, meeting)?;
            if !kept.is_empty() {
                if let Some(out) = out_kept {
                    out.extend(kept);
                } else {
                    publish_kept_templates(self.lib, &kept);
                }
            }
            Ok(())
        })();
        if *published || wrote_record {
            self.state().record_writes += 1;
        } else if write_result.is_err() && marked_index {
            self.index_unmark(&index_item);
        }
        // The same write owns both the new mark and its rollback. Only a
        // complete queue-only update can preserve a previously clean index.
        if let MeetingWrite::QueueOnly { synced } = policy
            && (write_result.is_ok() && (marked_index || synced)
                || synced && !*published && !wrote_record)
        {
            self.index_synced(&index_item);
        }
        write_result
    }

    /// Re-reads the meeting under the lock, applies `f`, bumps `updated_at`
    /// and saves it.
    pub fn update_meeting(
        &mut self,
        id: &MeetingId,
        f: impl FnOnce(&mut Meeting) -> Result<()>,
    ) -> Result<Meeting> {
        let mut meeting = self.load_meeting(id)?;
        f(&mut meeting)?;
        meeting.updated_at = schema::now();
        self.save_meeting(&meeting)?;
        Ok(meeting)
    }

    /// Writes `person.md`, keeping existing notes.
    pub fn save_person(&mut self, person: &Person) -> Result<()> {
        let notes = match self.lib.load_person_with_notes(&person.id) {
            Ok((_, notes)) => notes,
            Err(Error::NotFound(_)) => String::new(),
            Err(e) => return Err(e),
        };
        self.save_person_with_notes(person, &notes)
    }

    pub fn save_person_with_notes(&mut self, person: &Person, notes: &str) -> Result<()> {
        self.save_person_tracked(person, notes, &mut false)
    }

    /// `published` is set once the new `person.md` is in place, also when a
    /// later step fails.
    pub(crate) fn save_person_tracked(
        &mut self,
        person: &Person,
        notes: &str,
        published: &mut bool,
    ) -> Result<()> {
        crate::ops::check_profile_write(self.lib, &person.id)?;
        self.capture_review_person(&person.id)?;
        let mut person = person.clone();
        person.hue = Some(self.hue_to_store(&person)?);
        let text = render_person_md(&person, notes)?;
        self.before_merge_write(&person.id, paths::PERSON_MD, Some(text.as_bytes()))?;
        let dir = self.lib.person_dir(&person.id);
        let index_item = IndexItem::Person(person.id.clone());
        let marked_index = self.index_changed(index_item.clone())?;
        let saved = fsutil::create_dir_durable(&dir).and_then(|_| {
            fsutil::write_atomic_tracked(&dir.join(paths::PERSON_MD), text.as_bytes(), published)
        });
        if !*published && saved.is_err() && marked_index {
            self.index_unmark(&index_item);
        }
        self.state().people = None;
        saved
    }

    /// Writes a batch of `person.md` profiles with one pending-merge check,
    /// one O(1)-tracked hue pass, one `.index/pending.json` batch mark, and
    /// one `people/` directory sync for newly created person folders.
    ///
    /// As in [`Self::save_person_with_notes`], if writing `.index/pending.json`
    /// renames the file into place before its directory sync fails, the newly
    /// marked IDs stay conservatively listed for the next index repair with no
    /// canonical data loss. Once `.index/pending.json` is recorded, any failure
    /// mid-batch rolls back newly added marks for unwritten profiles while
    /// preserving marks for published profiles and pre-existing pending items.
    ///
    /// Returns each persisted [`Person`]
    /// with its finalized canonical `hue` populated so callers can pass them
    /// directly to [`crate::index::Index::upsert_saved_people`] without
    /// re-reading every `person.md` from disk.
    pub fn save_people_batch_returning(
        &mut self,
        batch: &[(&Person, &str)],
    ) -> Result<Vec<Person>> {
        if batch.is_empty() {
            return Ok(Vec::new());
        }
        let ids: Vec<&PersonId> = batch.iter().map(|(person, _)| &person.id).collect();
        crate::ops::check_profile_writes(self.lib, &ids)?;

        let mut hue_counts: Option<[usize; schema::PERSON_HUES as usize]> = None;
        let mut planned_hues: HashMap<PersonId, u8> = HashMap::with_capacity(batch.len());
        let mut prepared: Vec<(Person, PathBuf, String)> = Vec::with_capacity(batch.len());
        let mut index_items: Vec<IndexItem> = Vec::with_capacity(batch.len());

        for &(person, notes) in batch {
            self.capture_review_person(&person.id)?;
            let mut copy = person.clone();
            let hue = if let Some(&h) = planned_hues.get(&copy.id) {
                h
            } else {
                match self.lib.load_person(&copy.id) {
                    Ok(stored) => stored.hue(),
                    Err(Error::NotFound(_)) => {
                        let counts = match hue_counts.as_mut() {
                            Some(counts) => counts,
                            None => {
                                let mut c = [0usize; schema::PERSON_HUES as usize];
                                for existing in self.lib.list_people()? {
                                    c[usize::from(existing.hue() - 1)] += 1;
                                }
                                hue_counts.insert(c)
                            }
                        };
                        let h = match copy.hue {
                            Some(hue @ 1..=schema::PERSON_HUES) => hue,
                            _ => {
                                let (index, _) = counts
                                    .iter()
                                    .enumerate()
                                    .min_by_key(|(index, count)| (**count, *index))
                                    .expect("there are hues");
                                index as u8 + 1
                            }
                        };
                        counts[usize::from(h - 1)] += 1;
                        h
                    }
                    Err(_) => copy.hue(),
                }
            };
            planned_hues.insert(copy.id.clone(), hue);
            copy.hue = Some(hue);
            let text = render_person_md(&copy, notes)?;
            self.before_merge_write(&copy.id, paths::PERSON_MD, Some(text.as_bytes()))?;
            let dir = self.lib.person_dir(&copy.id);
            index_items.push(IndexItem::Person(copy.id.clone()));
            prepared.push((copy, dir, text));
        }

        let newly_marked = self.index_changed_batch(&index_items)?;
        let people_root = self.lib.people_dir();
        if let Err(err) = fsutil::create_dir_durable(&people_root) {
            self.index_unmark_batch(&newly_marked);
            return Err(err);
        }

        let mut created_any_dir = false;
        for (_, dir, _) in &prepared {
            if !dir.exists() {
                if let Err(err) = fs::create_dir_all(dir).map_err(|e| Error::io_at(dir, e)) {
                    self.index_unmark_batch(&newly_marked);
                    return Err(err);
                }
                created_any_dir = true;
            }
        }
        if created_any_dir && let Err(err) = fsutil::sync_dir(&people_root) {
            self.index_unmark_batch(&newly_marked);
            return Err(err);
        }

        let mut published: BTreeSet<PersonId> = BTreeSet::new();
        let mut saved_people: Vec<Person> = Vec::with_capacity(prepared.len());
        let mut result = Ok(());
        for (person, dir, text) in prepared {
            let mut wrote_record = false;
            let saved = fsutil::write_atomic_tracked(
                &dir.join(paths::PERSON_MD),
                text.as_bytes(),
                &mut wrote_record,
            );
            if wrote_record {
                published.insert(person.id.clone());
            }
            if let Err(err) = saved {
                result = Err(err);
                break;
            }
            saved_people.push(person);
        }
        if result.is_err() && !newly_marked.is_empty() {
            let to_unmark: Vec<IndexItem> = newly_marked
                .into_iter()
                .filter(|item| match item {
                    IndexItem::Person(id) => !published.contains(id),
                    _ => true,
                })
                .collect();
            self.index_unmark_batch(&to_unmark);
        }
        self.state().people = None;
        result?;
        Ok(saved_people)
    }

    /// The hue `person`'s file keeps: the one already stored (a hue never
    /// changes, whatever the caller passes), the derived one for a file
    /// written before hues existed, or the least-used hue for a new person.
    fn hue_to_store(&self, person: &Person) -> Result<u8> {
        match self.lib.load_person(&person.id) {
            Ok(stored) => Ok(stored.hue()),
            Err(Error::NotFound(_)) => match person.hue {
                Some(hue @ 1..=crate::schema::PERSON_HUES) => Ok(hue),
                _ => Ok(crate::schema::least_used_hue(&self.lib.list_people()?)),
            },
            // An unreadable file being replaced: its hue can't be read, so
            // keep the one every reader derives for this ID.
            Err(_) => Ok(person.hue()),
        }
    }

    /// Before a removal ([`crate::cleanup::remove`]) takes `people/<id>/`:
    /// what deleting it changes besides its files (Review's capture, the
    /// index's pending repair).
    pub(crate) fn person_dir_leaving(&mut self, id: &PersonId) -> Result<()> {
        self.capture_review_person(id)?;
        self.index_changed(IndexItem::Person(id.clone()))?;
        Ok(())
    }

    /// After that removal: the people read before are stale.
    pub(crate) fn person_dir_gone(&mut self) {
        self.state().people = None;
    }

    /// Removes `people/<id>/` metadata and only the listed, marked enrollment
    /// sample files; unlisted or modified entries (and therefore the folder)
    /// stay in place and are returned.
    pub fn delete_person_dir_listed(
        &mut self,
        id: &PersonId,
        listed_enrollment: &[(std::ffi::OsString, crate::ledger::Mark)],
    ) -> Result<Vec<PathBuf>> {
        self.capture_review_person(id)?;
        let dir = self.lib.person_dir(id);
        // Not found only when it is not there: a folder that cannot be
        // looked at is an error, never "already deleted".
        if !crate::cleanup::present(&dir)? {
            return Err(Error::NotFound(format!("person {id}")));
        }
        let index_item = IndexItem::Person(id.clone());
        let marked_index = self.index_changed(index_item.clone())?;
        let store = match crate::cleanup::StoreRoot::open(&dir) {
            Ok(Some(store)) => store,
            Ok(None) => {
                if marked_index {
                    self.index_unmark(&index_item);
                }
                self.state().people = None;
                return Err(Error::NotFound(format!("person {id}")));
            }
            Err(e) => {
                if marked_index {
                    self.index_unmark(&index_item);
                }
                return Err(e);
            }
        };
        for name in [
            paths::PERSON_MD,
            paths::VOICEPRINTS_JSON,
            crate::ops::PERSON_UNDO_FILE,
            crate::ops::IDENTITY_CHECKS_FILE,
        ] {
            let path = dir.join(name);
            if crate::cleanup::regular_file(&path)? {
                store.remove_regular_file(&path)?;
            }
        }
        let enrollment = dir.join(crate::ops::ENROLLMENT_DIR);
        for (name, mark) in listed_enrollment {
            if matches!(
                Path::new(name).components().collect::<Vec<_>>().as_slice(),
                [std::path::Component::Normal(_)]
            ) {
                let _ = store.remove_file(&enrollment.join(name), mark);
            }
        }
        let _ = fs::remove_dir(&enrollment);
        let mut left = Vec::new();
        let removed = match fs::remove_dir(&dir) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
            Err(e) if e.kind() == ErrorKind::DirectoryNotEmpty => {
                for entry in crate::cleanup::entries(&dir)? {
                    let path = entry.path();
                    if path == enrollment
                        && let Ok(Some(checked)) = store.check(&path, fs::Metadata::is_dir)
                        && let Ok(children) = crate::cleanup::entries(&checked)
                        && !children.is_empty()
                    {
                        left.extend(
                            children
                                .into_iter()
                                .map(|child| path.join(child.file_name())),
                        );
                    } else {
                        left.push(path);
                    }
                }
                left.sort();
                tracing::info!(person = %id, kept = left.len(), "kept unlisted files in person folder");
                Ok(())
            }
            Err(e) => Err(Error::io_at(&dir, e)),
        };
        self.state().people = None;
        removed?;
        Ok(left)
    }

    /// Removes the temporary files interrupted atomic writes left in
    /// [`Library::temp_dirs`] ([`fsutil::sweep_orphan_temps`]). Returns how
    /// many were removed.
    pub fn sweep_orphan_temps(
        &mut self,
        probe: &dyn ProcessProbe,
        min_age: Duration,
    ) -> Result<usize> {
        let mut removed = 0;
        for dir in self.lib.temp_dirs()? {
            removed += fsutil::sweep_orphan_temps(&dir, probe, min_age)?;
        }
        Ok(removed)
    }

    /// Writes `voiceprints.json`, always at this crate's voiceprints schema version.
    pub fn save_voiceprints(&mut self, voiceprints: &Voiceprints) -> Result<()> {
        crate::ops::check_profile_write(self.lib, &voiceprints.person_id)?;
        self.capture_review_person(&voiceprints.person_id)?;
        let dir = self.lib.person_dir(&voiceprints.person_id);
        fsutil::create_dir_durable(&dir)?;
        let fixed;
        let voiceprints = if voiceprints.schema_version == VOICEPRINTS_SCHEMA_VERSION {
            voiceprints
        } else {
            fixed = Voiceprints {
                schema_version: VOICEPRINTS_SCHEMA_VERSION,
                ..voiceprints.clone()
            };
            &fixed
        };
        let path = dir.join(paths::VOICEPRINTS_JSON);
        let bytes = fsutil::json_bytes(&path, voiceprints)?;
        self.before_merge_write(
            &voiceprints.person_id,
            paths::VOICEPRINTS_JSON,
            Some(&bytes),
        )?;
        fsutil::write_atomic(&path, &bytes)
    }

    pub(crate) fn capture_review_person(&mut self, id: &PersonId) -> Result<()> {
        if let Some(edit) = &mut self.review_edit {
            edit.person(self.lib, id)?;
        }
        Ok(())
    }

    /// Adds voiceprints to a person, replacing those with the same ID.
    pub fn upsert_voiceprints(
        &mut self,
        person: &PersonId,
        prints: Vec<Voiceprint>,
    ) -> Result<Voiceprints> {
        let mut vps = self.lib.load_own_voiceprints(person)?;
        vps.upsert(prints);
        self.save_voiceprints(&vps)?;
        Ok(vps)
    }
}

/// Hoisted library-wide checks shared across a batch of meeting record preflights.
pub struct MeetingUpdatePreflight {
    pending_source: Result<Option<PersonId>>,
    people_ok: Result<()>,
    store: Result<Option<crate::cleanup::StoreRoot>>,
}

use crate::fold;

/// Whether a folder named for meeting `id` could be its own: it holds the
/// meeting, or no record yet.
fn may_hold_meeting(dir: &Path, id: &MeetingId, meeting: Option<&Meeting>) -> bool {
    meeting.map_or_else(
        || crate::cleanup::present_or_unknown(dir),
        |meeting| meeting.id == *id,
    )
}

/// Whether `dir`, found by a folder scan, is the folder meeting `id` is saved
/// to (never a link, which a save does not follow). Saves go by ID, so what a
/// copy holds (a Finder "… copy", a restored backup) would replace the
/// current meeting: a copy is skipped and logged.
pub fn is_meeting_home(dir: &Path, id: &MeetingId) -> bool {
    let home =
        crate::lifecycle::meeting_id_of_folder(dir).as_ref() == Some(id) && !dir.is_symlink();
    if !home {
        tracing::warn!(meeting = id.as_str(), "skipping a copy of a meeting folder");
    }
    home
}

fn dir_digits(path: &Path, len: usize) -> Option<u32> {
    let name = path.file_name()?.to_str()?;
    (name.len() == len && name.bytes().all(|b| b.is_ascii_digit()))
        .then(|| name.parse().ok())
        .flatten()
}

fn is_digits(path: &Path, len: usize) -> bool {
    dir_digits(path, len).is_some()
}

fn has_library_ledgers(root: &Path) -> Result<bool> {
    Ok(root.join(crate::ledger::LIBRARY_DIR).is_dir()
        && !crate::ledger::Store::library(root).owners()?.is_empty())
}

/// Meeting folders by the short hex ID their names end with (`-<6 hex>`),
/// each list in the order given.
fn dirs_by_hex(dirs: Vec<PathBuf>) -> HashMap<String, Vec<PathBuf>> {
    let mut out: HashMap<String, Vec<PathBuf>> = HashMap::new();
    for dir in dirs {
        let hex = dir
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.rsplit_once('-'))
            .map(|(_, hex)| hex.to_owned());
        if let Some(hex) = hex {
            out.entry(hex).or_default().push(dir);
        }
    }
    out
}

/// What the `person.md` files under `people` look like now ([`PeopleStamp`]).
fn people_stamp(people: &Path) -> Result<PeopleStamp> {
    let mut out = Vec::new();
    for dir in subdirs(people)? {
        let path = dir.join(paths::PERSON_MD);
        match fs::metadata(&path) {
            Ok(m) if m.is_file() => out.push((path, m.len(), m.modified().ok())),
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            // The listing skips it as well; it is read again once it can be.
            Err(_) => out.push((path, u64::MAX, None)),
        }
    }
    out.sort();
    Ok(out)
}

/// Distinguishes missing canonical files from failed discovery.
pub(crate) fn canonical_file_present(path: &Path) -> Result<bool> {
    match fs::metadata(path) {
        Ok(metadata) => Ok(metadata.is_file()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(Error::io_at(path, error)),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MeetingWrite<'a> {
    QueueOnly {
        synced: bool,
    },
    /// Everything but `meeting.json`, for a meeting already listed for repair.
    RenderedOnly,
    KeepAll,
    Refuse(&'a str),
}

/// The one check of every path a meeting save writes in `dir`, shared by
/// the writer (before its first write) and a removal's preflight (before
/// its first unlink), so neither can miss an output the other writes.
fn check_record_outputs(
    store: &crate::cleanup::StoreRoot,
    dir: &Path,
) -> std::result::Result<(), (PathBuf, crate::cleanup::Doubt)> {
    for name in [paths::MEETING_JSON, paths::MEETING_MD] {
        store.check(&dir.join(name), fs::Metadata::is_file)?;
    }
    store.check(
        &dir.join(paths::MEETING_TEMPLATES_DIR),
        fs::Metadata::is_dir,
    )?;
    Ok(())
}

pub(crate) fn publish_kept_templates(lib: &Library, kept: &[crate::cleanup::LeftItem]) {
    if kept.is_empty() {
        return;
    }
    if let Err(error) = crate::activity::CleanupReceipt::TemplateFiles.publish(
        lib,
        "Saved meeting; kept existing template files.".into(),
        kept,
    ) {
        tracing::warn!(
            code = error.code(),
            "could not publish the kept template files receipt"
        );
    }
}

/// Reads a `YYYY/MM` month folder once, returning both its non-hidden child
/// directories (for [`MeetingLookup`]) and all entry names (for batched
/// session-meeting lookups).
fn read_month_dir(dir: &Path) -> Result<(Vec<PathBuf>, Vec<OsString>)> {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok((Vec::new(), Vec::new())),
        Err(e) => return Err(Error::io_at(dir, e)),
    };
    let mut dirs = Vec::new();
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| Error::io_at(dir, e))?;
        let name = entry.file_name();
        names.push(name.clone());
        if name.to_string_lossy().starts_with('.') {
            continue;
        }
        if entry
            .file_type()
            .map_err(|e| Error::io_at(&entry.path(), e))?
            .is_dir()
        {
            dirs.push(entry.path());
        }
    }
    names.sort();
    Ok((dirs, names))
}

/// Child folders of `dir`, skipping hidden ones; empty if `dir` is missing.
fn subdirs(dir: &Path) -> Result<Vec<PathBuf>> {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(Error::io_at(dir, e)),
    };
    let mut out = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| Error::io_at(dir, e))?;
        if entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        if entry
            .file_type()
            .map_err(|e| Error::io_at(&entry.path(), e))?
            .is_dir()
        {
            out.push(entry.path());
        }
    }
    out.sort();
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SpeakerId;
    use crate::schema::tests::sample_meeting;
    use crate::schema::{
        Assignment, Strength, VoiceprintKind, VoiceprintOrigin, VoiceprintSource, encode_vector,
        voiceprint_id,
    };

    #[test]
    fn parallel_reads_keep_the_order_and_count_every_read() {
        let dirs: Vec<PathBuf> = (0..41).map(|n| PathBuf::from(n.to_string())).collect();
        let before = meeting_reads();
        let read = read_each(&dirs, |dir| {
            add_meeting_reads(1);
            (dir.to_owned(), std::thread::current().id())
        });
        assert_eq!(meeting_reads() - before, 41);
        assert!(read.iter().map(|(dir, _)| dir).eq(&dirs));
        let threads: std::collections::HashSet<_> = read.iter().map(|(_, id)| *id).collect();
        let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
        assert_eq!(threads.len() > 1, cores > 1);
    }

    #[test]
    fn r65_template_save_preserves_unlisted_and_changed_markdown() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path().join("library"))
            .unwrap()
            .with_cleanup_profile(&tmp.path().join("data"));
        let mut m = sample_meeting();
        m.template_results.push(
            serde_json::from_value(serde_json::json!({
                "template_id": "notes", "template_name": "Notes", "instructions_sha256": "",
                "provider": "synthetic", "created_at": m.started_at, "markdown": "Rendered notes",
            }))
            .unwrap(),
        );
        let dir = lib.write(|tx| tx.create_meeting_dir(&m)).unwrap();
        let folder = dir.join(paths::MEETING_TEMPLATES_DIR);
        fs::create_dir(&folder).unwrap();
        let rendered = folder.join("notes.md");
        let record = dir.join(paths::MEETING_JSON);
        for listed in [false, true] {
            if listed {
                lib.write(|tx| tx.save_meeting(&m)).unwrap();
            }
            fs::write(&rendered, "Personal notes").unwrap();
            let tag = if listed {
                "edited-template"
            } else {
                "unlisted-template"
            };
            m.tags.push(tag.into());
            lib.write(|tx| tx.save_meeting(&m)).unwrap();
            assert_eq!(fs::read_to_string(&rendered).unwrap(), "Personal notes");
            assert!(lib.load_meeting(&m.id).unwrap().tags.contains(&tag.into()));
            let snap =
                crate::activity::snapshot(&lib, &Probe(std::process::id()), schema::now()).unwrap();
            assert!(
                snap.cleanup_details
                    .values()
                    .any(|details| details.text.contains("notes.md"))
            );

            let before = fs::read(&record).unwrap();
            let mut rerun = m.clone();
            rerun.template_results[0].markdown = "Rerun notes".into();
            let err = lib
                .write(|tx| tx.save_meeting_for_template(&rerun, "notes"))
                .unwrap_err();
            assert!(matches!(err, Error::AlreadyExists(ref path) if path.contains("notes.md")));
            assert_eq!(fs::read(&record).unwrap(), before);
            assert_eq!(fs::read_to_string(&rendered).unwrap(), "Personal notes");
            fs::remove_file(&rendered).unwrap();
        }
        lib.write(|tx| tx.save_meeting(&m)).unwrap();
        let unrelated = folder.join("research.md");
        assert!(rendered.is_file());
        fs::write(&unrelated, "Personal notes").unwrap();

        m.template_results.clear();
        lib.write(|tx| tx.save_meeting(&m)).unwrap();
        assert!(!rendered.exists());
        assert_eq!(fs::read_to_string(unrelated).unwrap(), "Personal notes");

        fs::write(&rendered, "New personal notes").unwrap();
        lib.write(|tx| tx.save_meeting(&m)).unwrap();
        assert_eq!(fs::read_to_string(rendered).unwrap(), "New personal notes");
    }

    #[test]
    fn r67_migrated_template_proves_v030_speaker_wording_and_keeps_edits() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("library");
        let data = tmp.path().join("data");
        let mut m = sample_meeting();
        let tpl = |id: &str, body: &str| {
            serde_json::from_value(serde_json::json!({
                "template_id": id,
                "template_name": id,
                "instructions_sha256": "",
                "provider": "synthetic",
                "created_at": m.started_at,
                "markdown": body,
            }))
            .unwrap()
        };
        m.template_results = vec![
            tpl(
                "notes",
                "{{S1}} opened the review. {{S2}} agreed to send the plan.",
            ),
            tpl("edited", "Original"),
        ];
        m.template_results[0].template_name = "Notes".into();
        let lib = Library::open(&root).unwrap().with_cleanup_profile(&data);
        let dir = lib
            .write(|tx| {
                tx.save_person(&Person::new(
                    PersonId::parse("p-a1a1a1").unwrap(),
                    "Ana Synthetic",
                ))?;
                let dir = tx.create_meeting_dir(&m)?;
                tx.save_meeting(&m)?;
                Ok(dir)
            })
            .unwrap();
        let notes = dir.join(paths::MEETING_TEMPLATES_DIR).join("notes.md");
        let edited = dir.join(paths::MEETING_TEMPLATES_DIR).join("edited.md");
        fs::write(&edited, "Hand edited before upgrade").unwrap();

        // Exact bytes written by the tagged v0.3.0 renderer.
        fs::write(
            &notes,
            include_bytes!("../tests/fixtures/template-v030/notes.md"),
        )
        .unwrap();
        // Simulate 0.3.0 upgrade (no .ledger directory).
        fs::remove_dir_all(root.join(".ledger")).unwrap();
        let lib = Library::open(&root).unwrap().with_cleanup_profile(&data);
        m.title = Some("Renamed after upgrade".into());
        m.tags.push("upgraded".into());
        m.template_results[0].markdown = "Rendered notes v2".into();
        lib.write(|tx| tx.save_meeting(&m)).unwrap();
        assert_eq!(
            lib.load_meeting(&m.id).unwrap().title.as_deref(),
            Some("Renamed after upgrade")
        );
        assert!(
            fs::read_to_string(&notes)
                .unwrap()
                .contains("Rendered notes v2")
        );
        assert_eq!(
            fs::read_to_string(&edited).unwrap(),
            "Hand edited before upgrade"
        );
        assert!(matches!(
            ledger::Store::library(&root).current_mark(
                &ledger::Owner::Meeting(m.id.clone()),
                &notes,
                ledger::Kind::Record
            ),
            Some(ledger::Mark::FullFile { .. })
        ));
        struct Idle;
        impl ProcessProbe for Idle {
            fn is_alive(&self, _pid: u32) -> bool {
                false
            }
            fn current_pid(&self) -> u32 {
                std::process::id()
            }
        }
        let snap = crate::activity::snapshot(&lib, &Idle, schema::now()).unwrap();
        assert!(
            snap.cleanup_details
                .values()
                .any(|d| d.text.contains("edited.md")),
            "expected kept edited.md to be reported in Activity: {:?}",
            snap.cleanup_details
                .iter()
                .map(|(k, v)| (k.as_str(), v.text.as_str()))
                .collect::<Vec<_>>()
        );

        // Simulate an already-migrated ledger whose entries still carry Mark::Rewritten.
        let store = ledger::Store::library(&root);
        let owner = ledger::Owner::Meeting(m.id.clone());
        let mut led = store.read(&owner).unwrap().unwrap();
        for entry in &mut led.entries {
            if entry.kind == ledger::Kind::Record
                && store.resolve(entry).parent() == Some(&dir.join(paths::MEETING_TEMPLATES_DIR))
            {
                entry.mark = ledger::Mark::Rewritten;
            }
        }
        store.write(&led).unwrap();
        m.title = Some("Renamed with rewritten mark".into());
        m.template_results[0].markdown = "Rendered notes v3".into();
        lib.write(|tx| tx.save_meeting_for_template(&m, "notes"))
            .unwrap();
        assert_eq!(
            lib.load_meeting(&m.id).unwrap().title.as_deref(),
            Some("Renamed with rewritten mark")
        );
        assert!(
            fs::read_to_string(&notes)
                .unwrap()
                .contains("Rendered notes v3")
        );
        assert_eq!(
            fs::read_to_string(&edited).unwrap(),
            "Hand edited before upgrade"
        );
        assert!(matches!(
            store.current_mark(&owner, &notes, ledger::Kind::Record),
            Some(ledger::Mark::FullFile { .. })
        ));

        // Person rename across two meetings must not stop half-applied on an edited template.
        let person = ana();
        let mut m2 = sample_meeting();
        m2.id = MeetingId::parse("m-8e4b3d").unwrap();
        m2.title = Some("Second meeting".into());
        for meeting in [&mut m, &mut m2] {
            meeting.speakers[0].person_id = Some(person.id.clone());
        }
        let mut index = crate::index::Index::open(&root).unwrap();
        lib.write(|tx| {
            tx.save_person(&person)?;
            tx.save_meeting(&m)?;
            tx.create_meeting_dir(&m2)?;
            tx.save_meeting(&m2)?;
            index.upsert_person(tx, &person)?;
            index.upsert_meeting(tx, &m)?;
            index.upsert_meeting(tx, &m2)
        })
        .unwrap();
        let spec = crate::ops::PersonEditSpec {
            name: Some("Ana Renamed".into()),
            ..Default::default()
        };
        let out = lib
            .write(|tx| crate::ops::edit_person(tx, &mut index, &person.id, &spec))
            .unwrap();
        assert_eq!(out.meetings_rerendered, 2);
        assert_eq!(
            fs::read_to_string(&edited).unwrap(),
            "Hand edited before upgrade"
        );
        assert!(
            fs::read_to_string(lib.meeting_dir(&m2.id).unwrap().join(paths::MEETING_MD))
                .unwrap()
                .contains("Ana Renamed")
        );

        // Forgetting the person must also keep a hand-edited current template and finish.
        fs::write(&notes, "Hand edited current notes").unwrap();
        let forgotten = lib
            .write(|tx| crate::ops::forget_person(tx, &mut index, person.id.as_str()))
            .unwrap();
        assert_eq!(forgotten.meetings_changed.len(), 2);
        assert_eq!(
            fs::read_to_string(&notes).unwrap(),
            "Hand edited current notes"
        );
        let snap = crate::activity::snapshot(&lib, &Idle, schema::now()).unwrap();
        assert!(
            snap.cleanup_details["template-files"]
                .text
                .contains("notes.md")
        );
    }

    #[test]
    fn unchanged_templates_skip_rewrite_and_ledger_churn() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("library");
        let lib = Library::open(&root)
            .unwrap()
            .with_cleanup_profile(&tmp.path().join("data"));
        let mut m = sample_meeting();
        let tpl = |id: &str, body: &str| {
            serde_json::from_value(serde_json::json!({
                "template_id": id,
                "template_name": id,
                "instructions_sha256": "",
                "provider": "synthetic",
                "created_at": m.started_at,
                "markdown": body,
            }))
            .unwrap()
        };
        m.template_results = vec![tpl("alpha", "Alpha body"), tpl("beta", "Beta body")];
        let dir = lib
            .write(|tx| {
                let dir = tx.create_meeting_dir(&m)?;
                tx.save_meeting(&m)?;
                Ok(dir)
            })
            .unwrap();
        let alpha = dir.join(paths::MEETING_TEMPLATES_DIR).join("alpha.md");
        let beta = dir.join(paths::MEETING_TEMPLATES_DIR).join("beta.md");
        let store = ledger::Store::library(&root);
        let owner = ledger::Owner::Meeting(m.id.clone());
        let ledger_path = store.file(&owner);
        let version =
            |p: &Path| crate::cleanup::FileVersion::from_file(&fs::File::open(p).unwrap()).unwrap();

        let alpha_v0 = version(&alpha);
        let beta_v0 = version(&beta);
        let ledger_v0 = version(&ledger_path);

        // Unrelated metadata edit must not rewrite unchanged template files or the ledger.
        m.tags.push("tag-only".into());
        lib.write(|tx| tx.save_meeting(&m)).unwrap();
        assert_eq!(
            version(&alpha),
            alpha_v0,
            "unchanged template alpha.md must not be rewritten"
        );
        assert_eq!(
            version(&beta),
            beta_v0,
            "unchanged template beta.md must not be rewritten"
        );
        assert_eq!(
            version(&ledger_path),
            ledger_v0,
            "unchanged template marks must not rewrite the ledger"
        );

        // Changing one template rewrites only that template and updates its ledger mark.
        m.template_results[0].markdown = "Alpha updated".into();
        lib.write(|tx| tx.save_meeting(&m)).unwrap();
        assert_ne!(version(&alpha), alpha_v0);
        assert_eq!(
            version(&beta),
            beta_v0,
            "sibling unchanged template beta.md must not be rewritten"
        );
        assert!(
            fs::read_to_string(&alpha)
                .unwrap()
                .contains("Alpha updated")
        );
        assert!(matches!(
            store.current_mark(&owner, &alpha, ledger::Kind::Record),
            Some(ledger::Mark::FullFile { .. })
        ));
    }

    #[test]
    fn late_external_edit_or_delete_of_unchanged_template_is_not_skipped() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("library");
        let data = tmp.path().join("data");
        let lib = Library::open(&root).unwrap().with_cleanup_profile(&data);
        let mut m = sample_meeting();
        let tpl: crate::schema::TemplateResult = serde_json::from_value(serde_json::json!({
            "template_id": "alpha",
            "template_name": "alpha",
            "instructions_sha256": "",
            "provider": "synthetic",
            "created_at": m.started_at,
            "markdown": "Alpha body",
        }))
        .unwrap();
        m.template_results = vec![tpl];
        let dir = lib
            .write(|tx| {
                let dir = tx.create_meeting_dir(&m)?;
                tx.save_meeting(&m)?;
                Ok(dir)
            })
            .unwrap();
        let alpha = dir.join(paths::MEETING_TEMPLATES_DIR).join("alpha.md");
        let store = ledger::Store::library(&root);
        let owner = ledger::Owner::Meeting(m.id.clone());
        let original_bytes = fs::read(&alpha).unwrap();
        let original_mark = store
            .current_mark(&owner, &alpha, ledger::Kind::Record)
            .unwrap();

        // 1. External edit between preflight and skip must preserve the edited bytes,
        // emit a kept-output notice (Left::Changed), and keep the prior ledger mark.
        let edited_bytes = b"# alpha\n\nHand-edited late!\n";
        let alpha_for_edit = alpha.clone();
        AFTER_MEETING_MD.with(|cell| {
            *cell.borrow_mut() = Some(Box::new(move || {
                fs::write(&alpha_for_edit, edited_bytes).unwrap();
            }));
        });
        m.tags.push("late-edit".into());
        let mut kept = Vec::new();
        lib.write(|tx| tx.save_meeting_keeping_templates(&m, Some(&mut kept)))
            .unwrap();
        assert_eq!(fs::read(&alpha).unwrap(), edited_bytes);
        assert!(
            kept.iter()
                .any(|item| item.path == alpha && item.reason == crate::cleanup::Left::Changed),
            "late external edit of an unchanged template must report Left::Changed, got {kept:?}"
        );
        let ledger = store.read(&owner).unwrap().unwrap();
        let entry = ledger
            .entries
            .iter()
            .find(|e| store.resolve(e) == alpha)
            .unwrap();
        assert_eq!(entry.mark, original_mark);

        // Restore original bytes so preflight verifies unchanged again.
        fs::write(&alpha, &original_bytes).unwrap();

        // 2. External deletion between preflight and skip must recreate the template file
        // instead of silently skipping.
        let alpha_for_delete = alpha.clone();
        AFTER_MEETING_MD.with(|cell| {
            *cell.borrow_mut() = Some(Box::new(move || {
                fs::remove_file(&alpha_for_delete).unwrap();
            }));
        });
        m.tags.push("late-delete".into());
        lib.write(|tx| tx.save_meeting(&m)).unwrap();
        assert!(
            alpha.is_file(),
            "late external deletion of an unchanged template must recreate the file"
        );
        assert_eq!(fs::read(&alpha).unwrap(), original_bytes);
        assert_eq!(
            store.current_mark(&owner, &alpha, ledger::Kind::Record),
            Some(original_mark)
        );
    }

    #[cfg(unix)]
    #[test]
    fn late_symlinked_templates_dir_fails_closed_without_writing_outside() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("library");
        let data = tmp.path().join("data");
        let outside = tmp.path().join("outside-empty");
        fs::create_dir_all(&outside).unwrap();
        let lib = Library::open(&root).unwrap().with_cleanup_profile(&data);
        let mut m = sample_meeting();
        let tpl: crate::schema::TemplateResult = serde_json::from_value(serde_json::json!({
            "template_id": "alpha",
            "template_name": "alpha",
            "instructions_sha256": "",
            "provider": "synthetic",
            "created_at": m.started_at,
            "markdown": "Alpha body",
        }))
        .unwrap();
        m.template_results = vec![tpl];
        let dir = lib
            .write(|tx| {
                let dir = tx.create_meeting_dir(&m)?;
                tx.save_meeting(&m)?;
                Ok(dir)
            })
            .unwrap();
        let templates_dir = dir.join(paths::MEETING_TEMPLATES_DIR);
        assert!(templates_dir.join("alpha.md").is_file());

        // Between preflight and the fallback write, swap templates/ for a symlink
        // pointing to an empty external directory.
        let templates_for_hook = templates_dir.clone();
        let outside_for_hook = outside.clone();
        AFTER_MEETING_MD.with(|cell| {
            *cell.borrow_mut() = Some(Box::new(move || {
                fs::remove_dir_all(&templates_for_hook).unwrap();
                std::os::unix::fs::symlink(&outside_for_hook, &templates_for_hook).unwrap();
            }));
        });
        m.tags.push("late-symlink-templates".into());
        let err = lib.write(|tx| tx.save_meeting(&m)).unwrap_err();
        assert!(!err.to_string().is_empty());
        assert!(
            fs::read_dir(&outside).unwrap().next().is_none(),
            "late symlinked templates/ must fail closed without writing anything outside the library"
        );
    }

    #[cfg(unix)]
    #[test]
    fn af_core_save_refuses_a_linked_templates_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path().join("library")).unwrap();
        let m = sample_meeting();
        let dir = lib
            .write(|tx| {
                let dir = tx.create_meeting_dir(&m)?;
                tx.save_meeting(&m)?;
                Ok(dir)
            })
            .unwrap();
        let outside = tmp.path().join("outside");
        fs::create_dir(&outside).unwrap();
        let unrelated = outside.join("research.md");
        fs::write(&unrelated, "Personal notes").unwrap();
        std::os::unix::fs::symlink(&outside, dir.join(paths::MEETING_TEMPLATES_DIR)).unwrap();

        assert!(lib.write(|tx| tx.save_meeting(&m)).is_err());
        assert_eq!(fs::read_to_string(unrelated).unwrap(), "Personal notes");
    }

    fn ana() -> Person {
        let mut p = Person::new(PersonId::parse("p-a1a1a1").unwrap(), "Ana Example");
        p.emails.push("Ana@Example.com".into());
        p.aliases.push("Aninha".into());
        p
    }

    fn vp(person: &PersonId, start: f64) -> Voiceprint {
        Voiceprint {
            id: voiceprint_id(
                person,
                "fake",
                VoiceprintOrigin::Meeting {
                    id: &MeetingId::parse("m-7f3a2c").unwrap(),
                },
                start,
                start + 2.0,
                VoiceprintKind::Hint,
            ),
            model: "fake".into(),
            dim: 2,
            vector_b64: encode_vector(&[0.6, 0.8]),
            source: VoiceprintSource {
                kind: VoiceprintKind::Hint,
                meeting_id: MeetingId::parse("m-7f3a2c").ok(),
                sha256: None,
                start,
                end: start + 2.0,
                ranges: Vec::new(),
                speaker_id: None,
                speaker_track: None,
                speaker_namespace: String::new(),
                line: None,
            },
            device: None,
            strength: Strength::Confirmed,
            created_at: schema::now(),
        }
    }

    #[test]
    fn interrupted_line_merge_recovers_only_unpublished_withdrawals() {
        for published in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let lib = Library::open(tmp.path()).unwrap();
            let mut meeting = sample_meeting();
            let person = ana();
            let mut prints = Voiceprints::empty(person.id.clone());
            prints.embeddings.push(vp(&person.id, 0.0));
            lib.write(|tx| {
                tx.create_meeting_dir(&meeting)?;
                tx.save_meeting(&meeting)?;
                tx.save_person(&person)?;
                tx.save_voiceprints(&prints)?;
                // Simulate process exit on either side of the meeting rename.
                tx.begin_transcript_merge(&meeting.id)?;
                tx.save_voiceprints(&Voiceprints::empty(person.id.clone()))?;
                if published {
                    meeting.segments[0].speaker = None;
                    tx.publish_meeting_edit(&meeting)?;
                }
                Ok(())
            })
            .unwrap();
            assert!(
                lib.load_voiceprints(&person.id)
                    .unwrap()
                    .embeddings
                    .is_empty()
            );
            Library::open(tmp.path())
                .unwrap()
                .write(|tx| {
                    assert_eq!(tx.load_meeting(&meeting.id)?, meeting);
                    let recovered = tx.library().load_voiceprints(&person.id)?;
                    assert_eq!(recovered.embeddings.len(), usize::from(!published));
                    Ok(())
                })
                .unwrap();
        }
    }

    #[test]
    fn interrupted_merge_waits_for_a_partial_folder_but_releases_a_deleted_meeting() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path()).unwrap();
        let meeting = sample_meeting();
        let person = ana();
        let mut prints = Voiceprints::empty(person.id.clone());
        prints.embeddings.push(vp(&person.id, 0.0));
        let dir = lib
            .write(|tx| {
                let dir = tx.create_meeting_dir(&meeting)?;
                tx.save_meeting(&meeting)?;
                tx.save_person(&person)?;
                tx.save_voiceprints(&prints)?;
                tx.begin_transcript_merge(&meeting.id)?;
                tx.save_voiceprints(&Voiceprints::empty(person.id.clone()))?;
                fs::remove_file(dir.join(paths::MEETING_JSON)).unwrap();
                let error = tx
                    .finish_transcript_merge::<()>(Err(Error::InvalidInput("merge stopped".into())))
                    .unwrap_err();
                assert_eq!(error.code(), "invalid_input");
                assert!(error.to_string().contains("merge stopped"));
                assert!(error.to_string().contains(".pending-line-merge.json"));
                Ok(dir)
            })
            .unwrap();
        let receipt = lib.root().join(".pending-line-merge.json");
        assert!(lib.write(|_| Ok(())).is_err());
        assert!(receipt.is_file());
        let opts = crate::lifecycle::DeleteOptions {
            journal_root: tmp.path().join("journal"),
            cache_dir: None,
        };
        let other = MeetingId::parse("m-000011").unwrap();
        assert!(crate::lifecycle::delete_meeting(&lib, &Probe(1), &opts, &other).is_err());
        let plan = crate::lifecycle::recheck_delete_preview(
            &lib,
            &Probe(1),
            &opts,
            &meeting.id,
            || Ok(()),
        )
        .unwrap();
        assert!(receipt.is_file());
        assert!(dir.is_dir());
        assert!(lib.write(|_| Ok(())).is_err());
        let deleted = crate::lifecycle::delete_meeting_with_actions(
            &lib,
            &Probe(1),
            &opts,
            &meeting.id,
            Some(plan.preview_confirmation.as_deref().unwrap()),
            crate::lifecycle::DeleteActionChoice::default(),
            || Ok(()),
        )
        .unwrap();
        assert_eq!(deleted.state, crate::lifecycle::DeleteState::Deleted);
        assert!(!receipt.exists());
        lib.write(|tx| tx.save_person(&person)).unwrap();
        assert!(!receipt.exists());
        assert!(
            lib.load_voiceprints(&person.id)
                .unwrap()
                .embeddings
                .is_empty()
        );
    }

    #[test]
    fn r41_recognizes_storage_from_durable_library_evidence() {
        let tmp = tempfile::tempdir().unwrap();
        let source = Library::open(tmp.path().join("source")).unwrap();
        let target = Library::open(tmp.path().join("target")).unwrap();
        let meeting = sample_meeting();
        source
            .write(|tx| {
                tx.create_meeting_dir(&meeting)?;
                tx.save_meeting(&meeting)
            })
            .unwrap();
        let audio = source.meeting_dir(&meeting.id).unwrap().join("audio.wav");
        fs::write(&audio, b"synthetic recording").unwrap();
        for dir in [paths::PEOPLE_DIR, paths::QUEUE_DIR, paths::INDEX_DIR] {
            fs::remove_dir_all(source.root().join(dir)).unwrap();
        }

        let calendar = source.root().join("2026");
        let parked = tmp.path().join("parked-calendar");
        fs::rename(&calendar, &parked).unwrap();
        let loose_audio = source.root().join("loose.wav");
        fs::write(&loose_audio, b"synthetic staged track").unwrap();
        assert!(Library::open_existing(source.root()).is_ok());
        assert!(target.is_managed_media(&loose_audio).unwrap());

        fs::rename(parked, calendar).unwrap();
        fs::remove_dir_all(source.root().join(crate::ledger::LIBRARY_DIR)).unwrap();
        assert!(target.is_managed_media(&audio).unwrap());

        let external = tmp.path().join("external/2026/11/archive");
        fs::create_dir_all(&external).unwrap();
        let external_audio = external.join("external.wav");
        fs::write(&external_audio, b"synthetic external track").unwrap();
        assert!(!target.is_managed_media(&external_audio).unwrap());
    }

    #[test]
    fn create_save_load_and_update_rerenders() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path()).unwrap();
        let m = sample_meeting();
        lib.write(|tx| {
            let dir = tx.create_meeting_dir(&m)?;
            assert!(dir.ends_with("2026/11/2026-11-13-1400-roadmap-review-7f3a2c"));
            tx.save_meeting(&m)
        })
        .unwrap();
        assert_eq!(lib.list_meeting_dirs().unwrap().len(), 1);
        assert_eq!(lib.load_meeting(&m.id).unwrap(), m);
        let dir = lib.meeting_dir(&m.id).unwrap();
        let md = fs::read_to_string(dir.join(paths::MEETING_MD)).unwrap();
        assert!(md.contains("] Voice 1: Hello there."));

        // Naming a person re-renders meeting.md on the next save.
        lib.write(|tx| {
            tx.save_person(&ana())?;
            tx.update_meeting(&m.id, |m| {
                let s = m.speaker_mut(SpeakerId::new(2).unwrap()).unwrap();
                s.person_id = Some(PersonId::parse("p-a1a1a1").unwrap());
                s.assignment = Assignment::Auto;
                Ok(())
            })
        })
        .unwrap();
        let md = fs::read_to_string(dir.join(paths::MEETING_MD)).unwrap();
        assert!(md.contains("[00:00:01] Ana Example: Hello there."));
        assert!(md.contains("[01:01:01] Ana Example: Yes."));
        assert!(lib.load_meeting(&m.id).unwrap().updated_at >= m.updated_at);

        let err = lib.write(|tx| tx.create_meeting_dir(&m)).unwrap_err();
        assert_eq!(err.code(), "already_exists");
        assert_eq!(
            lib.load_meeting(&MeetingId::parse("m-000000").unwrap())
                .unwrap_err()
                .code(),
            "not_found"
        );
        assert_eq!(
            lib.meeting_audio_path(&m).unwrap(),
            Some(dir.join("audio.m4a"))
        );
        assert_ne!(lib.new_meeting_id().unwrap(), m.id);
    }

    #[test]
    fn update_and_upsert_in_one_transaction() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path()).unwrap();
        let m = sample_meeting();
        let p = ana();
        lib.write(|tx| {
            tx.create_meeting_dir(&m)?;
            tx.save_meeting(&m)?;
            tx.save_person(&p)
        })
        .unwrap();
        lib.write(|tx| {
            tx.update_meeting(&m.id, |m| {
                m.tags.push("decision".into());
                Ok(())
            })?;
            tx.upsert_voiceprints(&p.id, vec![vp(&p.id, 1.0), vp(&p.id, 5.0)])?;
            tx.upsert_voiceprints(&p.id, vec![vp(&p.id, 1.0)])
        })
        .unwrap();
        assert_eq!(
            lib.load_meeting(&m.id).unwrap().tags,
            vec!["decision".to_owned()]
        );
        assert_eq!(lib.load_voiceprints(&p.id).unwrap().embeddings.len(), 2);
    }

    #[test]
    fn second_writer_waits_then_is_busy() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path()).unwrap();
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let holder = {
            let lib = lib.clone();
            std::thread::spawn(move || {
                lib.write(|_| {
                    held_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                    Ok(())
                })
                .unwrap();
            })
        };
        held_rx.recv().unwrap();
        let other = Library::open(tmp.path())
            .unwrap()
            .with_lock_wait(Duration::from_millis(150));
        let start = std::time::Instant::now();
        let err = std::thread::spawn(move || other.write(|_| Ok(())).unwrap_err())
            .join()
            .unwrap();
        assert_eq!(err.code(), "library_busy");
        assert!(start.elapsed() >= Duration::from_millis(150));
        release_tx.send(()).unwrap();
        holder.join().unwrap();
        lib.write(|_| Ok(())).unwrap();
    }

    #[test]
    fn people_lookup_by_email_name_and_self() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path()).unwrap();
        let mut me = Person::new(lib.new_person_id(), "Bruno Sample");
        me.is_self = true;
        lib.write(|tx| {
            tx.save_person_with_notes(&ana(), "Prefers mornings.\n")?;
            tx.save_person(&me)
        })
        .unwrap();
        assert_eq!(lib.list_people().unwrap().len(), 2);
        assert_eq!(
            lib.find_person_by_email("ana@example.COM")
                .unwrap()
                .unwrap()
                .name,
            "Ana Example"
        );
        assert_eq!(
            lib.find_person_by_name("  ANA example ")
                .unwrap()
                .unwrap()
                .id,
            ana().id
        );
        assert_eq!(
            lib.find_person_by_name("aninha").unwrap().unwrap().id,
            ana().id
        );
        assert!(lib.find_person_by_name("Nobody").unwrap().is_none());
        assert_eq!(lib.self_person().unwrap().unwrap().id, me.id);

        // save_person keeps notes.
        let mut a = ana();
        a.aliases.push("A.".into());
        lib.write(|tx| tx.save_person(&a)).unwrap();
        let (back, notes) = lib.load_person_with_notes(&a.id).unwrap();
        assert!(back.hue.is_some(), "saving stores the hue");
        a.hue = back.hue;
        assert_eq!(back, a);
        assert_eq!(notes, "Prefers mornings.\n");

        lib.write(|tx| tx.delete_person_dir_listed(&a.id, &[]))
            .unwrap();
        assert_eq!(lib.load_person(&a.id).unwrap_err().code(), "not_found");
        assert!(lib.load_voiceprints(&a.id).unwrap().embeddings.is_empty());
    }

    #[test]
    fn an_identity_change_interrupted_before_meeting_md_leaves_it_vouching_for_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path()).unwrap();
        // A file import (no source_id) and an unrelated healthy meeting.
        let mut adopted = sample_meeting();
        let mut healthy = sample_meeting();
        healthy.id = lib.new_meeting_id().unwrap();
        healthy.recording.as_mut().unwrap().sha256 = "cd".repeat(32);
        healthy.source_id = Some("healthy-source".into());
        lib.write(|tx| {
            for m in [&adopted, &healthy] {
                tx.create_meeting_dir(m)?;
                tx.save_meeting(m)?;
            }
            Ok(())
        })
        .unwrap();
        let md_of = |m: &Meeting| {
            read_meeting_md_identity(&lib.meeting_dir(&m.id).unwrap().join(paths::MEETING_MD))
                .unwrap()
        };
        assert_eq!(md_of(&adopted), Some(MeetingMdIdentity::of(&adopted)));
        assert_eq!(md_of(&healthy), Some(MeetingMdIdentity::of(&healthy)));
        let interrupted = |m: &Meeting| {
            FAIL_AFTER_MEETING_JSON.set(true);
            let error = lib.write(|tx| tx.save_meeting(m)).unwrap_err();
            assert!(error.to_string().contains("failpoint"), "{error}");
            assert!(!FAIL_AFTER_MEETING_JSON.get());
        };

        // A change that keeps the identity writes meeting.md once: stopped
        // after meeting.json, the old file still vouches, truthfully.
        adopted.duration_s += 60.0;
        interrupted(&adopted);
        assert_eq!(
            lib.load_meeting(&adopted.id).unwrap().duration_s,
            adopted.duration_s
        );
        assert_eq!(md_of(&adopted), Some(MeetingMdIdentity::of(&adopted)));

        // A manifest adopts it: a source_id reaches meeting.json, the
        // interruption comes before meeting.md. The file must not vouch for
        // the old identity, not even its recording hash.
        let before = MeetingMdIdentity::of(&adopted);
        adopted.source_id = Some("manifest-source".into());
        assert!(!before.holds_for(&MeetingMdIdentity::of(&adopted)));
        interrupted(&adopted);
        assert_eq!(
            lib.load_meeting(&adopted.id).unwrap().source_id.as_deref(),
            Some("manifest-source")
        );
        let dir = lib.meeting_dir(&adopted.id).unwrap();
        let md = fs::read_to_string(dir.join(paths::MEETING_MD)).unwrap();
        assert!(md.contains("pending: true"), "{md}");
        assert_eq!(md_of(&adopted), None);
        // Its unrelated neighbour keeps vouching for itself.
        assert_eq!(md_of(&healthy), Some(MeetingMdIdentity::of(&healthy)));

        // A pending file is replaced only by a complete save.
        lib.write(|tx| tx.save_meeting(&adopted)).unwrap();
        assert_eq!(md_of(&adopted), Some(MeetingMdIdentity::of(&adopted)));

        // A meeting.md an earlier version wrote vouches only for the
        // recording hash: keeping it needs no pending step, changing it does.
        let legacy = MeetingMdIdentity {
            provenance: None,
            ..MeetingMdIdentity::of(&adopted)
        };
        assert!(legacy.holds_for(&MeetingMdIdentity::of(&adopted)));
        let mut other = adopted.clone();
        other.recording.as_mut().unwrap().sha256 = "ef".repeat(32);
        assert!(!legacy.holds_for(&MeetingMdIdentity::of(&other)));
    }

    #[test]
    fn newer_schema_is_not_loaded_or_updated() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path()).unwrap();
        let m = sample_meeting();
        lib.write(|tx| {
            tx.create_meeting_dir(&m)?;
            tx.save_meeting(&m)
        })
        .unwrap();
        // Saving always writes this crate's version.
        let mut old = m.clone();
        old.schema_version = 0;
        lib.write(|tx| tx.save_meeting(&old)).unwrap();
        assert_eq!(
            lib.load_meeting(&m.id).unwrap().schema_version,
            SCHEMA_VERSION
        );

        let path = lib.meeting_dir(&m.id).unwrap().join(paths::MEETING_JSON);
        let mut v: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        v["schema_version"] = (SCHEMA_VERSION + 1).into();
        v["future_field"] = "kept".into();
        let newer = serde_json::to_string_pretty(&v).unwrap();
        fs::write(&path, &newer).unwrap();

        let err = lib.load_meeting(&m.id).unwrap_err();
        assert_eq!(err.code(), "schema");
        assert!(err.to_string().contains("newer BroScribe"), "{err}");
        assert!(err.to_string().contains(path.to_str().unwrap()), "{err}");
        let err = lib
            .write(|tx| tx.update_meeting(&m.id, |_| Ok(())))
            .unwrap_err();
        assert_eq!(err.code(), "schema");
        assert_eq!(fs::read_to_string(&path).unwrap(), newer);
        // Nor overwritten by a plain save.
        assert_eq!(
            lib.write(|tx| tx.save_meeting(&m)).unwrap_err().code(),
            "schema"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), newer);

        let vp = lib.person_dir(&ana().id).join(paths::VOICEPRINTS_JSON);
        fs::create_dir_all(vp.parent().unwrap()).unwrap();
        fs::write(&vp, r#"{"schema_version": 9, "person_id": "p-a1a1a1"}"#).unwrap();
        assert_eq!(
            lib.load_voiceprints(&ana().id).unwrap_err().code(),
            "schema"
        );
    }

    #[test]
    fn people_get_the_least_used_hue_and_never_change_it() {
        use crate::schema::{PERSON_HUES, derived_hue};
        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path()).unwrap();
        let ids: Vec<PersonId> = (0..9)
            .map(|n| PersonId::parse(&format!("p-{n}{n}{n}{n}{n}{n}")).unwrap())
            .collect();
        for (n, id) in ids.iter().take(8).enumerate() {
            lib.write(|tx| tx.save_person(&Person::new(id.clone(), format!("Synthetic {n}"))))
                .unwrap();
        }
        let hues: Vec<u8> = ids[..8]
            .iter()
            .map(|id| lib.load_person(id).unwrap().hue.unwrap())
            .collect();
        // Each new person takes the least-used hue, the lowest on a tie.
        assert_eq!(hues, [1, 2, 3, 4, 5, 6, 7, 1]);

        // Saving again with another hue, or none, keeps the stored one.
        let mut first = lib.load_person(&ids[0]).unwrap();
        first.hue = Some(PERSON_HUES);
        first.name = "Synthetic renamed".into();
        lib.write(|tx| tx.save_person(&first)).unwrap();
        lib.write(|tx| tx.save_person(&Person::new(ids[0].clone(), "Synthetic again")))
            .unwrap();
        assert_eq!(lib.load_person(&ids[0]).unwrap().hue, Some(1));

        // A file written before hues existed reads with the derived hue,
        // and keeps it when saved.
        let legacy = Person::new(ids[8].clone(), "Synthetic legacy");
        fs::create_dir_all(lib.person_dir(&ids[8])).unwrap();
        fs::write(
            lib.person_dir(&ids[8]).join(paths::PERSON_MD),
            render_person_md(&legacy, "").unwrap(),
        )
        .unwrap();
        let read = lib.load_person(&ids[8]).unwrap();
        assert_eq!(read.hue, None);
        assert_eq!(read.hue(), derived_hue(&ids[8]));
        lib.write(|tx| tx.save_person(&read)).unwrap();
        assert_eq!(
            lib.load_person(&ids[8]).unwrap().hue,
            Some(derived_hue(&ids[8]))
        );
    }

    #[test]
    fn unreadable_person_does_not_break_writes() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path()).unwrap();
        let mut bo = Person::new(PersonId::parse("p-b2b2b2").unwrap(), "Bo Example");
        lib.write(|tx| tx.save_person(&bo)).unwrap();
        // The first person in an empty library takes the first hue.
        bo.hue = Some(1);
        // The meeting's speaker 1 is linked to ana, whose file is corrupt.
        let bad = lib.person_dir(&ana().id).join(paths::PERSON_MD);
        fs::create_dir_all(bad.parent().unwrap()).unwrap();
        fs::write(&bad, "---\nnot: [valid\n").unwrap();

        let (people, skipped) = lib.list_people_with_skipped().unwrap();
        assert_eq!(people, vec![bo.clone()]);
        assert_eq!(skipped.len(), 1);
        assert_eq!(skipped[0].path, bad);
        assert_eq!(lib.list_people().unwrap(), vec![bo.clone()]);
        assert_eq!(
            lib.find_person_by_name("bo example").unwrap().unwrap().id,
            bo.id
        );
        assert!(lib.self_person().unwrap().is_none());

        let m = sample_meeting();
        lib.write(|tx| {
            tx.create_meeting_dir(&m)?;
            tx.save_meeting(&m)
        })
        .unwrap();
        let md =
            fs::read_to_string(lib.meeting_dir(&m.id).unwrap().join(paths::MEETING_MD)).unwrap();
        assert!(md.contains("Voice 1: Hello there."), "{md}");
    }

    #[test]
    fn open_existing_does_not_create() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("lib");
        assert_eq!(
            Library::open_existing(&root).unwrap_err().code(),
            "not_found"
        );
        assert!(!root.exists());
        fs::create_dir_all(root.join("2026/11")).unwrap();
        Library::open_existing(&root).unwrap();
        assert!(!root.join(paths::PEOPLE_DIR).exists());
        let other = tmp.path().join("other");
        Library::open(&other).unwrap();
        Library::open_existing(&other).unwrap();
    }

    /// A process probe where only `.0` (this process) is alive.
    struct Probe(u32);

    impl ProcessProbe for Probe {
        fn is_alive(&self, pid: u32) -> bool {
            pid == self.0
        }
        fn current_pid(&self) -> u32 {
            self.0
        }
    }

    #[test]
    fn transaction_lookups_follow_changes_made_during_the_write() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path()).unwrap();
        let mut m = sample_meeting();
        let ana = ana();
        lib.write(|tx| {
            let dir = tx.create_meeting_dir(&m)?;
            tx.save_meeting(&m)?;
            assert_eq!(tx.meeting_dir(&m.id)?, dir);
            // Another step of the same write moves the folder.
            let moved = dir.with_file_name("2026-11-13-1400-renamed-7f3a2c");
            fs::rename(&dir, &moved).unwrap();
            assert_eq!(tx.meeting_dir(&m.id)?, moved);
            assert_eq!(tx.load_meeting(&m.id)?, lib.load_meeting(&m.id)?);
            let missing = MeetingId::parse("m-000000")?;
            assert_eq!(tx.meeting_dir(&missing).unwrap_err().code(), "not_found");

            // meeting.md names a person once their person.md exists, however
            // it was written.
            let s = m.speaker_mut(SpeakerId::new(2).unwrap()).unwrap();
            s.person_id = Some(ana.id.clone());
            s.assignment = Assignment::Auto;
            tx.save_meeting(&m)?;
            let md = || fs::read_to_string(moved.join(paths::MEETING_MD)).unwrap();
            assert!(!md().contains("Ana Example"), "{}", md());
            let person_dir = lib.person_dir(&ana.id);
            fs::create_dir_all(&person_dir).unwrap();
            fs::write(
                person_dir.join(paths::PERSON_MD),
                render_person_md(&ana, "")?,
            )
            .unwrap();
            tx.save_meeting(&m)?;
            assert!(md().contains("Ana Example: Hello there."), "{}", md());
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn meeting_lookup_reads_current_files_and_only_matching_ids() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path()).unwrap();
        let mut m = sample_meeting();
        let dir = lib
            .write(|tx| {
                let dir = tx.create_meeting_dir(&m)?;
                tx.save_meeting(&m)?;
                Ok(dir)
            })
            .unwrap();
        // Folders named for an ID whose meeting.json holds another meeting:
        // one listed before the real folder of `m`, one for an absent ID.
        let mut other = sample_meeting();
        other.id = MeetingId::parse("m-0a0b0c").unwrap();
        let ghost = MeetingId::parse("m-0d0e0f").unwrap();
        for hex in [m.id.short_hex(), ghost.short_hex()] {
            let decoy = dir.with_file_name(format!("0000-decoy-{hex}"));
            fs::create_dir(&decoy).unwrap();
            fsutil::write_json_atomic(&decoy.join(paths::MEETING_JSON), &other).unwrap();
        }

        let lookup = lib.meeting_lookup().unwrap();
        assert_eq!(lookup.load(&m.id).unwrap(), m);
        for id in [&ghost, &other.id] {
            assert_eq!(lookup.load(id).unwrap_err().code(), "not_found");
            assert_eq!(lib.load_meeting(id).unwrap_err().code(), "not_found");
        }

        // A write made while the lookup is held is read back, never a copy
        // from before it.
        m.title = Some("Roadmap review, revised".into());
        lib.write(|tx| tx.save_meeting(&m)).unwrap();
        assert_eq!(lookup.load(&m.id).unwrap(), m);
        assert_eq!(
            lookup.load(&m.id).unwrap(),
            lib.load_meeting(&m.id).unwrap()
        );
    }

    #[test]
    fn sweep_removes_only_temporary_files_of_dead_writers() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path()).unwrap();
        let m = sample_meeting();
        let dir = lib
            .write(|tx| {
                let dir = tx.create_meeting_dir(&m)?;
                tx.save_meeting(&m)?;
                Ok(dir)
            })
            .unwrap();
        let dead = dir.join(".meeting.json.tmp-4242-0000000a");
        let own = dir.join(".meeting.md.tmp-77-0000000b");
        let user = dir.join("notes.tmp-4242-0000000a");
        for f in [&dead, &own, &user] {
            fs::write(f, b"x").unwrap();
        }
        let removed = lib
            .write(|tx| tx.sweep_orphan_temps(&Probe(77), Duration::ZERO))
            .unwrap();
        assert_eq!(removed, 1);
        assert!(!dead.exists() && own.exists() && user.exists());
        assert_eq!(lib.load_meeting(&m.id).unwrap(), m);
    }

    fn prop_config() -> proptest::test_runner::Config {
        let cases = std::env::var("PROPTEST_CASES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or_else(|| {
                let long = std::env::var("BROSCRIBE_PROPTEST_LONG")
                    .is_ok_and(|v| !v.is_empty() && v != "0");
                if long { 256 } else { 32 }
            });
        proptest::test_runner::Config {
            cases,
            source_file: Some(file!()),
            ..Default::default()
        }
    }

    #[test]
    fn prop_fail_after_meeting_json_leaves_pending_repair_and_recovers_to_fresh_rebuild() {
        use proptest::prelude::*;

        let mut runner = proptest::test_runner::TestRunner::new(prop_config());
        let strategy = proptest::collection::vec((0..2usize, any::<bool>(), 0..5usize), 1..=3);
        runner
            .run(&strategy, |steps| {
                let tmp = tempfile::tempdir().unwrap();
                let lib = Library::open(tmp.path()).unwrap();
                let mut ids = Vec::new();
                crate::ops::with_index(&lib, |tx, index| {
                    for idx in 0..2usize {
                        let mut m = sample_meeting();
                        m.id = lib.new_meeting_id()?;
                        m.title = Some(format!("Initial {idx}"));
                        m.add_tag("seed");
                        tx.create_meeting_dir(&m)?;
                        tx.save_meeting(&m)?;
                        index.upsert_meeting(tx, &m)?;
                        ids.push(m.id);
                    }
                    Ok(())
                })
                .unwrap();
                let tags = ["alpha", "beta", "gamma", "delta", "epsilon"];
                for (step_i, (slot, inject_crash, tag_idx)) in steps.into_iter().enumerate() {
                    let id = &ids[slot];
                    let new_title = format!("Step {step_i} Meeting {slot}");
                    let tag = tags[tag_idx];
                    if inject_crash {
                        FAIL_AFTER_MEETING_JSON.set(true);
                        let res = crate::ops::with_index(&lib, |tx, index| {
                            let mut m = tx.load_meeting(id)?;
                            m.set_user_title(Some(new_title.clone()));
                            m.add_tag(tag);
                            tx.save_meeting(&m)?;
                            index.upsert_meeting(tx, &m)
                        });
                        prop_assert!(res.is_err(), "failpoint must abort after meeting.json");
                        prop_assert!(!FAIL_AFTER_MEETING_JSON.get());
                        let health = crate::index::Index::health_for(&lib).unwrap();
                        prop_assert!(
                            !health.is_current() && health.meetings.contains(id),
                            "crash after meeting.json must leave meeting pending repair"
                        );
                    } else {
                        crate::ops::with_index(&lib, |tx, index| {
                            let mut m = tx.load_meeting(id)?;
                            m.set_user_title(Some(new_title.clone()));
                            m.add_tag(tag);
                            tx.save_meeting(&m)?;
                            index.upsert_meeting(tx, &m)
                        })
                        .unwrap();
                    }
                }
                lib.write(|tx| crate::index::Index::repair_pending(tx).map(|_| ()))
                    .unwrap();
                prop_assert!(crate::index::Index::health_for(&lib).unwrap().is_current());

                let repaired = {
                    let idx = crate::index::Index::open_readonly(lib.root()).unwrap();
                    (
                        idx.search_meetings(&crate::index::SearchQuery::default())
                            .unwrap(),
                        idx.meeting_tags().unwrap(),
                    )
                };
                fs::remove_dir_all(lib.root().join(crate::paths::INDEX_DIR)).unwrap();
                lib.write(|tx| crate::index::Index::rebuild(tx).map(|_| ()))
                    .unwrap();
                let rebuilt = {
                    let idx = crate::index::Index::open_readonly(lib.root()).unwrap();
                    (
                        idx.search_meetings(&crate::index::SearchQuery::default())
                            .unwrap(),
                        idx.meeting_tags().unwrap(),
                    )
                };
                prop_assert_eq!(repaired, rebuilt);
                Ok(())
            })
            .unwrap();
    }

    mod save_crash_proptests {
        use super::*;
        use proptest::prelude::*;

        #[derive(Clone, Copy, Debug)]
        enum SaveStep {
            BumpDuration { crash_after_json: bool },
            ChangeSourceId { tag: u8, crash_after_json: bool },
            CleanSave,
        }

        proptest! {
            #![proptest_config(prop_config())]

            /// Property 1, 5 & 6 under `FAIL_AFTER_MEETING_JSON`: crashes between
            /// `meeting.json` and `meeting.md` never corrupt `meeting.json`, never leave
            /// `meeting.md` vouching for stale identity, never touch outside files in the
            /// meeting folder, and a subsequent clean save always restores full consistency.
            #[test]
            fn prop_fail_after_meeting_json_preserves_consistency_and_outside_files(
                steps in prop::collection::vec(
                    prop_oneof![
                        any::<bool>().prop_map(|crash_after_json| SaveStep::BumpDuration { crash_after_json }),
                        (0u8..8, any::<bool>()).prop_map(|(tag, crash_after_json)| SaveStep::ChangeSourceId { tag, crash_after_json }),
                        Just(SaveStep::CleanSave),
                    ],
                    3..=15,
                )
            ) {
                let tmp = tempfile::tempdir().unwrap();
                let lib = Library::open(tmp.path()).unwrap();
                let mut m = sample_meeting();
                let dir = lib
                    .write(|tx| {
                        let dir = tx.create_meeting_dir(&m)?;
                        tx.save_meeting(&m)?;
                        Ok(dir)
                    })
                    .unwrap();
                let outside = dir.join("outside-note.txt");
                let outside_bytes = b"outside user notes stay intact\n";
                fs::write(&outside, outside_bytes).unwrap();

                for step in steps {
                    let prev_identity = MeetingMdIdentity::of(&m);
                    let crash = match step {
                        SaveStep::BumpDuration { crash_after_json } => {
                            m.duration_s += 15.0;
                            crash_after_json
                        }
                        SaveStep::ChangeSourceId { tag, crash_after_json } => {
                            m.source_id = Some(format!("source-{tag}"));
                            crash_after_json
                        }
                        SaveStep::CleanSave => false,
                    };
                    let new_identity = MeetingMdIdentity::of(&m);
                    if crash {
                        FAIL_AFTER_MEETING_JSON.set(true);
                        let res = lib.write(|tx| tx.save_meeting(&m));
                        FAIL_AFTER_MEETING_JSON.set(false);
                        prop_assert!(res.is_err());
                    } else {
                        lib.write(|tx| tx.save_meeting(&m)).unwrap();
                    }

                    // Property 1: outside file in meeting folder is untouched.
                    prop_assert_eq!(fs::read(&outside).unwrap(), outside_bytes);
                    // Meeting record always loads cleanly with latest saved state.
                    prop_assert_eq!(&lib.load_meeting(&m.id).unwrap(), &m);
                    // `meeting.md` never vouches for an older mismatched identity.
                    let md_id = read_meeting_md_identity(&dir.join(paths::MEETING_MD)).unwrap();
                    if crash && !prev_identity.holds_for(&new_identity) {
                        prop_assert_eq!(md_id, None);
                    } else if !crash {
                        prop_assert_eq!(md_id, Some(new_identity));
                    }
                }

                // Final clean save always restores full consistency (no stuck state).
                lib.write(|tx| tx.save_meeting(&m)).unwrap();
                prop_assert_eq!(
                    read_meeting_md_identity(&dir.join(paths::MEETING_MD)).unwrap(),
                    Some(MeetingMdIdentity::of(&m))
                );
            }
        }
    }

    #[test]
    fn r74_post_rename_sync_error_keeps_index_repair_mark_for_meeting_and_person() {
        use crate::index::Index;
        use crate::schema::Source;

        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path().join("library")).unwrap();
        let mut meeting =
            Meeting::new(lib.new_meeting_id().unwrap(), Source::Import, schema::now());
        meeting.title = Some("Sync fault meeting".into());
        let mut person = Person::new(lib.new_person_id(), "Nora Synthetic");
        lib.write(|tx| {
            tx.create_meeting_dir(&meeting)?;
            tx.save_meeting(&meeting)?;
            tx.save_person(&person)?;
            let mut idx = Index::open(tx.root())?;
            idx.upsert_meeting(tx, &meeting)?;
            idx.upsert_person(tx, &person)?;
            Ok(())
        })
        .unwrap();
        assert!(Index::health(lib.root()).unwrap().is_current());

        // Inject a directory sync failure right after meeting.json rename.
        meeting.tags.push("synced-tag".into());
        fsutil::FAIL_DIR_SYNC_FOR.set(Some(paths::MEETING_JSON));
        let err = lib.write(|tx| tx.save_meeting(&meeting)).unwrap_err();
        assert!(fsutil::FAIL_DIR_SYNC_FOR.get().is_none(), "{err}");
        assert_eq!(
            lib.load_meeting(&meeting.id).unwrap().tags,
            vec!["synced-tag".to_string()]
        );
        assert!(
            !Index::health(lib.root()).unwrap().is_current(),
            "post-rename sync failure must keep meeting index-repair mark"
        );

        // Repair the index, then inject the same post-rename failure on save_person.
        lib.write(|tx| Index::repair_pending(tx).map(|_| ()))
            .unwrap();
        assert!(Index::health(lib.root()).unwrap().is_current());

        person.name = "Nora Updated".into();
        fsutil::FAIL_DIR_SYNC_FOR.set(Some(paths::PERSON_MD));
        let err = lib.write(|tx| tx.save_person(&person)).unwrap_err();
        assert!(fsutil::FAIL_DIR_SYNC_FOR.get().is_none(), "{err}");
        assert_eq!(lib.load_person(&person.id).unwrap().name, "Nora Updated");
        assert!(
            !Index::health(lib.root()).unwrap().is_current(),
            "post-rename sync failure must keep person index-repair mark"
        );
    }

    #[test]
    fn r74_post_rename_sync_error_during_recording_removal_stays_retry_only() {
        use crate::cleanup::{self, Removal, Removed, Target};
        use crate::index::Index;
        use crate::schema::{Handling, Recording, RecordingState, Source};

        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path().join("library")).unwrap();
        let mut meeting =
            Meeting::new(lib.new_meeting_id().unwrap(), Source::Import, schema::now());
        meeting.title = Some("Sync fault removal".into());
        let dir = lib
            .write(|tx| {
                let dir = tx.create_meeting_dir(&meeting)?;
                let wav = dir.join("audio.wav");
                fs::write(&wav, b"synthetic wav").unwrap();
                meeting.recording = Some(Recording {
                    path: "audio.wav".into(),
                    bytes: 13,
                    sha256: schema::sha256_hex(b"synthetic wav"),
                    state: RecordingState::Available,
                    handling: Handling::Copy,
                    delete_after: None,
                    retention_override: None,
                    original_path: None,
                    source_sha256: None,
                    sources: Vec::new(),
                });
                tx.save_meeting(&meeting)?;
                Index::open(tx.root())?.upsert_meeting(tx, &meeting)?;
                Ok(dir)
            })
            .unwrap();
        let wav = dir.join("audio.wav");
        assert!(Index::health(lib.root()).unwrap().is_current());

        let id = meeting.id.clone();
        let removed = cleanup::fenced(lib.root(), || {
            lib.write(|tx| {
                let planned = cleanup::decide(|| {
                    let mut r =
                        Removal::new(Target::Recording(id.clone()), meeting.title.clone(), &dir);
                    r.prepare_meeting_index(id.clone());
                    r.file_in(tx.root(), &wav);
                    r.order_by(|_| 1);
                    Ok(r)
                })?;
                fsutil::FAIL_DIR_SYNC_FOR.set(Some(paths::MEETING_JSON));
                cleanup::remove(tx, planned, |tx| {
                    let mut updated = tx.library().load_meeting(&id)?;
                    updated.recording.as_mut().unwrap().state = RecordingState::Deleted;
                    tx.save_meeting(&updated)?;
                    Index::open(tx.root())?.upsert_meeting(tx, &updated)
                })
            })
        })
        .unwrap();

        assert!(fsutil::FAIL_DIR_SYNC_FOR.get().is_none());
        assert!(
            wav.is_file(),
            "WAV must still exist after record-step error"
        );
        assert_eq!(
            lib.load_meeting(&id).unwrap().recording.unwrap().state,
            RecordingState::Deleted,
            "rename already published Deleted to meeting.json"
        );
        assert!(
            !Index::health(lib.root()).unwrap().is_current(),
            "post-rename sync failure must keep the index repair mark"
        );
        let Removed::Pending { entry, files } = removed else {
            panic!("expected pending removal, got {removed:?}");
        };
        assert_eq!(files, 0);
        assert!(
            !entry.untouched,
            "post-rename write must not roll back untouched"
        );
        assert!(
            !entry.can_dismiss(),
            "partial deletion with Deleted record must be retry-only, not dismissible"
        );
    }

    #[test]
    fn r75_failed_store_pending_unmarks_newly_added_index_mark() {
        use crate::cleanup::{self, Removal, Target};
        use crate::index::Index;
        use crate::schema::Source;

        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path().join("library")).unwrap();
        let mut meeting =
            Meeting::new(lib.new_meeting_id().unwrap(), Source::Import, schema::now());
        meeting.title = Some("Pending write failure".into());
        let dir = lib
            .write(|tx| {
                let dir = tx.create_meeting_dir(&meeting)?;
                fs::write(dir.join("audio.wav"), b"synthetic wav").unwrap();
                tx.save_meeting(&meeting)?;
                Index::open(tx.root())?.upsert_meeting(tx, &meeting)?;
                Ok(dir)
            })
            .unwrap();
        let wav = dir.join("audio.wav");
        assert!(Index::health(lib.root()).unwrap().is_current());

        let id = meeting.id.clone();
        let err = cleanup::fenced(lib.root(), || {
            lib.write(|tx| {
                let planned = cleanup::decide(|| {
                    let mut r =
                        Removal::new(Target::Recording(id.clone()), meeting.title.clone(), &dir);
                    r.prepare_meeting_index(id.clone());
                    r.file_in(tx.root(), &wav);
                    r.order_by(|_| 1);
                    Ok(r)
                })?;
                fsutil::FAIL_DIR_SYNC_FOR.set(Some(cleanup::PENDING_FILE));
                cleanup::remove(tx, planned, |_| Ok(()))
            })
        })
        .unwrap_err();
        assert_eq!(err.code(), cleanup::RECOVERY_UNWRITABLE, "{err}");
        assert!(wav.is_file());
        assert!(Index::health(lib.root()).unwrap().is_current());
    }

    #[test]
    fn word_stripped_meeting_cannot_be_saved_and_validates_words() {
        use crate::schema::{Segment, Source, Word};

        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path().join("library")).unwrap();
        let mut meeting =
            Meeting::new(lib.new_meeting_id().unwrap(), Source::Import, schema::now());
        meeting.segments.push(Segment {
            id: 1,
            track: "mic".into(),
            speaker: None,
            start: 0.0,
            end: 1.0,
            text: "hello \"world\"".into(),
            original_text: None,
            words: vec![
                Word {
                    text: "hello".into(),
                    start: 0.0,
                    end: 0.4,
                },
                Word {
                    text: "\"world\"".into(),
                    start: 0.5,
                    end: 1.0,
                },
            ],
            speech_overlap: Vec::new(),
        });
        let dir = lib
            .write(|tx| {
                let dir = tx.create_meeting_dir(&meeting)?;
                tx.save_meeting(&meeting)?;
                Ok(dir)
            })
            .unwrap();

        let stripped = lib.load_meeting_without_words(&meeting.id).unwrap();
        assert!(stripped.segments[0].words.is_empty());
        let err = lib.write(|tx| tx.save_meeting(&stripped)).unwrap_err();
        assert_eq!(err.code(), "internal");

        // Malformed `words` must still be rejected by word-skipping loads.
        let json_path = dir.join(paths::MEETING_JSON);
        let original = fs::read_to_string(&json_path).unwrap();
        let mut value: serde_json::Value = serde_json::from_str(&original).unwrap();
        value["segments"][0]["words"] = serde_json::json!(42);
        fs::write(&json_path, serde_json::to_vec(&value).unwrap()).unwrap();
        assert!(lib.load_meeting_without_words_at(&dir).is_err());

        value["segments"][0]["words"] = serde_json::json!([{}]);
        fs::write(&json_path, serde_json::to_vec(&value).unwrap()).unwrap();
        assert!(lib.load_meeting_without_words_at(&dir).is_err());
    }

    #[test]
    fn voiceprint_summary_matches_canonical_schema_and_validation() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path().join("library")).unwrap();
        let pid = lib.new_person_id();
        let person = Person::new(pid.clone(), "Legacy Voice");
        lib.write(|tx| tx.save_person(&person)).unwrap();
        let vp_path = lib.person_dir(&pid).join(paths::VOICEPRINTS_JSON);

        // Legacy v1 file without `schema_version` must be accepted just like `load_voiceprints`.
        let legacy = serde_json::json!({
            "person_id": pid.as_str(),
            "embeddings": [{
                "id": "vp-1",
                "model": "test-model",
                "dim": 4,
                "vector_b64": "AAAAAAAAAAAAAAAAAAAAAA==",
                "source": {
                    "kind": "enrollment",
                    "start": 0.0,
                    "end": 1.5
                },
                "strength": "confirmed",
                "created_at": "2026-01-01T00:00:00+00:00"
            }]
        });
        fs::write(&vp_path, serde_json::to_vec(&legacy).unwrap()).unwrap();
        let loaded = lib.load_voiceprints(&pid).unwrap();
        assert_eq!(loaded.embeddings.len(), 1);
        assert_eq!(
            lib.voiceprint_summary(&pid).unwrap(),
            (pid.clone(), 1, true)
        );
        assert_eq!(lib.voiceprint_count(&pid).unwrap(), 1);

        // Malformed embedding entry (missing required fields / wrong types) must fail.
        let malformed = serde_json::json!({
            "schema_version": 1,
            "person_id": pid.as_str(),
            "embeddings": [{ "source": { "kind": "enrollment" } }]
        });
        fs::write(&vp_path, serde_json::to_vec(&malformed).unwrap()).unwrap();
        assert!(lib.load_voiceprints(&pid).is_err());
        assert!(lib.voiceprint_summary(&pid).is_err());
        assert!(lib.voiceprint_count(&pid).is_err());

        // Non-string vector_b64 must fail without allocating.
        let bad_vec = serde_json::json!({
            "schema_version": 1,
            "person_id": pid.as_str(),
            "embeddings": [{
                "id": "vp-1",
                "model": "test-model",
                "dim": 4,
                "vector_b64": 12345,
                "source": { "kind": "enrollment", "start": 0.0, "end": 1.5 },
                "strength": "confirmed",
                "created_at": "2026-01-01T00:00:00+00:00"
            }]
        });
        fs::write(&vp_path, serde_json::to_vec(&bad_vec).unwrap()).unwrap();
        assert!(lib.voiceprint_summary(&pid).is_err());

        // Future schema_version must return Schema error.
        let future = serde_json::json!({
            "schema_version": schema::VOICEPRINTS_SCHEMA_VERSION + 1,
            "person_id": pid.as_str(),
            "embeddings": []
        });
        fs::write(&vp_path, serde_json::to_vec(&future).unwrap()).unwrap();
        assert_eq!(lib.voiceprint_summary(&pid).unwrap_err().code(), "schema");
        assert_eq!(lib.voiceprint_count(&pid).unwrap_err().code(), "schema");
    }

    #[test]
    fn save_people_batch_balances_hues_and_rolls_back_only_unwritten_marks() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path().join("library")).unwrap();
        let id0 = PersonId::parse("p-000001").unwrap();
        let id1 = PersonId::parse("p-000002").unwrap();
        let id2 = PersonId::parse("p-000003").unwrap();

        // Save p0 first so it has a stored hue (1) and a pre-existing pending mark.
        let mut p0 = Person::new(id0.clone(), "Zero Existing");
        p0.hue = Some(1);
        lib.write(|tx| tx.save_person_with_notes(&p0, "keep zero notes"))
            .unwrap();

        // Inject a post-rename dir sync failure on the first `person.md` written
        // by the batch (p1): p1 is published on disk before the error, while p2
        // is never written and p0 was already pending.
        let p1 = Person::new(id1.clone(), "One Published");
        let p2 = Person::new(id2.clone(), "Two Unwritten");
        fsutil::fail_next_dir_sync_for(Some(paths::PERSON_MD));
        let err = lib
            .write(|tx| tx.save_people_batch_returning(&[(&p1, "notes one"), (&p2, "notes two")]))
            .unwrap_err();
        assert_eq!(err.code(), "io");

        // p1 was published and received the next least-used hue (2); p2 was never written.
        let (loaded1, notes1) = lib.load_person_with_notes(&id1).unwrap();
        assert_eq!(loaded1.hue, Some(2));
        assert_eq!(notes1, "notes one");
        assert!(lib.load_person(&id2).is_err());

        // Pending repair must retain pre-existing p0 and published p1, and roll back unwritten p2.
        let pending_path = lib
            .root()
            .join(paths::INDEX_DIR)
            .join(crate::index::PENDING_REPAIR);
        let pending: serde_json::Value = fsutil::read_json(&pending_path).unwrap();
        let pending_people: Vec<&str> = pending["people"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert!(pending_people.contains(&id0.as_str()));
        assert!(pending_people.contains(&id1.as_str()));
        assert!(!pending_people.contains(&id2.as_str()));

        // A clean retry saves p0 (preserving its hue & notes) and p2 (getting hue 3).
        lib.write(|tx| {
            tx.save_people_batch_returning(&[(&p0, "keep zero notes"), (&p2, "notes two")])
        })
        .unwrap();
        let (loaded0, notes0) = lib.load_person_with_notes(&id0).unwrap();
        let (loaded2, notes2) = lib.load_person_with_notes(&id2).unwrap();
        assert_eq!(loaded0.hue, Some(1));
        assert_eq!(notes0, "keep zero notes");
        assert_eq!(loaded2.hue, Some(3));
        assert_eq!(notes2, "notes two");
    }

    #[test]
    fn people_lookup_for_meeting_skips_malformed_and_non_regular_person_files() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path().join("library")).unwrap();
        let good = ana();
        let bad_id = PersonId::parse("p-b2b2b2").unwrap();
        let dir_id = PersonId::parse("p-c3c3c3").unwrap();
        let mut meeting = sample_meeting();
        meeting.speakers[0].person_id = Some(good.id.clone());
        meeting.speakers[1].person_id = Some(bad_id.clone());
        meeting.participants.push(schema::Participant {
            name: None,
            email: None,
            is_self: false,
            person_id: Some(dir_id.clone()),
            evidence: Vec::new(),
        });
        lib.write(|tx| {
            tx.save_person(&good)?;
            tx.create_meeting_dir(&meeting)?;
            tx.save_meeting(&meeting)
        })
        .unwrap();

        // Malformed frontmatter for `bad_id`, directory in place of `person.md`
        // for `dir_id`: neither may fail a readable transcript lookup.
        let bad_dir = lib.person_dir(&bad_id);
        fs::create_dir_all(&bad_dir).unwrap();
        fs::write(bad_dir.join(paths::PERSON_MD), b"---\nnot valid: [yaml").unwrap();
        fs::create_dir_all(lib.person_dir(&dir_id).join(paths::PERSON_MD)).unwrap();

        let targeted = lib.people_lookup_for_meeting(&meeting).unwrap();
        let full = lib.people_lookup().unwrap();
        assert_eq!(targeted.display_name(&good.id), full.display_name(&good.id));
        assert_eq!(targeted.display_name(&good.id), Some("Ana Example"));
        assert_eq!(targeted.display_name(&bad_id), None);
        assert_eq!(targeted.display_name(&dir_id), None);
    }

    #[test]
    fn people_lookup_for_meeting_includes_enrichment_and_template_line_people() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path().join("library")).unwrap();
        let p_enr = Person::new(PersonId::parse("p-e1e1e1").unwrap(), "Enrich Example");
        let p_tpl = Person::new(PersonId::parse("p-f2f2f2").unwrap(), "Template Example");
        let p_conflict = Person::new(PersonId::parse("p-c3c3c3").unwrap(), "Conflict Example");
        let p_promo = Person::new(PersonId::parse("p-d4d4d4").unwrap(), "Promo Example");
        let p_rejected = Person::new(PersonId::parse("p-b5b5b5").unwrap(), "Rejected Example");
        let p_unused = Person::new(PersonId::parse("p-999999").unwrap(), "Unused Example");
        let mut meeting = sample_meeting();
        meeting.speakers[0].live_promotion = Some(crate::live_identity::LivePromotion {
            person_id: p_promo.id.clone(),
            decision_ids: vec![1],
            line_count: 2,
            required_lines: 2,
            at: schema::now(),
        });
        meeting.speakers[0].identity_conflict = Some(crate::ops::IdentityConflict {
            candidate: Some(p_conflict.id.clone()),
            lines: Vec::new(),
            rejected: false,
            unlinked_caption: None,
        });
        meeting.speakers[0]
            .rejected_person_ids
            .push(p_rejected.id.clone());
        let enr = schema::Enrichment {
            provider: "local".into(),
            model: Some("test".into()),
            requested_model: None,
            model_reported: false,
            created_at: schema::now(),
            stale: false,
            revision: String::new(),
            attribution_revision: String::new(),
            line_people: BTreeMap::from([("P1".into(), p_enr.id.clone())]),
            summary: "Summary".into(),
            topics: Vec::new(),
            keywords: Vec::new(),
            tags: Vec::new(),
            decisions: Vec::new(),
            actions: Vec::new(),
            instructions: None,
            template_id: None,
            template_name: None,
        };
        meeting.enrichment = Some(enr);
        let mut tpl = schema::TemplateResult {
            template_id: "summary".into(),
            template_name: "Summary".into(),
            instructions_sha256: "abc".into(),
            provider: "local".into(),
            model: Some("test".into()),
            requested_model: None,
            model_reported: false,
            created_at: schema::now(),
            markdown: "Notes by {{P2}}".into(),
            line_people: BTreeMap::from([("P2".into(), p_tpl.id.clone())]),
            stale: false,
            revision: String::new(),
            attribution_revision: String::new(),
        };
        meeting.template_results.push(tpl.clone());
        tpl.template_id = "prev".into();
        meeting.previous_template_results.insert("prev".into(), tpl);
        lib.write(|tx| {
            let saved = tx.save_people_batch_returning(&[
                (&p_enr, ""),
                (&p_tpl, ""),
                (&p_conflict, ""),
                (&p_promo, ""),
                (&p_rejected, ""),
                (&p_unused, ""),
            ])?;
            assert_eq!(saved.len(), 6);
            assert!(saved.iter().all(|p| p.hue.is_some()));
            tx.create_meeting_dir(&meeting)?;
            tx.save_meeting(&meeting)
        })
        .unwrap();

        let lookup = lib.people_lookup_for_meeting(&meeting).unwrap();
        assert_eq!(lookup.display_name(&p_enr.id), Some("Enrich Example"));
        assert_eq!(lookup.display_name(&p_tpl.id), Some("Template Example"));
        assert_eq!(
            lookup.display_name(&p_conflict.id),
            Some("Conflict Example")
        );
        assert_eq!(lookup.display_name(&p_promo.id), Some("Promo Example"));
        assert_eq!(
            lookup.display_name(&p_rejected.id),
            Some("Rejected Example")
        );
        assert_eq!(
            lookup.display_name(&p_unused.id),
            None,
            "unreferenced people must not be loaded"
        );

        // Literal {{p-...}} placeholders inside enrichment/template prose (even
        // when absent from line_people/speakers/participants) must also be loaded.
        let p_inline_enr = Person::new(lib.new_person_id(), "Inline Enrich Example");
        let p_inline_tpl = Person::new(lib.new_person_id(), "Inline Template Example");
        lib.write(|tx| {
            tx.save_people_batch_returning(&[(&p_inline_enr, ""), (&p_inline_tpl, "")])?;
            Ok(())
        })
        .unwrap();
        meeting.enrichment.as_mut().unwrap().summary =
            format!("Follow up with {{{{{{{}}}}}}}", p_inline_enr.id);
        meeting.template_results[0].markdown =
            format!("Owner: {{{{unmatched {{{{{}}}}}}}", p_inline_tpl.id);
        let lookup2 = lib.people_lookup_for_meeting(&meeting).unwrap();
        assert_eq!(
            lookup2.display_name(&p_inline_enr.id),
            Some("Inline Enrich Example")
        );
        assert_eq!(
            lookup2.display_name(&p_inline_tpl.id),
            Some("Inline Template Example")
        );
    }
}
