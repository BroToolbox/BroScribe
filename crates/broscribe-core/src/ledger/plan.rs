//! Planning a removal from ledgers: the only way a removal finds what to
//! take.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::{Check, Entry, Kind, Ledger, Mark, Owner, Store, check};
use crate::cleanup::{self, Doubt, Left, Removal};
use crate::error::Error;
use crate::library::Library;
use crate::process::ProcessProbe;
use crate::queue::{JobChild, JobId, JobState, OnlyCopy, Queue, inspect_job_child};

/// The stores a removal in this profile plans from: the library's and, when
/// known, this profile's cache and journal stores for that library.
#[derive(Clone, Debug)]
pub struct Stores {
    pub library: Store,
    pub cache: Option<Store>,
    pub journal: Option<Store>,
    migration_error: Option<Arc<Error>>,
}

impl Stores {
    pub fn of(root: &Path, cache_dir: Option<&Path>, journal_root: Option<&Path>) -> Self {
        Self {
            library: Store::library(root),
            cache: cache_dir.map(|dir| Store::cache(dir, root)),
            journal: journal_root.map(|dir| Store::journal(dir, root)),
            migration_error: None,
        }
    }

    pub(crate) fn migrate_profile(mut self, lib: &Library) -> Self {
        if self.journal.is_some()
            && let Err(error) = super::migrate_profile(lib, &self)
        {
            self.migration_error = Some(Arc::new(error));
        }
        self
    }

    /// Derived copies first (caches, journals), the library's own files
    /// last: a removal that stops part way keeps the meeting whole longest.
    pub fn all(&self) -> impl Iterator<Item = &Store> {
        self.cache
            .iter()
            .chain(self.journal.as_ref())
            .chain(std::iter::once(&self.library))
    }
}

/// Recording paths in canonical records and the folders we could not read.
/// Used by queue pruning, move rollback and manifest cleanup.
#[derive(Default)]
pub struct RecordingReferences {
    paths: BTreeSet<PathBuf>,
    unreadable: BTreeSet<PathBuf>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReferenceProtection {
    Shared,
    RestoreMeeting,
}

impl ReferenceProtection {
    pub fn message(self) -> &'static str {
        match self {
            Self::Shared => "A meeting still uses a file there.",
            Self::RestoreMeeting => {
                "Restore access to the unreadable meeting records or recover them from a backup, then try again."
            }
        }
    }
}

type RecordingRefEntries = std::collections::HashMap<PathBuf, (cleanup::FileVersion, Vec<PathBuf>)>;

#[cfg(not(test))]
const RECORDING_REF_CACHE_LIBRARIES: usize = 8;
#[cfg(test)]
const RECORDING_REF_CACHE_LIBRARIES: usize = 64;

static RECORDING_REF_CACHE: std::sync::LazyLock<
    std::sync::Mutex<std::collections::VecDeque<(PathBuf, RecordingRefEntries)>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::VecDeque::new()));

fn meeting_json_version_if_regular(dir: &Path) -> Option<cleanup::FileVersion> {
    let path = dir.join(crate::paths::MEETING_JSON);
    if !matches!(cleanup::regular_file(&path), Ok(true)) {
        return None;
    }
    let file = std::fs::File::open(&path).ok()?;
    cleanup::FileVersion::from_file(&file).ok()
}

impl RecordingReferences {
    /// Read under the library write lock when using the scan to remove files.
    pub fn read(root: &Path) -> Self {
        tracing::trace!(name: "recording_reference_scan", "building the recording reference index");
        let mut references = Self::default();
        let lib = match Library::open_existing(root) {
            Ok(lib) => lib,
            Err(Error::NotFound(_)) => return references,
            Err(_) => {
                references.unreadable.insert(root.to_owned());
                return references;
            }
        };
        let mut skipped = Vec::new();
        let folders = match lib.scan_meeting_folders(&mut skipped) {
            Ok(folders) => folders,
            Err(error) => {
                skipped.push(error);
                Vec::new()
            }
        };
        references
            .unreadable
            .extend(skipped.into_iter().map(|error| match error {
                Error::Io { context, .. } => PathBuf::from(context),
                _ => root.to_owned(),
            }));
        let root_key = cleanup::path_identity(root);
        let cached = {
            let cache = RECORDING_REF_CACHE
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            cache
                .iter()
                .find(|(k, _)| k == &root_key)
                .map(|(_, entries)| entries.clone())
                .unwrap_or_default()
        };
        let mut next_entries = RecordingRefEntries::with_capacity(folders.len());
        for dir in folders {
            let ver = meeting_json_version_if_regular(&dir);
            let recording_paths = if let Some(ver) = ver
                && let Some((cached_ver, rel_paths)) = cached.get(&dir)
                && *cached_ver == ver
            {
                next_entries.insert(dir.clone(), (ver, rel_paths.clone()));
                rel_paths.clone()
            } else {
                let meeting = match lib.load_meeting_candidate_without_segments(&dir) {
                    Ok(Some(meeting)) => meeting,
                    Ok(None)
                        if !cleanup::present_or_unknown(&dir.join(crate::paths::MEETING_JSON)) =>
                    {
                        continue;
                    }
                    _ => {
                        references.unreadable.insert(dir);
                        continue;
                    }
                };
                let rel_paths: Vec<PathBuf> = meeting
                    .recording
                    .map(|recording| {
                        std::iter::once(recording.path)
                            .chain(recording.sources.into_iter().map(|source| source.path))
                            .filter(|path| !path.as_os_str().is_empty())
                            .collect()
                    })
                    .unwrap_or_default();
                if let Some(ver) = ver
                    && meeting_json_version_if_regular(&dir) == Some(ver)
                {
                    next_entries.insert(dir.clone(), (ver, rel_paths.clone()));
                }
                rel_paths
            };
            for rel in recording_paths {
                let path = dir.join(&rel);
                let identity = cleanup::path_identity(&path);
                // Removing a directory can also break a reference through
                // a symlink inside it, even if its final target is elsewhere.
                let named = path
                    .parent()
                    .zip(path.file_name())
                    .map(|(parent, leaf)| cleanup::path_identity(parent).join(leaf));
                references.paths.extend([identity, path]);
                references.paths.extend(named);
            }
        }
        {
            let mut cache = RECORDING_REF_CACHE
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            cache.retain(|(k, _)| k != &root_key);
            if cache.len() >= RECORDING_REF_CACHE_LIBRARIES {
                cache.pop_back();
            }
            cache.push_front((root_key, next_entries));
        }
        references
    }

    /// Classifies a file or a whole job tree before unlinking it. With an
    /// unreadable record, the absence of a known reference proves nothing.
    pub fn protection(&self, path: &Path, recursive: bool) -> Option<ReferenceProtection> {
        if self.is_shared(path, recursive) {
            Some(ReferenceProtection::Shared)
        } else if !self.unreadable.is_empty() {
            Some(ReferenceProtection::RestoreMeeting)
        } else {
            None
        }
    }

    fn is_shared(&self, path: &Path, recursive: bool) -> bool {
        let identity = cleanup::path_identity(path);
        for base in std::iter::once(path).chain((identity != path).then_some(identity.as_path())) {
            if let Some(recording) = self.paths.range(base.to_owned()..).next()
                && let Ok(relative) = recording.strip_prefix(base)
                && (recursive || relative.as_os_str().is_empty())
            {
                return true;
            }
        }
        false
    }
}

/// What a removal takes of an owner.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope<'a> {
    /// Everything its ledgers list (a meeting deletion, a discard).
    Everything,
    /// A discard resuming a journal bound to its previously approved file marks.
    DiscardRemainder(&'a Path),
    /// Its recording and what was derived from it: the recording, playback
    /// caches, capture journals and staged copies in its job folders.
    Recording,
}

impl Scope<'_> {
    fn takes(self, kind: Kind) -> bool {
        self != Self::Recording || kind.is_recording() || kind == Kind::Job
    }
}

/// Why a capture journal of the owner must stay, if it must.
pub type JournalHold<'a> = &'a dyn Fn(&Path, &str) -> Option<Doubt>;

/// What the plan of one owner took, for its report and its order.
#[derive(Debug, Default)]
pub struct Taken {
    pub jobs: usize,
    pub caches: usize,
    /// The owner's ledger files, in every store that has one.
    pub ledgers: Vec<PathBuf>,
    /// Folders planned for removal once empty, deepest first.
    pub folders: Vec<PathBuf>,
}

impl Taken {
    /// Orders `removal`: data first, then (after its record change)
    /// `meeting.json`, the emptied folders and the ledgers last, so an
    /// interrupted removal can still be planned again.
    pub fn order(&self, removal: &mut Removal) {
        removal.order_by(|path| {
            if self.ledgers.iter().any(|l| l == path) {
                3
            } else if self.folders.iter().any(|f| f == path) {
                2
            } else if path.ends_with(crate::paths::MEETING_JSON) {
                1
            } else {
                0
            }
        });
    }
}

/// Adds what `owner`'s own ledgers list (in `scope`) to `removal`: only
/// non-legacy files created by this version inside the target's own folder,
/// readable-named playback copies, job folders and capture journals whose mark
/// still matches, checked for live holders and reservations in the shared
/// playback store. `fallback` completes a missing or partial library ledger
/// (an owner from before ledgers, see [`super::migrate`]).
#[allow(clippy::too_many_arguments)]
pub fn plan_owner(
    stores: &Stores,
    owner: &Owner,
    scope: Scope<'_>,
    probe: &dyn ProcessProbe,
    journal: JournalHold<'_>,
    fallback: Option<Ledger>,
    meeting: Option<(&Path, &crate::schema::Meeting)>,
    removal: &mut Removal,
) -> Taken {
    let mut taken = Taken::default();
    let mut folders = Vec::new();
    let mut journals = BTreeSet::new();
    let mut fallback = fallback;
    let primary = meeting.and_then(|(dir, meeting)| {
        let path = crate::lifecycle::owned_recording_file(dir, meeting)?;
        Some((path, meeting.recording.as_ref()?))
    });
    removal.set_library_root(stores.library.base());
    if let (Some(error), Some(store)) = (&stores.migration_error, &stores.journal) {
        removal.failed(error, store.base());
    }
    let previous = match cleanup::pending_entries(stores.library.base()) {
        Ok(entries) => entries,
        Err(error) => {
            removal.failed(&error, stores.library.base());
            return taken;
        }
    };
    for store in stores.all() {
        let peer_playback = std::cell::LazyCell::new(|| store.peer_playback_paths());
        let file = store.file(owner);
        for item in previous
            .iter()
            .flat_map(|entry| entry.items.iter().filter(|item| item.path == file))
        {
            if super::migrate::needs_original_ledger(store, &file, item) {
                removal.doubt(&item.path, Doubt::RestoreLedger);
            }
        }
        // The obligation outlives a dismissed request (super::repair_file).
        if store.awaiting_repair(&file) {
            removal.doubt(&file, Doubt::RestoreLedger);
        }
        let ledger = match store.read(owner) {
            Ok(Some(ledger)) => {
                taken.ledgers.push(file.clone());
                if *store == stores.library {
                    fallback.take().unwrap_or(ledger)
                } else {
                    ledger
                }
            }
            Ok(None) if *store == stores.library => match fallback.take() {
                Some(ledger) => ledger,
                None => continue,
            },
            Ok(None) => continue,
            Err(_) => {
                removal.doubt(&file, Doubt::RestoreLedger);
                continue;
            }
        };
        if *store == stores.library
            && let Some(local) = &stores.journal
            && matches!(owner, Owner::Meeting(_))
        {
            journals.extend(ledger.sessions.iter().filter_map(|session| {
                // inspected: an invalid session ID cannot name a local journal
                crate::lifecycle::session_dir(local.base(), session).ok()
            }));
            journals.extend(ledger.entries.iter().filter_map(|entry| match &entry.mark {
                Mark::Job {
                    journal: Some(path),
                    ..
                } if cleanup::journal_in_profile(path, local.base()) => Some(path.clone()),
                _ => None,
            }));
        }
        let mut mirrors = Vec::new();
        if let Owner::Meeting(id) = owner {
            for session in &ledger.sessions {
                let session = Owner::Session(session.clone());
                let pointer = store.file(&session);
                if store.awaiting_repair(&pointer) {
                    removal.doubt(&pointer, Doubt::RestoreLedger);
                }
                match store.read(&session) {
                    // Adoption wrote this meeting's ledger. If interrupted
                    // before clearing the session, its exact copies are
                    // part of the transfer, even without the pointer yet.
                    Ok(Some(source))
                        if source.meeting.as_ref().is_none_or(|target| target == id)
                            && source.entries.iter().all(|e| ledger.entries.contains(e)) =>
                    {
                        mirrors.push(pointer);
                    }
                    Ok(_) => {}
                    Err(error) => unreadable_ledger(removal, &pointer, &error),
                }
            }
        }
        if scope != Scope::Recording {
            taken.ledgers.extend(mirrors.iter().cloned());
        }
        let quarantine = store
            .base()
            .join(crate::paths::QUEUE_DIR)
            .join(Queue::QUARANTINE_DIR);
        // Derived copies first (job folders, sidecars), the records and the
        // recording itself last.
        let mut entries: Vec<&Entry> = ledger
            .entries
            .iter()
            .filter(|e| scope.takes(e.kind))
            .collect();
        entries.sort_by_key(|e| match e.kind {
            Kind::PlaybackCache | Kind::Journal | Kind::Job => 0,
            Kind::Sidecar => 1,
            Kind::Record => 2,
            Kind::Recording => 3,
            Kind::Folder => 4,
        });
        for entry in entries {
            let path = store.resolve(entry);
            if entry.kind == Kind::Job && path.parent() == Some(&quarantine) {
                if cleanup::present_or_unknown(&path) {
                    removal.leave(&path, Left::Changed);
                }
                continue;
            }
            // Only readable-named playback copies (`<start>-<8 hex>[-n].wav`)
            // may be removed. Legacy 64-hex WAVs stay in place and are reported.
            if entry.kind == Kind::PlaybackCache
                && !entry
                    .path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(crate::ops::is_readable_playback_cache_name)
            {
                if cleanup::present_or_unknown(&path) {
                    removal.leave(&path, Left::LegacyPlayback);
                }
                continue;
            }
            let entry_legacy = super::is_legacy_entry(&ledger, entry);
            if entry_legacy && entry.kind != Kind::Job {
                if cleanup::present_or_unknown(&path) {
                    let reason = if entry.kind == Kind::Journal
                        && matches!(
                            removal.target(),
                            cleanup::Target::Meeting(_) | cleanup::Target::Recording(_)
                        ) {
                        Left::LegacyJournal
                    } else {
                        Left::LegacyAudio
                    };
                    removal.leave(&path, reason);
                }
                continue;
            }
            match check(store, entry) {
                Check::Missing => continue,
                Check::Changed
                    if entry.kind == Kind::Journal
                        && matches!(scope, Scope::DiscardRemainder(journal) if journal == path)
                        && matches!(
                            cleanup::present(&path.join(crate::lifecycle::SESSION_MANIFEST)),
                            Ok(false)
                        ) => {}
                Check::Changed => {
                    removal.leave(&path, Left::Changed);
                    continue;
                }
                Check::Unreadable(_) => {
                    removal.doubt(&path, Doubt::Unreadable);
                    continue;
                }
                Check::Matches => {}
            }
            let mut recording_identity = None;
            if entry.kind == Kind::Recording {
                let capture_recording = match meeting {
                    Some((_, meeting)) => {
                        cleanup::recording_session(meeting).is_some()
                            || meeting.source == crate::schema::Source::Recording
                            || !ledger.sessions.is_empty()
                    }
                    None => true,
                };
                if capture_recording && !entry.mark.is_full_content() {
                    removal.leave(&path, Left::Changed);
                    continue;
                }
                if let Some(expected_str) = entry.file_id.as_deref() {
                    let Some(expected_id) = cleanup::FileIdentity::from_journal(expected_str)
                    else {
                        removal.leave(&path, Left::Changed);
                        continue;
                    };
                    let verified = cleanup::StoreRoot::open(store.base()).and_then(|root| {
                        root.map_or(Ok(false), |root| {
                            root.verify_or_remove_file(&path, &entry.mark, Some(expected_id), false)
                        })
                    });
                    match verified {
                        Ok(true) => recording_identity = Some(expected_id),
                        Ok(false) => {
                            removal.leave(&path, Left::Changed);
                            continue;
                        }
                        Err(error) => {
                            removal.failed(&error, &path);
                            continue;
                        }
                    }
                } else if capture_recording {
                    removal.leave(&path, Left::Changed);
                    continue;
                }
                if let Some((primary, recording)) = &primary
                    && *primary == path
                {
                    match cleanup::StoreRoot::open(store.base()).and_then(|root| {
                        root.map_or(Ok(false), |root| root.recording_matches(&path, recording))
                    }) {
                        Ok(true) => {}
                        Ok(false) => {
                            removal.leave(&path, Left::Changed);
                            continue;
                        }
                        Err(error) => {
                            removal.failed(&error, &path);
                            continue;
                        }
                    }
                } else if meeting.is_none()
                    && matches!(removal.target(), cleanup::Target::Meeting(_))
                {
                    // The ledger identifies the file, but the canonical digest is gone.
                    removal.leave(&path, Left::Unreadable);
                    continue;
                }
            }
            if entry.kind == Kind::PlaybackCache && peer_playback.contains(&path) {
                removal.leave(&path, Left::Shared);
                continue;
            }
            // A recording session's ID is shared by copies of a profile:
            // only a record job reading this profile's journal is its.
            if let (
                Owner::Session(_),
                Mark::Job {
                    journal: Some(read),
                    ..
                },
                Some(own),
            ) = (owner, &entry.mark, &stores.journal)
                && !cleanup::journal_in_profile(read, own.base())
            {
                removal.leave(&path, Left::OtherProfile);
                taken.ledgers.retain(|ledger| ledger != &file);
                continue;
            }
            // Job and journal planning still checks their active holders.
            plan_entry(
                store,
                entry,
                entry_legacy,
                &path,
                recording_identity,
                scope,
                probe,
                journal,
                removal,
                &mut taken,
            );
            if entry.kind == Kind::Folder {
                folders.push(path);
            }
        }
        if scope != Scope::Recording {
            for path in taken
                .ledgers
                .iter()
                .filter(|path| path.parent() == Some(&store.dir))
            {
                if path == &file {
                    removal.ledger_file_in(store.base(), path, &ledger);
                } else {
                    removal.file_in(store.base(), path);
                }
                // A met repair obligation goes with its ledger.
                let marker = super::repair_file(path);
                if cleanup::present_or_unknown(&marker) {
                    removal.file_in(store.base(), &marker);
                }
            }
        }
    }
    // A surviving capture named by the library ledger is still relevant
    // when the profile ledger could not be built, or could not list it.
    for path in journals {
        let failed = stores.migration_error.is_some();
        if (failed || !removal.lists(&path))
            && !removal.left().iter().any(|(left, _)| *left == path)
            && cleanup::present_or_unknown(&path)
        {
            if failed {
                removal.doubt(path, Doubt::Unreadable);
            } else {
                removal.leave(path, Left::Unlisted);
            }
        }
    }
    finish_folders(stores.library.base(), folders, removal, &mut taken);
    taken
}

fn unreadable_ledger(removal: &mut Removal, file: &Path, error: &Error) {
    if matches!(error, Error::Io { .. }) {
        removal.failed(error, file);
    } else {
        removal.doubt(file, Doubt::RestoreLedger);
    }
}

#[allow(clippy::too_many_arguments)]
fn plan_entry(
    store: &Store,
    entry: &Entry,
    entry_legacy: bool,
    path: &Path,
    recording_identity: Option<cleanup::FileIdentity>,
    scope: Scope<'_>,
    probe: &dyn ProcessProbe,
    journal: JournalHold<'_>,
    removal: &mut Removal,
    taken: &mut Taken,
) {
    match entry.kind {
        // Removed once empty (finish_folders).
        Kind::Folder => {}
        Kind::Record if entry.mark.is_file() => {
            removal.marked_file_in(store.base(), path, &entry.mark);
        }
        Kind::Record
            if path.parent().and_then(Path::file_name)
                == Some(std::ffi::OsStr::new(crate::paths::MEETING_TEMPLATES_DIR)) =>
        {
            if crate::cleanup::present_or_unknown(path) {
                removal.leave(path, Left::Unlisted);
            }
        }
        Kind::Record => removal.file_in(store.base(), path),
        Kind::Sidecar => {
            removal.marked_file_in(store.base(), path, &entry.mark);
        }
        Kind::Recording => {
            removal.marked_file_with_identity_in(
                store.base(),
                path,
                &entry.mark,
                recording_identity,
            );
        }
        Kind::PlaybackCache => {
            if removal.marked_file_in(store.base(), path, &entry.mark) {
                taken.caches += 1;
            }
        }
        Kind::Journal => {
            let Mark::Capture { session, .. } = &entry.mark else {
                return;
            };
            match journal(path, session) {
                Some(doubt) => removal.doubt(path, doubt),
                None if matches!(scope, Scope::DiscardRemainder(journal) if journal == path) => {
                    removal.resumed_capture_in(store.base(), path);
                }
                None => {
                    removal.capture_in(store.base(), path);
                    removal.fence_capture(path, Some(entry.mark.clone()), None);
                }
            }
        }
        Kind::Job => {
            let mut folders = vec![path.to_owned()];
            if plan_job(
                store.base(),
                path,
                entry_legacy,
                scope,
                probe,
                removal,
                &mut folders,
            ) {
                taken.jobs += 1;
                if scope != Scope::Recording {
                    finish_folders(store.base(), folders, removal, taken);
                }
            }
        }
    }
}

/// Owned files in a listed job folder, or just its staged audio for a
/// recording removal. Active holders, legacy staging and moved originals
/// can keep the folder from being cleaned.
fn plan_job(
    root: &Path,
    dir: &Path,
    entry_legacy: bool,
    scope: Scope<'_>,
    probe: &dyn ProcessProbe,
    removal: &mut Removal,
    folders: &mut Vec<PathBuf>,
) -> bool {
    let queue = match Queue::open_existing(root) {
        Ok(Some(queue)) => queue,
        Ok(None) => return false,
        Err(error) => {
            removal.failed(&error, dir);
            return false;
        }
    };
    let Some(id) = dir
        .file_name()
        .and_then(|n| n.to_str())
        // inspected: a folder name, not I/O
        .and_then(|n| JobId::parse(n).ok())
    else {
        removal.doubt(dir, Doubt::OwnerUnknown);
        return false;
    };
    // A recording's removal takes only staged copies from a job folder.
    // A holder can still use the recording itself when there are none.
    let copies = match scope {
        Scope::Everything | Scope::DiscardRemainder(_) => Vec::new(),
        Scope::Recording => match crate::queue::staged_copies(dir) {
            Ok(copies) => copies,
            Err(error) => {
                removal.failed(&error, dir);
                return false;
            }
        },
    };
    let no_staged_copies = scope == Scope::Recording && copies.is_empty();
    let (job, only_copy) = match queue.get(&id) {
        Ok(job) => {
            let settled = matches!(job.state, JobState::Done | JobState::Failed);
            if ((!no_staged_copies || !job.uses_transcript_only())
                && queue.holder_now(&job, probe).may_write())
                || (scope == Scope::Recording && !no_staged_copies && !settled)
            {
                removal.doubt(dir, Doubt::InUse);
                return false;
            }
            let only_copy = queue.only_copy_of(&job).map(|copy| {
                copy.map(|copy| match copy {
                    OnlyCopy::File(file) | OnlyCopy::Journal(file) => file,
                })
            });
            (Some(job), only_copy)
        }
        Err(Error::NotFound(_)) => (
            None,
            queue
                .folder_keeps_only_copy(&id)
                .map(|kept| kept.then(|| dir.to_owned())),
        ),
        Err(error) => {
            removal.failed(&error, dir);
            return false;
        }
    };
    match only_copy {
        Ok(Some(file)) => {
            removal.doubt(file, Doubt::OnlyCopy);
            return false;
        }
        Ok(None) => {}
        Err(error) => {
            removal.failed(&error, dir);
            return false;
        }
    }
    if no_staged_copies {
        return false;
    }
    let legacy_job = entry_legacy
        || match &job {
            Some(job) => match crate::queue::job_holds_legacy_files(job, dir) {
                Ok(legacy) => legacy,
                Err(error) => {
                    removal.failed(&error, dir);
                    return false;
                }
            },
            None => false,
        };
    if legacy_job {
        match scope {
            Scope::Everything if matches!(removal.target(), cleanup::Target::Meeting(_)) => {
                removal.leave(dir, Left::LegacyJob);
                match crate::queue::staged_copies(dir) {
                    Ok(copies) => {
                        for copy in copies {
                            if crate::queue::staged_audio_name(&copy)
                                && matches!(cleanup::regular_file(&copy), Ok(true))
                            {
                                removal.leave(copy, Left::LegacyStagedAudio);
                            }
                        }
                    }
                    Err(error) => removal.failed(&error, dir),
                }
            }
            Scope::Everything | Scope::DiscardRemainder(_) => {
                removal.leave(dir, Left::LegacyAudio);
            }
            Scope::Recording => {
                for copy in copies {
                    let reason = if crate::queue::staged_audio_name(&copy) {
                        Left::LegacyStagedAudio
                    } else {
                        Left::Unlisted
                    };
                    removal.leave(copy, reason);
                }
            }
        }
        return false;
    }
    let mut files = if scope == Scope::Recording {
        copies
    } else {
        match cleanup::entries(dir) {
            Ok(entries) => entries.into_iter().map(|entry| entry.path()).collect(),
            Err(error) => {
                removal.failed(&error, dir);
                return false;
            }
        }
    };
    files.sort();
    let mut record = None;
    let mut took_copy = false;
    for path in files {
        match inspect_job_child(job.as_ref(), &path) {
            Ok(JobChild::Record) => record = Some(path),
            Ok(JobChild::Metadata(mark)) => {
                removal.marked_file_in(root, &path, mark);
            }
            Ok(JobChild::Owned(mark, _)) => took_copy |= removal.marked_file_in(root, &path, mark),
            Ok(JobChild::Kept(Left::UnverifiedStaging))
                if scope != Scope::Recording
                    && let Some(job) = job.as_ref() =>
            {
                match crate::queue::proven_private_output_child(job, &path) {
                    Ok(Some((child, mark))) => {
                        took_copy |= removal.marked_file_in(root, &child, mark);
                        folders.push(path);
                    }
                    Ok(None) => match crate::queue::proven_protected_stage_mark(job, &path) {
                        Ok(Some(mark)) => {
                            took_copy |= removal.marked_file_in(root, &path, mark);
                        }
                        Ok(None) => removal.leave(&path, Left::UnverifiedStaging),
                        Err(error) => removal.failed(&error, &path),
                    },
                    Err(error) => removal.failed(&error, &path),
                }
            }
            Ok(JobChild::Kept(reason)) => removal.leave(&path, reason),
            Err(error) => removal.failed(&error, &path),
        }
    }
    if let Some(record) = record {
        // Keep the marks available for retries until the payload is gone.
        // Removing the queue record also cancels the job when its folder stays.
        removal.file_in(root, &record);
    }
    scope != Scope::Recording || took_copy
}

/// Plans each listed folder (deepest first) for removal once empty: only
/// when everything in it is planned. What else is in it stays, listed.
fn finish_folders(
    root: &Path,
    mut folders: Vec<PathBuf>,
    removal: &mut Removal,
    taken: &mut Taken,
) {
    folders.sort_by_key(|f| std::cmp::Reverse(f.components().count()));
    let mut emptied: BTreeSet<PathBuf> = BTreeSet::new();
    for folder in folders {
        let entries = match cleanup::entries(&folder) {
            Ok(entries) => entries,
            Err(error) => {
                removal.failed(&error, &folder);
                continue;
            }
        };
        let mut empties = true;
        for entry in entries {
            let child = entry.path();
            if emptied.contains(&child) || removal.lists(&child) {
                continue;
            }
            empties = false;
            if !removal.left().iter().any(|(p, _)| *p == child) {
                removal.leave(&child, Left::Unlisted);
            }
        }
        if empties {
            removal.empty_folder_in(root, &folder);
            taken.folders.push(folder.clone());
            emptied.insert(folder);
        } else {
            removal.leave(folder, Left::NotEmpty);
        }
    }
}

/// The job folders a library ledger lists, by ID (for a recording's live jobs).
pub fn listed_jobs(ledger: &Ledger) -> impl Iterator<Item = JobId> + '_ {
    ledger
        .entries
        .iter()
        .filter(|e| e.path.parent() == Some(Path::new(crate::paths::QUEUE_DIR)))
        .filter_map(|e| match &e.mark {
            Mark::Job { id, .. } => JobId::parse(id).ok(),
            _ => None,
        })
}
