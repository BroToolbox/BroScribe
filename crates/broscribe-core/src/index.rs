//! Derived SQLite index (design §7.1): full-text search over utterances and
//! meetings, people, speakers, the review queue, and utterance windows for
//! semantic search (vectors in a separate cache, see [`vectors`]).
//!
//! The index lives in `<lib>/.index/broscribe.sqlite` and is derived only:
//! [`Index::rebuild`] restores it from the library files. It runs in WAL mode
//! with a 5 s busy timeout, so readers never block the writer and never take
//! the library lock.
//!
//! - **Writes** need a [`WriteTx`] as proof that the library lock is held, and
//!   each one runs in a single SQLite transaction.
//! - **Reads** (CLI, MCP) open a short-lived connection with
//!   [`Index::open_readonly`] per request; a reader keeps its snapshot until
//!   its transaction ends, even across a rebuild.
//! - Speaker names are resolved at query time from the `people` table, so
//!   renaming a person never leaves stale names behind.
//! - **Windows** ([`windows`]) are written with their meeting; their vectors
//!   live in `.index/vectors.sqlite`, which read-only connections `ATTACH`
//!   when present. Keyword search never needs it.
//! - **Reads** that run several statements (hybrid search, meetings with
//!   their tags, people with aliases, actions and decisions with names) run
//!   them in one read transaction, so they all see one snapshot. Read-only
//!   connections never checkpoint on close: closing a reader leaves the
//!   database and its `-wal` file as they were (no change events of its own).
//! - **Health and pending repair**: before a write changes a meeting's or
//!   person's files ([`WriteTx::save_meeting`], [`WriteTx::save_person`]…),
//!   it lists them durably in `.index/pending.json`; a successful upsert or
//!   removal in the same write takes them off again when the write ends. A
//!   write that failed or crashed in between leaves them listed, and a
//!   rebuild leaves listed what it could not read.
//!   [`Index::health`] is the one read-only verdict on whether the index is
//!   current: the database answers searches (it is not missing, incomplete,
//!   of another layout or upgraded in place since its last rebuild) and
//!   nothing is listed. [`Index::repair_pending`] acts on that verdict.
//! - **Pages**: meetings, search and actions are also read in
//!   keyset pages whose opaque [`PageCursor`] is bound to the query and to
//!   the index's identity: a random instance renewed when the index is
//!   created, rebuilt or upgraded, and a revision every committed write
//!   moves (metadata-only upserts, repairs and removals included). A cursor
//!   from before any of them is `cursor_stale`, never a page that skips or
//!   repeats rows.
//! - **Person relations** (`person_meetings`, layout 8): each meeting's
//!   named speakers, attributed lines, linked participants and the targets
//!   of its live decisions awaiting review, so
//!   [`Index::person_meeting_candidates`] lists a person's meetings without
//!   reading every file; the files still decide. An index upgraded from an
//!   older layout refuses that read until a rebuild backfilled it.

mod enrichment;
mod page;
mod schema;
mod search;
pub mod vectors;
pub mod windows;

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::config::DbConfig;
use rusqlite::{Connection, ErrorCode, OpenFlags, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

pub use enrichment::{
    ActionItem, ActionQuery, ActionSource, DecisionItem, DecisionQuery, Due, GeneratedHit,
    GeneratedKind, week_end,
};
pub use page::{
    CURSOR_MISMATCH, CURSOR_STALE, CursorRequest, INVALID_CURSOR, IndexRevision, MAX_CURSOR_LEN,
    MAX_PAGE_SIZE, Page, PageCursor,
};
pub use schema::INDEX_SCHEMA_VERSION;
#[cfg(any(test, feature = "test-support"))]
pub use search::PendingWindow;
pub use search::{
    ActionMeeting, CatalogCursor, CatalogPage, FusedRanking, MeetingAudioUse, MeetingHit,
    MeetingOrder, MeetingParticipant, MeetingRowDetails, MetadataMatch, PendingWindowRef,
    PersonMeetingCandidate, PersonProfile, PersonRelation, PersonSearchHit, PersonSummary,
    QueryVector, ReviewItem, SearchHit, SearchMode, SearchQuery, SharedMeeting, fts_query,
};
#[doc(hidden)]
#[cfg(any(test, all(debug_assertions, feature = "test-no-fsync")))]
pub use search::{fused_ranking_calls, reset_fused_ranking_calls};
pub use vectors::{COMPACT_HEADROOM_BYTES, CompactOutcome, VECTORS_DB, VectorCache};
pub use windows::{Window, meeting_window_revision, meeting_windows, window_revision};

use crate::manual_actions::{self, ManualAction};
use crate::render::VoiceWords;
use crate::schema::{
    ActionStatus, Assignment, Meeting, Person, ProcessingStatus, RecordingState, Source,
    StatusSource,
};
use crate::{
    Error, Library, MeetingId, PersonId, Result, SpeakerId, WriteTx, fsutil,
    library::canonical_file_present, paths,
};

/// File in `.index/` listing what [`Index::repair_pending`] must re-index.
pub const PENDING_REPAIR: &str = "pending.json";

/// How long a connection waits for a SQLite lock before failing.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// A connection to the library's index.
pub struct Index {
    // Declared before `_access_lock` so Rust closes SQLite before releasing
    // the shared `.index/.access.lock` guard.
    conn: Connection,
    lib_root: PathBuf,
    review_config: crate::config::Config,
    /// Words for voices without a name; `None`: the stable machine labels.
    voice_words: Option<VoiceWords>,
    /// Opened by [`Index::open_readonly`]: writes are refused.
    read_only: bool,
    /// The vector cache is attached as schema `vec` (read-only); `None`
    /// means lazy-unattached on a read-only connection until first vector use.
    vectors: Cell<Option<bool>>,
    /// A search on this connection could miss a text
    /// ([`Index::generated_incomplete`]).
    missed: Cell<bool>,
    /// The layout's version: [`INDEX_SCHEMA_VERSION`], or a migratable
    /// older one when a read-only open could not upgrade it.
    /// Queries that need a newer layout check it and return nothing below.
    version: u32,
    /// Shared `.index/.access.lock` guard excluding destructive corrupt-index
    /// retirement while this connection is open.
    _access_lock: Option<crate::lock::LockGuard>,
}

/// What [`Index::rebuild`] indexed.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct RebuildReport {
    pub meetings: usize,
    pub people: usize,
    pub utterances: usize,
    pub windows: usize,
    /// Vector-cache entries deleted because no window uses their text.
    pub vectors_pruned: usize,
    /// Files that could not be read; the rest of the library is indexed.
    /// They stay pending ([`Index::health`]) until a repair indexes them.
    pub skipped: Vec<SkippedFile>,
}

pub use crate::library::SkippedFile;

/// Pending canonical writes that the search index has not yet absorbed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PendingReviewState {
    pub rebuild: bool,
    pub meetings: BTreeSet<MeetingId>,
    pub people: BTreeSet<PersonId>,
}

/// `.index/pending.json`: the meetings and people whose files changed
/// without (yet) the matching index update.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct PendingRepair {
    /// Only a full rebuild repairs the index: the list could not be read
    /// ([`read_pending`]), or a rebuild skipped a meeting folder (its
    /// `meeting.json` unreadable, or a duplicate meeting ID).
    #[serde(default)]
    rebuild: bool,
    #[serde(default)]
    meetings: BTreeSet<MeetingId>,
    #[serde(default)]
    people: BTreeSet<PersonId>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    manual_actions: bool,
}

impl PendingRepair {
    fn is_empty(&self) -> bool {
        !self.rebuild && !self.manual_actions && self.meetings.is_empty() && self.people.is_empty()
    }

    /// Listed by name. A due rebuild does not stand in for it: only the list
    /// says whose `meeting.md` an interrupted write left behind.
    fn contains(&self, item: &IndexItem) -> bool {
        match item {
            IndexItem::Meeting(id) => self.meetings.contains(id),
            IndexItem::Person(id) => self.people.contains(id),
            IndexItem::ManualActions => self.manual_actions,
        }
    }

    fn insert(&mut self, item: &IndexItem) {
        match item {
            IndexItem::Meeting(id) => self.meetings.insert(id.clone()),
            IndexItem::Person(id) => self.people.insert(id.clone()),
            IndexItem::ManualActions => !std::mem::replace(&mut self.manual_actions, true),
        };
    }

    fn remove(&mut self, item: &IndexItem) {
        match item {
            IndexItem::Meeting(id) => self.meetings.remove(id),
            IndexItem::Person(id) => self.people.remove(id),
            IndexItem::ManualActions => std::mem::take(&mut self.manual_actions),
        };
    }

    /// Record all skipped inputs together before publishing the new SQLite rows.
    fn record_skipped(&self, root: &Path) -> Result<()> {
        if self.is_empty() {
            return Ok(());
        }
        let before = read_pending(root)?;
        let mut listed = before.clone();
        listed.rebuild |= self.rebuild;
        listed.manual_actions |= self.manual_actions;
        listed.meetings.extend(self.meetings.iter().cloned());
        listed.people.extend(self.people.iter().cloned());
        if listed != before {
            write_pending(root, &listed)?;
        }
        Ok(())
    }
}

/// How the index database stands, as [`Index::health`] reads it without
/// opening it for writing, upgrading it or creating anything.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IndexDatabase {
    /// Complete, of this layout, and rebuilt since any in-place upgrade:
    /// [`Index::open_readonly`] serves it.
    Ready,
    /// No database, and no meeting or person to index: nothing is missing.
    NotNeeded,
    /// No database while the library holds meetings or people.
    Missing,
    /// Created alongside existing meetings or people (or without a schema)
    /// and never rebuilt: [`Index::open_readonly`] refuses it.
    Incomplete,
    /// Damaged or not a readable SQLite database; must be removed and rebuilt.
    Corrupt,
    /// A layout this version cannot read.
    Incompatible,
    /// An older layout (9 to 12) still to upgrade, or one upgraded in place
    /// and not rebuilt since: its older rows lack what this layout holds
    /// (e.g. Review evidence).
    Outdated,
}

impl IndexDatabase {
    /// Only a full [`Index::rebuild`] makes it serve every search again.
    pub fn needs_rebuild(self) -> bool {
        !matches!(self, Self::Ready | Self::NotNeeded)
    }
}

/// The one verdict on whether the index matches the library files and
/// answers searches ([`Index::health`]): for the agent's startup and
/// maintenance, `doctor`, `library check`, diagnostics and every repair.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct IndexHealth {
    pub database: IndexDatabase,
    /// Only a full rebuild makes the index current: the database needs one
    /// ([`IndexDatabase::needs_rebuild`]), the pending list is unreadable,
    /// or the last rebuild skipped a meeting folder.
    pub rebuild: bool,
    /// Meetings marked for repair in `.index/pending.json`, plus those
    /// whose folders were removed by hand after a damaged-ledger refusal.
    pub meetings: BTreeSet<MeetingId>,
    pub people: BTreeSet<PersonId>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub manual_actions: bool,
    /// True when an additive in-place schema upgrade left targeted backfill work
    /// (re-reading canonical files into new columns/tables) while keeping
    /// existing searches readable without a repair banner.
    #[serde(skip_serializing_if = "schema::PendingBackfill::is_empty")]
    backfill: schema::PendingBackfill,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unreadable_folders: Vec<SkippedFile>,
    #[serde(skip)]
    manually_removed: BTreeSet<MeetingId>,
}

impl IndexHealth {
    /// Existing searches are current. Additive upgrades can still need maintenance.
    pub fn is_current(&self) -> bool {
        self.meetings_and_people_current() && !self.manual_actions
    }

    /// Today can still show recent meetings and review work while
    /// manual actions are being refreshed separately.
    pub fn meetings_and_people_current(&self) -> bool {
        !self.rebuild
            && self.meetings.is_empty()
            && self.people.is_empty()
            && self.unreadable_folders.is_empty()
    }

    /// True when an additive in-place schema upgrade left targeted backfill work
    /// (re-reading canonical files into new columns/tables) while keeping
    /// existing searches readable without a repair banner.
    pub fn backfill_pending(&self) -> bool {
        self.backfill.any()
    }

    pub fn needs_profile_backfill(&self) -> bool {
        self.backfill.people_crm
    }

    /// Whether meetings an older layout wrote wait for
    /// [`Index::backfill_meetings`].
    pub fn needs_meeting_backfill(&self) -> bool {
        self.backfill.meetings
    }

    pub fn needs_manual_actions(&self) -> bool {
        self.manual_actions || self.backfill.manual_actions
    }

    /// Whether [`Index::repair_pending`] or background index maintenance has
    /// work to run, including additive schema backfills.
    pub fn needs_maintenance(&self) -> bool {
        !self.is_current() || self.backfill.any()
    }
}

/// Canonical files and index work disclosed by a library-repair preview.
#[derive(Debug, Serialize)]
pub struct IndexRepairScope {
    pub health: IndexHealth,
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub skipped_meetings: BTreeSet<MeetingId>,
    files: BTreeMap<PathBuf, Option<String>>,
    #[serde(skip)]
    people_dir: PathBuf,
}

impl IndexRepairScope {
    /// Number of person profiles covered by a pending additive backfill.
    pub fn backfill_people(&self) -> usize {
        if self.health.rebuild || !self.health.backfill.people_crm {
            return 0;
        }
        self.files
            .keys()
            .filter(|path| path.file_name().and_then(|n| n.to_str()) == Some(paths::PERSON_MD))
            .count()
    }

    /// Earlier phases or another repair may have completed some work while
    /// the writer was released. Allow a narrower plan, and report when it
    /// narrows. Refuse new work or revisions of files still in scope.
    pub fn check(&self, current: &Self) -> Result<bool> {
        use crate::confirmation::RepairPreviewReason as Reason;
        if !current.health.needs_maintenance() {
            return Ok(self.health.needs_maintenance());
        }
        if !self.health.rebuild && current.health.rebuild {
            return Err(Error::RepairPreviewChanged(Reason::FullRebuildNeeded));
        }
        if !self.health.rebuild
            && !self.health.needs_profile_backfill()
            && current.health.needs_profile_backfill()
        {
            return Err(Error::RepairPreviewChanged(Reason::UpgradeBackfillNeeded));
        }
        if !self.health.rebuild
            && !self.health.needs_meeting_backfill()
            && current.health.needs_meeting_backfill()
        {
            return Err(Error::RepairPreviewChanged(Reason::SavedMeetingsNeedRepair));
        }
        if !self.health.rebuild
            && !self.health.needs_manual_actions()
            && current.health.needs_manual_actions()
        {
            return Err(Error::RepairPreviewChanged(Reason::ManualActionsNeedRepair));
        }
        // A backfill can leave a skipped profile pending. Require a previewed
        // hash here and compare it with the current file below.
        let covered = |id: &PersonId| {
            if self.health.people.contains(id) {
                return true;
            }
            let path = self.people_dir.join(id.as_str()).join(paths::PERSON_MD);
            self.health.backfill.people_crm && matches!(self.files.get(&path), Some(Some(_)))
        };
        if !self.health.rebuild
            && (!current.health.meetings.is_subset(&self.health.meetings)
                || !current.health.people.iter().all(covered))
        {
            return Err(Error::RepairPreviewChanged(Reason::MoreItemsNeedRepair));
        }
        if !self
            .skipped_meetings
            .intersection(&current.health.meetings)
            .all(|id| current.skipped_meetings.contains(id))
        {
            return Err(Error::RepairPreviewChanged(Reason::SkippedMeetingReadable));
        }
        let mut meetings_changed = false;
        let mut people_changed = false;
        for (path, revision) in &current.files {
            if self.files.get(path) != Some(revision) {
                if path.ends_with(paths::ACTIONS_JSON) {
                    return Err(Error::RepairPreviewChanged(Reason::ManualActionsChanged));
                }
                if path.ends_with(paths::MEETING_JSON) {
                    meetings_changed = true;
                } else {
                    people_changed = true;
                }
            }
        }
        let reason = match (meetings_changed, people_changed) {
            (true, true) => Reason::MeetingsAndPeopleChanged,
            (true, false) => Reason::MeetingsChanged,
            (false, true) => Reason::PeopleChanged,
            (false, false) => {
                return Ok((self.health.rebuild && !current.health.rebuild)
                    || (self.health.backfill_pending() && !current.health.backfill_pending())
                    || current.files.len() < self.files.len()
                    || (!self.health.rebuild
                        && (current.health.meetings.len() < self.health.meetings.len()
                            || current.health.people.len() < self.health.people.len())));
            }
        };
        Err(Error::RepairPreviewChanged(reason))
    }
}

/// A library item with index rows.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum IndexItem {
    Meeting(MeetingId),
    Person(PersonId),
    ManualActions,
}

/// What [`Index::repair_pending`] did.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct RepairReport {
    /// Set when [`IndexHealth::rebuild`] asked for it and the index was
    /// rebuilt from the files.
    pub rebuilt: Option<RebuildReport>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub manual_actions: bool,
    /// Meetings re-indexed from their files.
    pub meetings: usize,
    /// People re-indexed from their files.
    pub people: usize,
    /// Meetings and people whose files are gone: their rows were removed.
    pub removed: usize,
    /// Files that could not be read; they stay pending.
    pub skipped: Vec<SkippedFile>,
}

#[cfg(test)]
thread_local! {
    /// Runs once inside the next step of an upgrade, with the library held,
    /// or inside the next search of notes, with its snapshot open.
    static MEANWHILE: Cell<Option<Box<dyn FnOnce()>>> = const { Cell::new(None) };
    /// Runs once right after `rebuild_from_files` captures `pre_probe` under the
    /// shared lock, before `rebuild_db_once` opens SQLite.
    static AFTER_PRE_PROBE: Cell<Option<Box<dyn FnOnce()>>> = const { Cell::new(None) };
    /// Runs once right after a failed corrupt-DB probe, before releasing the
    /// shared lock or starting retirement.
    static AFTER_CORRUPT_PROBE: Cell<Option<Box<dyn FnOnce()>>> = const { Cell::new(None) };
    /// Runs once right before corrupt-index retirement acquires its exclusive lock.
    static BEFORE_RETIRE_CORRUPT: Cell<Option<Box<dyn FnOnce()>>> = const { Cell::new(None) };
    /// Runs once right before `refuse_hot_rollback_journal` opens SQLite.
    static BEFORE_JOURNAL_PROBE: Cell<Option<Box<dyn FnOnce()>>> = const { Cell::new(None) };
}

#[cfg(test)]
fn meanwhile() {
    if let Some(run) = MEANWHILE.take() {
        run();
    }
}

#[cfg(test)]
fn after_pre_probe() {
    if let Some(run) = AFTER_PRE_PROBE.take() {
        run();
    }
}

#[cfg(test)]
fn after_corrupt_probe() {
    if let Some(run) = AFTER_CORRUPT_PROBE.take() {
        run();
    }
}

#[cfg(test)]
fn before_retire_corrupt() {
    if let Some(run) = BEFORE_RETIRE_CORRUPT.take() {
        run();
    }
}

#[cfg(test)]
fn before_journal_probe() {
    if let Some(run) = BEFORE_JOURNAL_PROBE.take() {
        run();
    }
}

impl Index {
    /// Path of the index database inside the library at `lib_root`.
    pub fn path(lib_root: &Path) -> PathBuf {
        lib_root.join(paths::INDEX_DB)
    }

    /// Opens the index for writing, creating the database and its schema
    /// when missing. A schema created alongside existing meetings or people
    /// remains incomplete (hidden from read-only callers, and
    /// [`IndexDatabase::Incomplete`]) until [`Index::rebuild`]. The previous
    /// schema version is upgraded in place; any other version requires a
    /// rebuild.
    pub fn open(lib_root: &Path) -> Result<Self> {
        let verified = verify_regular_index_paths(lib_root)?;
        if let Some(v) = verified.as_ref() {
            v.check_nonempty_journal_with_missing_or_empty_main(lib_root)?;
        }
        let access_lock = if verified
            .as_ref()
            .is_some_and(VerifiedIndexPaths::has_orphaned_sidecars)
        {
            // Missing or zero-byte main DB alongside `-wal`/`-shm` or empty
            // `-journal`: require exclusive access and clear verified targets
            // before any create-capable SQLite open.
            let exclusive = crate::lock::IndexAccessLock::try_exclusive(lib_root)?;
            retire_index_files(lib_root, verified.as_ref())?;
            exclusive
        } else {
            crate::lock::IndexAccessLock::acquire_shared(lib_root, BUSY_TIMEOUT)?
        };
        let mut conn = open_rw(lib_root)?;
        // Fast path: when the index is already at the current schema version
        // with its identity initialised, skip acquiring a write transaction.
        let needs_init = match schema::stored_version(&conn)? {
            Some(v) if v == INDEX_SCHEMA_VERSION => !schema::has_identity(&conn)?,
            _ => true,
        };
        if needs_init {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(db)?;
            match schema::stored_version(&tx)? {
                None => {
                    schema::create(&tx)?;
                    let lib = Library::open_existing(lib_root)?;
                    schema::set_complete(&tx, !has_indexable_files(&lib)?)?;
                }
                Some(0) => {
                    return Err(crate::cleanup::unproven(
                        &Self::path(lib_root),
                        "is not a BroScribe search index",
                    ));
                }
                Some(v) if schema::is_migratable(v) => schema::migrate(&tx, v).map_err(db)?,
                Some(v) => {
                    check_version(v)?;
                    schema::ensure_identity(&tx)?;
                }
            }
            tx.commit().map_err(db)?;
        }
        Ok(Self {
            conn,
            lib_root: lib_root.to_owned(),
            review_config: crate::config::Config::default(),
            voice_words: Some(VoiceWords::default()),
            read_only: false,
            vectors: Cell::new(Some(false)),
            missed: Cell::new(false),
            version: INDEX_SCHEMA_VERSION,
            _access_lock: Some(access_lock),
        })
    }

    /// Opens an existing index for reading only (`query_only`). Meant to be
    /// short-lived: one per request. The vector cache, when present and
    /// readable, is attached read-only for semantic search; without it
    /// keyword search works the same. An older migratable layout is upgraded
    /// in place first; when the database cannot be written it is read as it
    /// is, without what a newer layout added (e.g. notes and bookmarks in
    /// [`Index::search_generated`] below 20).
    pub fn open_readonly(lib_root: &Path) -> Result<Self> {
        Self::open_read(lib_root, true)
    }

    /// Reads the currently available layout after an optional, lock-gated upgrade.
    pub fn open_unmigrated(lib_root: &Path) -> Result<Self> {
        Self::open_read(lib_root, false)
    }

    fn open_read(lib_root: &Path, migrate: bool) -> Result<Self> {
        let path = Self::path(lib_root);
        let access_lock = match admit_existing_shared(lib_root)? {
            ExistingIndexGuard::Missing => return Err(missing_index()),
            ExistingIndexGuard::OrphanedSidecars => {
                return Err(Error::Internal(
                    "index: damaged search index with orphaned sidecars; run `broscribe index rebuild`"
                        .into(),
                ));
            }
            ExistingIndexGuard::Ready(guard) => guard,
        };
        let mut conn = open_reader(&path)?;
        let version = match schema::stored_version(&conn)? {
            None => return Err(missing_index()),
            Some(0) => {
                return Err(crate::cleanup::unproven(
                    &path,
                    "is not a BroScribe search index",
                ));
            }
            Some(v) if schema::is_migratable(v) => {
                if migrate {
                    migrate_if_writable(&mut conn, v)?
                } else {
                    v
                }
            }
            Some(v) => {
                check_version(v)?;
                v
            }
        };
        if !schema::is_complete(&conn)? {
            return Err(missing_index());
        }
        if version < schema::PRECISE_START_VERSION {
            schema::register_start_key(&conn).map_err(db)?;
        }
        conn.execute_batch("PRAGMA query_only = ON").map_err(db)?;
        Ok(Self {
            conn,
            lib_root: lib_root.to_owned(),
            review_config: crate::config::Config::default(),
            voice_words: Some(VoiceWords::default()),
            read_only: true,
            vectors: Cell::new(None),
            missed: Cell::new(false),
            version,
            _access_lock: Some(access_lock),
        })
    }

    /// Upgrade just the action rows on first use, without running unrelated recovery.
    pub fn open_for_actions(lib: &Library) -> Result<Self> {
        let root = lib.root();
        let needs_refresh = || -> Result<bool> {
            let health = Self::health(root)?;
            // A rebuild can cover an interrupted action write without listing it.
            if health.rebuild
                && (health.manual_actions
                    || canonical_file_present(&root.join(paths::ACTIONS_JSON))?)
            {
                return Err(Error::Service {
                    code: "index_upgrade_incomplete",
                    message: "Repair the library index to see up-to-date actions.".into(),
                });
            }
            Ok(health.database == IndexDatabase::Ready && health.needs_manual_actions())
        };
        if needs_refresh()? {
            // A live writer lists pending work before saving. Let it finish,
            // then repair only if it actually left an unfinished change.
            let _guard =
                crate::lock::LibraryLock::acquire(root, crate::lock::LibraryLock::DEFAULT_WAIT)?;
            if needs_refresh()? {
                Self::open(root)?.replace_manual_actions(&manual_actions::load_resolved(lib)?)?;
                clear_pending(root, &BTreeSet::from([IndexItem::ManualActions]))?;
            }
        }
        Self::open_unmigrated(root)
    }

    pub(crate) fn replace_manual_actions(&mut self, items: &[ManualAction]) -> Result<()> {
        let t = self.write_tx()?;
        write_manual_actions(&t, items).map_err(db)?;
        schema::clear_backfill(&t, schema::MANUAL_ACTIONS_BACKFILL)?;
        schema::bump_revision(&t)?;
        t.commit().map_err(db)
    }

    pub fn refresh_manual_actions(&mut self, tx: &WriteTx<'_>) -> Result<()> {
        self.replace_manual_actions(&manual_actions::load_resolved(tx.library())?)?;
        tx.index_synced(&IndexItem::ManualActions);
        Ok(())
    }

    /// Use the profile's naming threshold and grouping settings in meeting
    /// and utterance search. Callers without a profile use the defaults.
    pub fn with_review_config(mut self, config: &crate::config::Config) -> Self {
        self.review_config = config.clone();
        self
    }

    /// Use stable speaker labels when reading structured action and decision output.
    pub fn with_json_enrichment_labels(mut self, json: bool) -> Self {
        if json {
            self.voice_words = None;
        }
        self
    }

    /// Write voices without a name in the reader's language.
    pub fn with_voice_words(mut self, words: VoiceWords) -> Self {
        self.voice_words = Some(words);
        self
    }

    /// Whether the vector cache is attached (read-only connections only).
    /// Lazily attaches `vectors.sqlite` on first check so non-semantic reads
    /// never touch the vector database file.
    pub fn vectors_attached(&self) -> bool {
        self.ensure_vectors()
    }

    /// Lazily attaches the read-only vector cache outside a transaction.
    pub(super) fn ensure_vectors(&self) -> bool {
        if let Some(attached) = self.vectors.get() {
            return attached;
        }
        if !self.read_only {
            return false;
        }
        if !self.conn.is_autocommit() {
            tracing::warn!(
                "vector cache requested inside an open read transaction before attachment"
            );
            return false;
        }
        let attached = attach_vectors(&self.conn, &self.lib_root);
        self.vectors.set(Some(attached));
        attached
    }

    fn dated_meetings(&self) -> &'static str {
        if self.version < schema::PRECISE_START_VERSION {
            // SQLite uses the first name when the derived table also contains the old column.
            "(SELECT meeting_start_key(started_at) AS started_unix, meetings.* FROM meetings)"
        } else {
            "meetings"
        }
    }

    /// Rebuilds the index from the library files, in place and inside one
    /// SQLite transaction: recreates the schema when the stored version
    /// differs, deletes every row (FTS included) and repopulates from
    /// `people/` and the meeting folders (`.queue/` is never read). Needs no
    /// text model: windows are derived from the transcripts, and afterwards
    /// vector-cache entries no window uses any more are pruned (vectors for
    /// new windows are added by the pipeline, outside the lock).
    ///
    /// Normal rebuilds run in place, so open readers keep their snapshot
    /// until they finish. When SQLite reports a damaged database
    /// (`SQLITE_NOTADB` or `SQLITE_CORRUPT`) on a verified single-link regular
    /// index file, rebuild excludes active readers via `.index/.access.lock`
    /// (returning `library_busy` before removing anything if a reader is open),
    /// removes `broscribe.sqlite` with its `-wal`, `-shm`, and proven empty
    /// `-journal` sidecars, and recreates the schema from files. Links, hard-linked targets, and
    /// unrecognized populated databases are refused untouched. Works when
    /// `.index/` was deleted. Unreadable files are skipped and reported, and
    /// stay listed for [`Index::repair_pending`] (never current until they
    /// are indexed): an unreadable person by its ID (the folder's, which
    /// [`Library::load_person`] reads only when the file holds that ID), and
    /// a skipped meeting folder as a full rebuild, as nothing read proves
    /// which meeting an unreadable `meeting.json` holds (its folder name may
    /// not) and a repair by ID finds only one of a duplicate ID's folders.
    /// They are listed before the commit makes the database complete, so an
    /// interruption between the two never loses them, and everything else
    /// listed comes off only after it.
    ///
    /// A listed meeting whose interrupted save cannot be finished stays listed.
    pub fn rebuild(tx: &WriteTx<'_>) -> Result<RebuildReport> {
        Self::rebuild_from_files(tx, false)
    }

    fn rebuild_from_files(tx: &WriteTx<'_>, review_backfill: bool) -> Result<RebuildReport> {
        let lib = tx.library();
        // Validate `.index/` and DB targets before touching pending saves.
        let verified = verify_regular_index_paths(lib.root())?;
        if let Some(v) = verified.as_ref() {
            v.check_nonempty_journal_with_missing_or_empty_main(lib.root())?;
        }
        let unfinished = tx.finish_listed_saves(&read_pending(tx.root())?.meetings);
        // Bind `_access_lock` before `conn` so Rust drops `conn` before
        // releasing `_access_lock` on every return path (including errors).
        let (mut report, _access_lock, conn) = if verified
            .as_ref()
            .is_some_and(VerifiedIndexPaths::has_orphaned_sidecars)
        {
            // Missing or zero-byte main DB alongside `-wal`/`-shm` or empty
            // `-journal`: exclude readers and clear verified targets before recreating.
            let exclusive = crate::lock::IndexAccessLock::try_exclusive(lib.root())?;
            retire_index_files(lib.root(), verified.as_ref())?;
            let (report, conn) = Self::rebuild_db_once(tx, review_backfill, &unfinished, None)
                .map_err(RebuildAttemptError::into_error)?;
            (report, exclusive, conn)
        } else {
            let shared = crate::lock::IndexAccessLock::acquire_shared(lib.root(), BUSY_TIMEOUT)?;
            let pre_probe = verify_regular_index_paths(lib.root())?;
            if let Some(v) = pre_probe.as_ref() {
                v.check_nonempty_journal_with_missing_or_empty_main(lib.root())?;
            }
            if pre_probe
                .as_ref()
                .is_some_and(VerifiedIndexPaths::has_orphaned_sidecars)
            {
                drop(shared);
                let exclusive = crate::lock::IndexAccessLock::try_exclusive(lib.root())?;
                retire_index_files(lib.root(), pre_probe.as_ref())?;
                let (report, conn) = Self::rebuild_db_once(tx, review_backfill, &unfinished, None)
                    .map_err(RebuildAttemptError::into_error)?;
                (report, exclusive, conn)
            } else {
                #[cfg(test)]
                after_pre_probe();
                match Self::rebuild_db_once(tx, review_backfill, &unfinished, pre_probe.as_ref()) {
                    Ok((report, conn)) => (report, shared, conn),
                    Err(RebuildAttemptError::Corrupt(probe)) => {
                        #[cfg(test)]
                        after_corrupt_probe();
                        drop(shared);
                        tracing::warn!(error = %probe.error, "retiring corrupt search index before rebuild");
                        #[cfg(test)]
                        before_retire_corrupt();
                        let exclusive = crate::lock::IndexAccessLock::try_exclusive(lib.root())?;
                        // Now under exclusive lock with zero live SQLite connections:
                        // validate any metadata-only probe sidecar candidates by
                        // exact identity + bounded header bytes before phase-1 removal.
                        let expected = pre_probe
                            .map(|pre| {
                                resolve_probe_sidecars_under_exclusive(lib.root(), pre, &probe)
                            })
                            .transpose()?;
                        retire_index_files(lib.root(), expected.as_ref())?;
                        let (report, conn) =
                            Self::rebuild_db_once(tx, review_backfill, &unfinished, None)
                                .map_err(RebuildAttemptError::into_error)?;
                        (report, exclusive, conn)
                    }
                    Err(RebuildAttemptError::Other(e)) => return Err(e),
                }
            }
        };

        // Shrink the 64 MiB writer SQLite page cache before opening
        // `vectors.sqlite`, keeping `conn` open so the WAL `-shm` stays live
        // during `?mode=ro` `ATTACH` pruning even if concurrent readers close.
        let _ = conn.execute_batch("PRAGMA cache_size = -1024; PRAGMA shrink_memory;");
        for file in unfinished.into_values() {
            // The scan above names a record or calendar branch it cannot read.
            let known = report.skipped.iter().any(|s| s.error == file.error);
            if !known || file.path.ends_with(paths::MEETING_MD) {
                report.skipped.push(file);
            }
        }
        report.vectors_pruned = prune_vectors_for(tx)?;
        drop(conn);
        Ok(report)
    }

    fn rebuild_db_once(
        tx: &WriteTx<'_>,
        review_backfill: bool,
        unfinished: &BTreeMap<MeetingId, SkippedFile>,
        pre_probe: Option<&VerifiedIndexPaths>,
    ) -> std::result::Result<(RebuildReport, Connection), RebuildAttemptError> {
        let lib = tx.library();
        let (mut conn, pre_open) = open_rw_raw(lib.root(), pre_probe)?;
        let page_size = conn
            .query_row("PRAGMA page_size", [], |r| r.get::<_, u32>(0))
            .ok();
        let result = Self::rebuild_db_in_conn(tx, &mut conn, review_backfill, unfinished);
        match result {
            Ok(report) => Ok((report, conn)),
            Err(RebuildAttemptError::Corrupt(probe)) => Err(corrupt_with_probe_sidecars(
                lib.root(),
                conn,
                pre_probe,
                pre_open.as_ref(),
                page_size,
                probe.error,
            )),
            Err(RebuildAttemptError::Other(e)) => Err(RebuildAttemptError::Other(e)),
        }
    }

    fn rebuild_db_in_conn(
        tx: &WriteTx<'_>,
        conn: &mut Connection,
        review_backfill: bool,
        unfinished: &BTreeMap<MeetingId, SkippedFile>,
    ) -> std::result::Result<RebuildReport, RebuildAttemptError> {
        let lib = tx.library();
        let t = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_rebuild_sqlite)?;
        let review_upgrade = review_upgrade_pending_raw(&t).map_err(map_rebuild_sqlite)?;
        match schema::stored_version_raw(&t).map_err(map_rebuild_sqlite)? {
            Some(INDEX_SCHEMA_VERSION) => {
                schema::clear_raw(&t).map_err(map_rebuild_sqlite)?;
                schema::ensure_secondary_indexes_raw(&t).map_err(map_rebuild_sqlite)?;
                schema::renew_identity(&t).map_err(map_rebuild_sqlite)?;
            }
            None => schema::create_raw(&t).map_err(map_rebuild_sqlite)?,
            Some(0) => {
                return Err(RebuildAttemptError::Other(crate::cleanup::unproven(
                    &Index::path(lib.root()),
                    "is not a BroScribe search index",
                )));
            }
            Some(_) => {
                schema::drop_all_raw(&t).map_err(map_rebuild_sqlite)?;
                schema::create_raw(&t).map_err(map_rebuild_sqlite)?;
            }
        }

        let mut report = RebuildReport::default();
        // What this rebuild could not index: still pending afterwards.
        let mut unindexed = PendingRepair {
            meetings: unfinished.keys().cloned().collect(),
            ..PendingRepair::default()
        };
        let mut people_names: HashMap<PersonId, (String, String)> = HashMap::new();
        for id in person_ids_on_disk(lib).map_err(RebuildAttemptError::Other)? {
            match lib.load_person(&id) {
                Ok(person) => {
                    write_person(&t, &person).map_err(map_rebuild_sqlite)?;
                    people_names
                        .insert(person.id.clone(), (person.name.clone(), fold(&person.name)));
                    report.people += 1;
                }
                Err(e) => {
                    report.skipped.push(SkippedFile {
                        path: lib.person_dir(&id).join(paths::PERSON_MD),
                        error: e.to_string(),
                    });
                    unindexed.insert(&IndexItem::Person(id));
                }
            }
        }

        match manual_actions::load_resolved(lib) {
            Ok(items) => write_manual_actions(&t, &items).map_err(map_rebuild_sqlite)?,
            Err(error) => {
                unindexed.manual_actions = true;
                report.skipped.push(SkippedFile {
                    path: lib.root().join(paths::ACTIONS_JSON),
                    error: error.to_string(),
                });
            }
        }
        let mut seen = HashSet::new();
        let before_scan = report.skipped.len();
        let dirs = if review_backfill {
            lib.list_meeting_dirs()
                .map_err(RebuildAttemptError::Other)?
        } else {
            scan_indexable_folders(lib, &mut report.skipped).map_err(RebuildAttemptError::Other)?
        };
        unindexed.rebuild = report.skipped.len() > before_scan;

        // Drop non-PK secondary indexes on meeting-derived tables before bulk
        // inserts and recreate them bottom-up inside this same transaction.
        schema::drop_bulk_indexes_raw(&t).map_err(map_rebuild_sqlite)?;

        let workers = if dirs.len() >= 16 {
            std::thread::available_parallelism()
                .map_or(1, |n| n.get())
                .clamp(1, 4)
        } else {
            1
        };
        const BATCH_SIZE: usize = 32;
        for batch in dirs.chunks(BATCH_SIZE) {
            let prepared: Vec<Result<PreparedBulkMeeting>> = if workers <= 1 {
                batch
                    .iter()
                    .map(|dir| prepare_bulk_meeting(lib, dir))
                    .collect()
            } else {
                let sub_size = batch.len().div_ceil(workers);
                let subs: Vec<&[PathBuf]> = batch.chunks(sub_size).collect();
                let mut slots: Vec<(Vec<Result<PreparedBulkMeeting>>, usize)> =
                    (0..subs.len()).map(|_| (Vec::new(), 0)).collect();
                std::thread::scope(|s| {
                    for (sub, slot) in subs.into_iter().zip(&mut slots) {
                        s.spawn(move || {
                            #[cfg(any(test, all(debug_assertions, feature = "test-no-fsync")))]
                            let reads_before = crate::library::meeting_reads();
                            slot.0 = sub
                                .iter()
                                .map(|dir| prepare_bulk_meeting(lib, dir))
                                .collect();
                            #[cfg(any(test, all(debug_assertions, feature = "test-no-fsync")))]
                            {
                                slot.1 = crate::library::meeting_reads() - reads_before;
                            }
                        });
                    }
                });
                let mut flat = Vec::with_capacity(batch.len());
                for (items, _reads) in slots {
                    #[cfg(any(test, all(debug_assertions, feature = "test-no-fsync")))]
                    crate::library::add_meeting_reads(_reads);
                    flat.extend(items);
                }
                flat
            };
            for (dir, outcome) in batch.iter().zip(prepared) {
                let path = dir.join(paths::MEETING_JSON);
                let item = match outcome {
                    Ok(item) => item,
                    Err(e) => {
                        unindexed.rebuild = true;
                        report.skipped.push(SkippedFile {
                            path,
                            error: e.to_string(),
                        });
                        continue;
                    }
                };
                if !seen.insert(item.meeting.id.clone()) {
                    // A repair by ID would find only one of the folders.
                    unindexed.rebuild = true;
                    report.skipped.push(SkippedFile {
                        path,
                        error: format!("duplicate meeting ID {}", item.meeting.id),
                    });
                    continue;
                }
                let utterances = item.meeting.segments.len();
                report.windows += write_prepared_meeting_bulk(&t, &item, &people_names)?;
                report.meetings += 1;
                report.utterances += utterances;
            }
        }
        // Recreate all secondary indexes bottom-up and populate utterances_fts
        // in one ordered bulk pass inside the same atomic transaction.
        schema::create_bulk_indexes_raw(&t).map_err(map_rebuild_sqlite)?;
        t.execute(
            "INSERT INTO utterances_fts(rowid, text) SELECT id, text FROM utterances",
            [],
        )
        .map_err(map_rebuild_sqlite)?;
        if review_backfill && let Some(skipped) = report.skipped.first() {
            // Keep the existing keyword rows and revision together. The
            // schema still marks the backfill pending, so it can retry.
            t.rollback().map_err(map_rebuild_sqlite)?;
            return Err(RebuildAttemptError::Other(Error::Service {
                code: "index_upgrade_incomplete",
                message: format!(
                    "The index could not include {}. Check the file and retry.",
                    skipped.path.display()
                ),
            }));
        }
        // Listed before the marks that make the database complete and
        // current are committed: interrupted in between, the list still
        // names what was skipped (and an unreadable one still asks for a
        // rebuild).
        unindexed
            .record_skipped(lib.root())
            .map_err(RebuildAttemptError::Other)?;
        schema::clear_rebuild_required_raw(&t).map_err(map_rebuild_sqlite)?;
        if review_upgrade && !report.skipped.is_empty() {
            schema::mark_review_rebuild_required(&t).map_err(map_rebuild_sqlite)?;
        }
        schema::set_complete_raw(&t, true).map_err(map_rebuild_sqlite)?;
        t.commit().map_err(map_rebuild_sqlite)?;
        // Everything else was just read from the files: only what was
        // skipped stays pending.
        write_pending(lib.root(), &unindexed).map_err(RebuildAttemptError::Other)?;
        tx.index_forget_all();
        Ok(report)
    }

    /// Whether an existing index needs its Review evidence backfilled. This
    /// probe never upgrades the schema or creates an index for a new library.
    pub fn review_upgrade_pending(lib_root: &Path) -> Result<bool> {
        let _access = match admit_existing_shared(lib_root)? {
            ExistingIndexGuard::Missing | ExistingIndexGuard::OrphanedSidecars => return Ok(false),
            ExistingIndexGuard::Ready(guard) => guard,
        };
        let path = Self::path(lib_root);
        match open_reader_raw(&path).and_then(|conn| review_upgrade_pending_raw(&conn)) {
            Ok(pending) => Ok(pending),
            Err(e) if is_corrupt_sqlite(&e) => Ok(false),
            Err(e) => Err(db(e)),
        }
    }

    /// Upgrades the Review layout, backfilling from canonical files when it
    /// lacks evidence. Another client may have finished while we waited.
    pub fn upgrade_review_evidence(tx: &WriteTx<'_>) -> Result<()> {
        let pending = {
            let _access = match admit_existing_shared(tx.root())? {
                ExistingIndexGuard::Missing | ExistingIndexGuard::OrphanedSidecars => {
                    return Ok(());
                }
                ExistingIndexGuard::Ready(guard) => guard,
            };
            let path = Self::path(tx.root());
            match open_reader_raw(&path).and_then(|conn| review_upgrade_pending_raw(&conn)) {
                Ok(pending) => pending,
                Err(e) if is_corrupt_sqlite(&e) => return Ok(()),
                Err(e) => return Err(db(e)),
            }
        };
        if !pending {
            return Ok(());
        }
        Self::rebuild_from_files(tx, true)?;
        Ok(())
    }

    /// Give read requests a chance to backfill Review evidence. A busy or
    /// read-only library can still serve queries supported by its current index.
    pub fn try_upgrade_review_evidence(
        lib: &Library,
        check: impl Fn() -> Result<()>,
    ) -> Result<()> {
        check()?;
        if Self::review_upgrade_pending(lib.root())?
            && let Err(error) = lib
                .clone()
                .with_lock_wait(Duration::ZERO)
                .write_checked(&check, |tx| Self::upgrade_review_evidence(tx))
        {
            check()?;
            tracing::debug!(%error, "Review evidence upgrade deferred during read");
        }
        Ok(())
    }

    /// List people for CLI/MCP and report whether company and role may be
    /// missing. Only the optional backfill may upgrade the schema.
    pub fn read_people(
        lib: &Library,
        check: impl Fn() -> Result<()>,
    ) -> Result<(Vec<PersonSummary>, bool)> {
        check()?;
        if Self::path(lib.root()).is_file() && Self::health(lib.root())?.backfill.people_crm {
            if let Err(error) = Self::backfill_for_people_read(lib, &check) {
                tracing::debug!(%error, "People CRM backfill deferred during read");
            }
            check()?;
        }
        let index = Self::open_unmigrated(lib.root())?;
        // Backfill moves skipped profiles from the SQLite mark to pending.json.
        // Repair can then clear the file while this reader still sees older rows.
        // Check both in order before the snapshot and again inside it.
        let incomplete = || -> Result<bool> {
            if index.version < schema::PERSON_CRM_VERSION
                || schema::has_mark(&index.conn, schema::PEOPLE_CRM_BACKFILL)?
            {
                return Ok(true);
            }
            // A rebuild covers subsequent writes without recording each ID.
            let pending = read_pending(lib.root())?;
            Ok(pending.rebuild || !pending.people.is_empty())
        };
        let before = incomplete()?;
        index.read_snapshot_without_vectors(|| {
            let pending = before || incomplete()?;
            Ok((index.list_people()?, pending))
        })
    }

    fn backfill_for_people_read(lib: &Library, check: impl Fn() -> Result<()>) -> Result<()> {
        // A normal library write also recovers interrupted merges and migrates
        // ledgers. A read must neither do that work nor index a half-published transcript merge.
        let _guard = crate::lock::LibraryLock::acquire(lib.root(), Duration::ZERO)?;
        check()?;
        let health = Self::health(lib.root())?;
        if Library::transcript_merge_pending(lib.root())? || !health.backfill.people_crm {
            return Ok(());
        }
        let mut index = Self::open(lib.root())?;
        // A listed profile may have a name that search doesn't know yet. Only
        // the repair updates both.
        backfill_people_crm_rows(
            lib,
            &mut index,
            &health.people,
            &mut RepairReport::default(),
        )
    }

    /// Whether the index is current with the library files and answers
    /// searches, and what must be repaired when it is not. Reads only and
    /// takes no library writer lock: a missing database is never created,
    /// and an existing one is neither upgraded nor written (when a database
    /// exists it acquires the shared `.index/.access.lock` guard, which may
    /// create that lock file, to coordinate with corrupt-index recovery).
    /// Without a database it looks for an indexable meeting folder or person
    /// (no file is read); with one it reads only its layout marks. Typed
    /// SQLite corruption (`SQLITE_NOTADB` / `SQLITE_CORRUPT`) and missing or
    /// zero-byte main databases with orphaned sidecars report `corrupt`;
    /// permission, active rollback-journal, and I/O failures stay errors.
    ///
    /// - `database`: missing (with files to index), incomplete, of another
    ///   or an older layout, or upgraded in place and not rebuilt since all
    ///   ask for a full rebuild; ready, or not needed for a library with
    ///   nothing to index, do not.
    /// - `meetings`, `people`: listed in `.index/pending.json` because a
    ///   write changed their files without (yet) updating the index, or a
    ///   rebuild could not read a person.
    /// - `rebuild`: the database asks for it, the list is unreadable, or a
    ///   rebuild skipped a meeting folder.
    pub fn health(lib_root: &Path) -> Result<IndexHealth> {
        // Skipped inputs are recorded before a rebuild publishes a ready database.
        // Never combine that new database with an older empty repair list.
        let (database, detected_backfill) = database_state(lib_root)?;
        let pending = read_pending(lib_root)?;
        let rebuild = pending.rebuild || database.needs_rebuild();
        let backfill = if rebuild {
            schema::PendingBackfill::default()
        } else {
            detected_backfill
        };
        Ok(IndexHealth {
            database,
            rebuild,
            meetings: pending.meetings,
            people: pending.people,
            manual_actions: pending.manual_actions,
            unreadable_folders: Vec::new(),
            backfill,
            manually_removed: BTreeSet::new(),
        })
    }

    /// Also includes manual folder removals relevant to the selected profile.
    pub fn health_for(lib: &Library) -> Result<IndexHealth> {
        let mut health = Self::health(lib.root())?;
        if health.database == IndexDatabase::Ready && !health.rebuild {
            health.manually_removed =
                manually_removed_meetings(lib, &mut health.unreadable_folders)?;
            health
                .meetings
                .extend(health.manually_removed.iter().cloned());
        }
        Ok(health)
    }

    pub fn repair_scope(lib: &Library) -> Result<IndexRepairScope> {
        let mut health = Self::health_for(lib)?;
        if health.needs_meeting_backfill() {
            // Include their files in the same digest and narrowing checks as
            // pending meeting repairs, without double-counting.
            for (id, _) in Self::open_unmigrated(lib.root())?.backfill_rows(usize::MAX)? {
                health.meetings.insert(MeetingId::parse(&id)?);
            }
        }
        let lookup = (!health.rebuild && !health.meetings.is_empty())
            .then(|| lib.meeting_lookup_for_repair(&mut Vec::new()))
            .transpose()?;
        let (people, meetings) = if health.rebuild {
            let dirs = if Self::review_upgrade_pending(lib.root())? {
                lib.list_meeting_dirs()?
            } else {
                scan_indexable_folders(lib, &mut Vec::new())?
            };
            (person_ids_on_disk(lib)?, dirs)
        } else {
            let mut people = health.people.clone();
            if health.backfill.people_crm {
                people.extend(person_ids_on_disk(lib)?);
            }
            let dirs = lookup
                .iter()
                .flat_map(|lookup| {
                    health
                        .meetings
                        .iter()
                        .flat_map(|id| lookup.candidate_dirs(id).map(Path::to_owned))
                })
                .collect();
            (people.into_iter().collect(), dirs)
        };
        let files = people
            .into_iter()
            .map(|id| lib.person_dir(&id).join(paths::PERSON_MD))
            .chain(
                meetings
                    .into_iter()
                    .map(|dir| dir.join(paths::MEETING_JSON)),
            )
            .chain(
                (health.rebuild || health.needs_manual_actions())
                    .then(|| lib.root().join(paths::ACTIONS_JSON)),
            )
            .map(|path| {
                // Unreadable inputs are already left pending by repair.
                let revision = std::fs::read(&path)
                    .ok()
                    .map(|bytes| crate::schema::sha256_hex(&bytes));
                (path, revision)
            })
            .collect();
        let mut skipped_meetings = BTreeSet::new();
        if let Some(lookup) = lookup {
            for id in &health.meetings {
                match lookup.find_without_segments(id) {
                    Ok(_) | Err(Error::NotFound(_)) => {}
                    Err(_) => {
                        skipped_meetings.insert(id.clone());
                    }
                }
            }
        }
        Ok(IndexRepairScope {
            health,
            skipped_meetings,
            files,
            people_dir: lib.people_dir(),
        })
    }

    /// The next meetings (ID and folder) of a [`Self::backfill_meetings`].
    fn backfill_rows(&self, limit: usize) -> Result<Vec<(String, String)>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, dir FROM meetings
                 WHERE id > coalesce((SELECT value FROM meta WHERE key = ?1), '')
                 ORDER BY id LIMIT ?2",
            )
            .map_err(db)?;
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        stmt.query_map(params![schema::MEETINGS_BACKFILL, limit], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .map_err(db)?
        .collect::<rusqlite::Result<_>>()
        .map_err(db)
    }

    /// Indexes again, from their files, the next `limit` meetings that an
    /// older layout wrote, and returns how many it could. Each call is one
    /// commit that also remembers how far it got, so the caller can let the
    /// library go in between and an interruption costs one call. A meeting it
    /// cannot read keeps its rows and is listed for [`Self::repair_pending`],
    /// which also takes the ones listed before.
    pub fn backfill_meetings(tx: &WriteTx<'_>, limit: usize) -> Result<usize> {
        let lib = tx.library();
        if limit == 0 || !Self::health(lib.root())?.needs_meeting_backfill() {
            return Ok(0);
        }
        #[cfg(test)]
        meanwhile();
        let mut index = Self::open(lib.root())?;
        let next = index.backfill_rows(limit)?;
        let listed = read_pending(lib.root())?.meetings;
        let mut unread = PendingRepair::default();
        let mut indexed = 0;
        let t = index.write_tx()?;
        for (id, dir) in &next {
            if listed.contains(id.as_str()) {
                continue;
            }
            match lib.load_meeting_without_words_at(&lib.root().join(dir)) {
                Ok(meeting) if meeting.id.as_str() == id => {
                    write_meeting(&t, &meeting, dir)?;
                    indexed += 1;
                }
                _ => unread.insert(&IndexItem::Meeting(MeetingId::parse(id)?)),
            }
        }
        match next.last() {
            Some((last, _)) if next.len() == limit => {
                t.execute(
                    "UPDATE meta SET value = ?2 WHERE key = ?1",
                    [schema::MEETINGS_BACKFILL, last],
                )
                .map_err(db)?;
            }
            _ => schema::clear_backfill(&t, schema::MEETINGS_BACKFILL)?,
        }
        schema::bump_revision(&t)?;
        // Readers need the unread IDs before SQLite moves the mark past them.
        unread.record_skipped(lib.root())?;
        t.commit().map_err(db)?;
        Ok(indexed)
    }

    /// Every step of [`Self::backfill_meetings`], `limit` meetings each. A
    /// recording or an edit that waits for the library goes before the next.
    pub fn backfill_in_turns(lib: &Library, limit: usize) -> Result<()> {
        while limit > 0 && Self::health(lib.root())?.needs_meeting_backfill() {
            lib.write_batch_turn(|tx| Self::backfill_meetings(tx, limit))?;
        }
        Ok(())
    }

    /// Known meetings whose canonical writes still need index repair.
    pub fn pending_review_meetings(lib_root: &Path) -> Result<BTreeSet<MeetingId>> {
        Ok(read_pending(lib_root)?.meetings)
    }

    /// Pending repair state for review queries, including whether a full
    /// rebuild is required (in which case every meeting must be treated as
    /// potentially stale in SQLite).
    pub fn pending_review_state(lib_root: &Path) -> Result<PendingReviewState> {
        let pending = read_pending(lib_root)?;
        Ok(PendingReviewState {
            rebuild: pending.rebuild,
            meetings: pending.meetings,
            people: pending.people,
        })
    }

    /// Makes the index current as [`Index::health`] reads it under the
    /// lock: rebuilds the whole index when it asks for that (a deleted or
    /// recreated incomplete database included; afterwards only what the
    /// rebuild skipped stays listed), else re-indexes what is listed from
    /// the library files: people first (meetings name them), then meetings,
    /// whose `meeting.md` and template files are written again first;
    /// a listed item whose files are gone loses its rows. Items whose files
    /// cannot be read stay listed and are reported. Nothing to do when it
    /// is current.
    pub fn repair_pending(tx: &mut WriteTx<'_>) -> Result<RepairReport> {
        let lib = tx.library().clone();
        let root = lib.root();
        let mut health = Self::health_for(&lib)?;
        let mut report = RepairReport::default();
        if !health.needs_maintenance() {
            return Ok(report);
        }
        if health.rebuild {
            report.rebuilt = Some(Self::rebuild_from_files(
                tx,
                Self::review_upgrade_pending(root)?,
            )?);
            return Ok(report);
        }
        if health.needs_meeting_backfill() {
            report.meetings = Self::backfill_meetings(tx, usize::MAX)?;
            // What it could not read is listed now.
            health = Self::health_for(&lib)?;
        }
        let mut unfinished = tx.finish_listed_saves(&health.meetings);
        let mut branch_errors = Vec::new();
        let lookup = (!health.meetings.is_empty())
            .then(|| lib.meeting_lookup_for_repair(&mut branch_errors))
            .transpose()?;
        let complete_scan = branch_errors.is_empty();
        let refresh_actions = health.needs_manual_actions();
        report.skipped = if lookup.is_some() {
            branch_errors
                .into_iter()
                .map(|error| skipped_folder(root, error))
                .collect()
        } else {
            health.unreadable_folders
        };
        let mut index = Self::open(root)?;
        let mut repaired = BTreeSet::new();
        let mut retired = BTreeSet::new();
        let mut loaded_people = Vec::new();
        for id in &health.people {
            match lib.load_person(id) {
                Ok(person) => {
                    loaded_people.push(person);
                }
                Err(Error::NotFound(_)) => {
                    index.remove_person(tx, id)?;
                    report.removed += 1;
                    repaired.insert(IndexItem::Person(id.clone()));
                }
                Err(e) => {
                    report.skipped.push(SkippedFile {
                        path: lib.person_dir(id).join(paths::PERSON_MD),
                        error: e.to_string(),
                    });
                }
            }
        }
        if !loaded_people.is_empty() {
            index.upsert_people(tx, &loaded_people)?;
            report.people += loaded_people.len();
            for person in &loaded_people {
                repaired.insert(IndexItem::Person(person.id.clone()));
            }
        }
        if health.backfill.people_crm {
            backfill_people_crm_rows(&lib, &mut index, &health.people, &mut report)?;
        }
        if refresh_actions {
            match manual_actions::load_resolved(&lib) {
                Ok(items) => {
                    index.replace_manual_actions(&items)?;
                    repaired.insert(IndexItem::ManualActions);
                    report.manual_actions = true;
                }
                Err(error) => report.skipped.push(SkippedFile {
                    path: root.join(paths::ACTIONS_JSON),
                    error: error.to_string(),
                }),
            }
        }
        let meetings = health
            .meetings
            .iter()
            .filter_map(|id| Some((id, lookup.as_ref()?.find_without_words(id))));
        for (id, result) in meetings {
            match result {
                Ok((dir, meeting)) => {
                    index.upsert_meeting_at(tx, &meeting, &dir)?;
                    report.meetings += 1;
                    if let Some(file) = unfinished.remove(id) {
                        report.skipped.push(file);
                        continue;
                    }
                }
                Err(Error::NotFound(_)) if complete_scan => {
                    // Index repair updates only the index; readable playback
                    // copies go through normal cache sweep and learned voice
                    // samples stay in People.
                    index.remove_meeting(tx, id)?;
                    if health.manually_removed.contains(id) {
                        retired.insert(id.clone());
                    }
                    report.removed += 1;
                }
                Err(Error::NotFound(_)) => continue,
                Err(e) => {
                    report.skipped.push(SkippedFile {
                        path: root.join(id.as_str()),
                        error: e.to_string(),
                    });
                    continue;
                }
            }
            repaired.insert(IndexItem::Meeting(id.clone()));
        }
        clear_pending(root, &repaired)?;
        tx.index_forget(&repaired);
        if !retired.is_empty() {
            let (eligible, retained) = manual_playback(tx.library(), &retired);
            let mut words = "Updated the search index for the removed meeting folder. Learned voice samples stay in People.".to_owned();
            if eligible {
                words.push_str(" BroScribe checks for the missing folder at startup. If it stays gone, eligible playback copies are removed at a startup at least a day after the first check.");
            }
            crate::activity::CleanupReceipt::ManualFolder.publish(
                tx.library(),
                words,
                &retained,
            )?;
            crate::cleanup::retire_manually_removed(tx, &retired)?;
        }
        Ok(report)
    }

    /// Replaces every row of the meeting (speakers, tags, participants,
    /// windows, utterances, FTS) in one transaction. Windows, utterances
    /// and their full-text rows are kept as they are when the transcript
    /// rows they would be rewritten with are identical (a change of title,
    /// tags, participants or enrichment only).
    pub fn upsert_meeting(&mut self, tx: &WriteTx<'_>, meeting: &Meeting) -> Result<()> {
        self.upsert_meeting_at(tx, meeting, &meeting_dir(tx, meeting)?)
    }

    /// Upserts multiple already-published meetings in one SQLite write
    /// transaction and marks all of them synced only after commit.
    pub(crate) fn upsert_meetings_batch(
        &mut self,
        tx: &WriteTx<'_>,
        meetings: &[Meeting],
    ) -> Result<()> {
        if meetings.is_empty() {
            return Ok(());
        }
        let dirs: Vec<String> = meetings
            .iter()
            .map(|m| Ok(rel_dir(tx.library(), &meeting_dir(tx, m)?)))
            .collect::<Result<_>>()?;
        let t = self.write_tx()?;
        for (meeting, dir) in meetings.iter().zip(&dirs) {
            write_meeting(&t, meeting, dir)?;
        }
        schema::bump_revision(&t)?;
        t.commit().map_err(db)?;
        for meeting in meetings {
            tx.index_synced(&IndexItem::Meeting(meeting.id.clone()));
        }
        Ok(())
    }

    /// Upserts `meeting`'s rows from `dir` and clears its pending-repair
    /// entry without repairing unrelated library folders. When it is listed,
    /// its `meeting.md` and template files are written again first.
    pub fn repair_meeting(tx: &WriteTx<'_>, meeting: &Meeting, dir: &Path) -> Result<()> {
        if read_pending(tx.root())?.meetings.contains(&meeting.id) {
            tx.finish_listed_save(&meeting.id)?;
        }
        let mut index = Self::open(tx.root())?;
        index.upsert_meeting_at(tx, meeting, dir)?;
        let one = BTreeSet::from([IndexItem::Meeting(meeting.id.clone())]);
        clear_pending(tx.root(), &one)?;
        tx.index_forget(&one);
        Ok(())
    }

    fn upsert_meeting_at(&mut self, tx: &WriteTx<'_>, meeting: &Meeting, dir: &Path) -> Result<()> {
        let dir = rel_dir(tx.library(), dir);
        let t = self.write_tx()?;
        write_meeting(&t, meeting, &dir)?;
        schema::bump_revision(&t)?;
        t.commit().map_err(db)?;
        tx.index_synced(&IndexItem::Meeting(meeting.id.clone()));
        Ok(())
    }

    /// Removes the meeting's rows; `false` when it was not indexed.
    pub fn remove_meeting(&mut self, tx: &WriteTx<'_>, id: &MeetingId) -> Result<bool> {
        let t = self.write_tx()?;
        let removed = delete_meeting_rows(&t, id.as_str())?;
        schema::bump_revision(&t)?;
        t.commit().map_err(db)?;
        tx.index_synced(&IndexItem::Meeting(id.clone()));
        Ok(removed)
    }

    /// Drops text-vector cache entries no search window uses any more (after
    /// a meeting was removed); returns how many went.
    pub fn prune_vectors(&mut self, tx: &WriteTx<'_>) -> Result<usize> {
        if self.read_only {
            return Err(Error::InvalidInput("the index was opened read-only".into()));
        }
        prune_vectors_for(tx)
    }

    /// Replaces the person's rows and refreshes the meetings that mention them.
    pub fn upsert_person(&mut self, tx: &WriteTx<'_>, person: &Person) -> Result<()> {
        self.upsert_people(tx, std::slice::from_ref(person))
    }

    /// Replaces every person's rows and refreshes affected meetings in a single
    /// write transaction (avoids N separate SQLite commits during bulk imports).
    fn upsert_people(&mut self, tx: &WriteTx<'_>, people: &[Person]) -> Result<()> {
        self.upsert_people_inner(tx, people, false)
    }

    /// Batched person indexing for records just persisted by
    /// [`WriteTx::save_people_batch_returning`]: reuses their finalized
    /// `hue` directly instead of re-reading every `person.md` from disk.
    pub fn upsert_saved_people(&mut self, tx: &WriteTx<'_>, people: &[Person]) -> Result<()> {
        self.upsert_people_inner(tx, people, true)
    }

    fn upsert_people_inner(
        &mut self,
        tx: &WriteTx<'_>,
        people: &[Person],
        trust_present_hue: bool,
    ) -> Result<()> {
        if people.is_empty() {
            return Ok(());
        }
        // The hue is the one the person's file keeps (it never changes), so
        // an incremental update indexes what a rebuild would.
        let normalized: Vec<Person> = people
            .iter()
            .map(|person| {
                let mut person = person.clone();
                if !(trust_present_hue && person.hue.is_some())
                    && let Ok(stored) = tx.library().load_person(&person.id)
                {
                    person.hue = Some(stored.hue());
                }
                person
            })
            .collect();
        let t = self.write_tx()?;
        let mut fts_changed = Vec::new();
        {
            let mut existing_stmt = t
                .prepare_cached("SELECT name, is_self FROM people WHERE id = ?1")
                .map_err(db)?;
            for person in &normalized {
                let prev: Option<(String, bool)> = existing_stmt
                    .query_row([person.id.as_str()], |r| Ok((r.get(0)?, r.get(1)?)))
                    .optional()
                    .map_err(db)?;
                let display_changed = match prev {
                    Some((old_name, old_self)) => {
                        old_name != person.name || old_self != person.is_self
                    }
                    // A person not yet in `people` may already be referenced by
                    // meetings (e.g. during repair or restore): refresh their FTS.
                    None => true,
                };
                write_person(&t, person).map_err(db)?;
                if display_changed {
                    fts_changed.push(person.id.as_str());
                }
            }
        }
        refresh_people_meetings(&t, &fts_changed)?;
        schema::bump_revision(&t)?;
        t.commit().map_err(db)?;
        for person in &normalized {
            tx.index_synced(&IndexItem::Person(person.id.clone()));
        }
        Ok(())
    }

    /// Removes the person's rows; their numbered voices then show as `Voice N`, as
    /// `meeting.md` does for unknown people. `false` when not indexed.
    pub fn remove_person(&mut self, tx: &WriteTx<'_>, id: &PersonId) -> Result<bool> {
        let t = self.write_tx()?;
        let removed = delete_person_rows(&t, id.as_str()).map_err(db)?;
        refresh_person_meetings(&t, id.as_str())?;
        schema::bump_revision(&t)?;
        t.commit().map_err(db)?;
        tx.index_synced(&IndexItem::Person(id.clone()));
        Ok(removed)
    }

    /// Runs `f` inside one read transaction, so every statement it runs
    /// sees the same snapshot even while a writer commits; inside a
    /// transaction already open on this connection `f` simply runs in it.
    /// Ensures the read-only vector cache is attached before opening the
    /// transaction so vector queries inside `f` behave consistently.
    pub fn read_snapshot<T>(&self, f: impl FnOnce() -> Result<T>) -> Result<T> {
        if self.read_only && self.conn.is_autocommit() {
            let _ = self.ensure_vectors();
        }
        self.read_snapshot_without_vectors(f)
    }

    /// [`Self::read_snapshot`] for reads without a semantic query: never
    /// touches `vectors.sqlite`.
    pub fn read_snapshot_without_vectors<T>(&self, f: impl FnOnce() -> Result<T>) -> Result<T> {
        if !self.conn.is_autocommit() {
            return f();
        }
        let snapshot = self.conn.unchecked_transaction().map_err(db)?;
        let out = f()?;
        snapshot.commit().map_err(db)?;
        Ok(out)
    }

    fn write_tx(&mut self) -> Result<rusqlite::Transaction<'_>> {
        if self.read_only {
            return Err(Error::InvalidInput("the index was opened read-only".into()));
        }
        self.conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db)
    }
}

/// Prunes stale entries from `.index/vectors.sqlite` using an in-SQLite
/// read-only anti-join against the index's `windows_text` covering index.
/// Skips absent, zero-byte, empty, or corrupt caches without initializing
/// them so the first accepted embedding batch chooses the right page size.
fn prune_vectors_for(tx: &WriteTx<'_>) -> Result<usize> {
    let Some(mut cache) = VectorCache::open_if_initialized(tx.root())? else {
        return Ok(0);
    };
    let index_path = Index::path(tx.root());
    cache.prune_against_index(tx, &index_path)
}

/// Maps a SQLite error to a BroScribe error (`library_busy` on lock timeout).
fn db(e: rusqlite::Error) -> Error {
    match e.sqlite_error_code() {
        Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked) => {
            Error::LibraryBusy(format!("search index ({e})"))
        }
        _ => Error::Internal(format!("index: {e}")),
    }
}

fn missing_index() -> Error {
    Error::NotFound("search index (run `broscribe index rebuild`)".into())
}

fn check_version(v: u32) -> Result<()> {
    if v == INDEX_SCHEMA_VERSION {
        Ok(())
    } else {
        Err(Error::Schema(format!(
            "index schema version {v} differs from {INDEX_SCHEMA_VERSION}; \
             run `broscribe index rebuild`"
        )))
    }
}

const WAL_JOURNAL_SIZE_LIMIT: i64 = 16 * 1024 * 1024;

/// Upgrades a migratable index (`kept`, its stored version) in place in an
/// IMMEDIATE transaction (re-checking the version inside it: another
/// connection may have upgraded it meanwhile) and returns the version now
/// readable. When the database cannot be written (read-only file or
/// connection, or a writer holding it past the busy timeout) the stored
/// version is kept.
fn migrate_if_writable(conn: &mut Connection, kept: u32) -> Result<u32> {
    let cannot_write = |e: &rusqlite::Error| {
        matches!(
            e.sqlite_error_code(),
            Some(ErrorCode::ReadOnly | ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
        )
    };
    let _ = conn.execute_batch(&format!(
        "PRAGMA journal_size_limit = {WAL_JOURNAL_SIZE_LIMIT};"
    ));
    let tx = match conn.transaction_with_behavior(TransactionBehavior::Immediate) {
        Ok(tx) => tx,
        Err(e) if cannot_write(&e) => return Ok(kept),
        Err(e) => return Err(db(e)),
    };
    // Dropping `tx` on an early return rolls the upgrade back.
    let version = match schema::stored_version(&tx)? {
        None => return Err(missing_index()),
        Some(v) if schema::is_migratable(v) => match schema::migrate(&tx, v) {
            Ok(()) => INDEX_SCHEMA_VERSION,
            Err(e) if cannot_write(&e) => return Ok(kept),
            Err(e) => return Err(db(e)),
        },
        Some(v) => {
            check_version(v)?;
            v
        }
    };
    match tx.commit() {
        Ok(()) => Ok(version),
        Err(e) if cannot_write(&e) => Ok(kept),
        Err(e) => Err(db(e)),
    }
}

/// Attaches the vector cache read-only as schema `vec` when it exists and
/// holds the expected layout; `false` (nothing attached) otherwise, so a
/// missing or unreadable cache only disables semantic search.
fn attach_vectors(conn: &Connection, lib_root: &Path) -> bool {
    let path = VectorCache::path(lib_root);
    if !path.is_file() {
        return false;
    }
    if conn
        .execute("ATTACH DATABASE ?1 AS vec", [vectors::readonly_uri(&path)])
        .is_err()
    {
        return false;
    }
    let version: rusqlite::Result<String> = conn.query_row(
        "SELECT value FROM vec.meta WHERE key = 'schema_version'",
        [],
        |r| r.get(0),
    );
    let tables: rusqlite::Result<i64> = conn.query_row(
        "SELECT count(*) FROM vec.sqlite_master WHERE type = 'table' AND name = 'vectors'",
        [],
        |r| r.get(0),
    );
    let ok = version.is_ok_and(|v| vectors::is_readable_schema_version(&v))
        && tables.is_ok_and(|n| n == 1);
    if !ok {
        let _ = conn.execute_batch("DETACH DATABASE vec");
    }
    ok
}

/// A connection to the existing database at `path` for readers: read-write
/// without CREATE (a plain read-only connection cannot always attach to a
/// WAL database whose `-shm` or `-wal` file is missing; callers set
/// `query_only` once done upgrading). URI names are enabled for the
/// read-only `ATTACH` of the vector cache only. A read-only snapshot may
/// require opening with SQLite's read-only flag as well.
fn open_reader_raw(path: &Path) -> rusqlite::Result<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_NO_MUTEX | OpenFlags::SQLITE_OPEN_URI;
    let conn = Connection::open_with_flags(path, flags | OpenFlags::SQLITE_OPEN_READ_WRITE)
        .or_else(|_| Connection::open_with_flags(path, flags | OpenFlags::SQLITE_OPEN_READ_ONLY))?;
    conn.busy_timeout(BUSY_TIMEOUT)?;
    // Short-lived read connections use a 16 MiB page cache so concurrent UI
    // background queries don't each allocate 64 MiB private heap caches.
    conn.execute_batch("PRAGMA cache_size = -16384; PRAGMA temp_store = MEMORY;")?;
    // Closing the last connection would otherwise checkpoint the WAL into
    // the database and delete the `-wal` file: file changes the library
    // watcher reports as index changes, which make views read again.
    // Writers checkpoint when they close.
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
    schema::register_has_text(&conn)?;
    Ok(conn)
}

fn open_reader(path: &Path) -> Result<Connection> {
    open_reader_raw(path).map_err(db)
}

// Read-only inspection of the removed meetings' own cache ledgers for Copy
// details. Never touches voiceprints or deletes files.
fn manual_playback(
    lib: &Library,
    retired: &BTreeSet<MeetingId>,
) -> (bool, Vec<crate::cleanup::LeftItem>) {
    let Some(cache) = lib.playback_cache_root.as_deref() else {
        return (false, Vec::new());
    };
    let store = crate::ledger::Store::cache(cache, lib.root());
    let peer_playback = store.peer_playback_paths();
    let mut eligible = false;
    let mut left = Vec::new();
    for id in retired {
        let owner = crate::ledger::Owner::Meeting(id.clone());
        let own = store.file(&owner);
        let listed = match store.read(&owner) {
            Ok(Some(listed)) if !store.awaiting_repair(&own) => listed,
            Ok(None) if !store.awaiting_repair(&own) => continue,
            _ => {
                left.push(crate::cleanup::LeftItem {
                    path: own,
                    reason: crate::cleanup::Left::UnreadableLedger,
                });
                continue;
            }
        };
        for entry in &listed.entries {
            if entry.kind != crate::ledger::Kind::PlaybackCache {
                continue;
            }
            match store.playback_sweep_entry(&listed, entry, &peer_playback) {
                crate::ledger::PlaybackSweepEntry::Eligible => eligible = true,
                crate::ledger::PlaybackSweepEntry::Missing => {}
                crate::ledger::PlaybackSweepEntry::Keep(reason) => {
                    left.push(crate::cleanup::LeftItem {
                        path: store.resolve(entry),
                        reason,
                    });
                }
            }
        }
    }
    (eligible, left)
}

// Keep the cleanup request and its ledger evidence. Reconcile only the
// index when a person removes a meeting folder while a repair is pending.
fn manually_removed_meetings(
    lib: &Library,
    unreadable: &mut Vec<SkippedFile>,
) -> Result<BTreeSet<MeetingId>> {
    let root = lib.root();
    let ids: BTreeSet<_> = crate::cleanup::pending_entries(root)
        .unwrap_or_default()
        .iter()
        .filter(|entry| entry.check_profile(lib).is_ok())
        .filter_map(|entry| entry.ledger_repair_meeting_in(root).cloned())
        .collect();
    if ids.is_empty() {
        return Ok(ids);
    }
    let path = Index::path(root);
    let _access = match admit_existing_shared(root)? {
        ExistingIndexGuard::Missing => return Err(missing_index()),
        ExistingIndexGuard::OrphanedSidecars => {
            return Err(Error::Internal(
                "index: damaged search index with orphaned sidecars; run `broscribe index rebuild`"
                    .into(),
            ));
        }
        ExistingIndexGuard::Ready(guard) => guard,
    };
    let conn = open_reader(&path)?;
    let mut indexed = conn
        .prepare("SELECT dir FROM meetings WHERE id = ?1")
        .map_err(db)?;
    let mut removed = BTreeSet::new();
    let mut folders = None;
    for id in ids {
        let dir: Option<String> = indexed
            .query_row([id.as_str()], |row| row.get(0))
            .optional()
            .map_err(db)?;
        if dir.is_none_or(|dir| matches!(crate::cleanup::present(&root.join(dir)), Ok(false))) {
            if folders.is_none() {
                let mut skipped = Vec::new();
                folders = Some(lib.scan_meeting_folders(&mut skipped)?);
                unreadable.extend(skipped.into_iter().map(|error| skipped_folder(root, error)));
                // A missing indexed path may have been moved into an unreadable branch.
                if !unreadable.is_empty() {
                    break;
                }
            }
            if !folders
                .iter()
                .flatten()
                .any(|dir| crate::lifecycle::meeting_id_of_folder(dir).as_ref() == Some(&id))
            {
                removed.insert(id);
            }
        }
    }
    Ok(removed)
}

pub(super) struct CorruptProbe {
    error: rusqlite::Error,
    page_size: Option<u32>,
    sidecars: [Option<crate::cleanup::FileIdentity>; 2],
}

pub(super) enum RebuildAttemptError {
    Corrupt(Box<CorruptProbe>),
    Other(Error),
}

impl RebuildAttemptError {
    pub(super) fn into_error(self) -> Error {
        match self {
            Self::Corrupt(probe) => db(probe.error),
            Self::Other(e) => e,
        }
    }
}

impl From<rusqlite::Error> for RebuildAttemptError {
    fn from(e: rusqlite::Error) -> Self {
        map_rebuild_sqlite(e)
    }
}

impl From<Error> for RebuildAttemptError {
    fn from(e: Error) -> Self {
        Self::Other(e)
    }
}

fn is_corrupt_sqlite(e: &rusqlite::Error) -> bool {
    matches!(
        e.sqlite_error_code(),
        Some(ErrorCode::NotADatabase | ErrorCode::DatabaseCorrupt)
    )
}

fn map_rebuild_sqlite(e: rusqlite::Error) -> RebuildAttemptError {
    if is_corrupt_sqlite(&e) {
        RebuildAttemptError::Corrupt(Box::new(CorruptProbe {
            error: e,
            page_size: None,
            sidecars: [None, None],
        }))
    } else {
        RebuildAttemptError::Other(db(e))
    }
}

fn index_db_files(db_path: &Path) -> [PathBuf; 4] {
    let mut wal = db_path.as_os_str().to_os_string();
    wal.push("-wal");
    let mut shm = db_path.as_os_str().to_os_string();
    shm.push("-shm");
    let mut journal = db_path.as_os_str().to_os_string();
    journal.push("-journal");
    [
        db_path.to_owned(),
        PathBuf::from(wal),
        PathBuf::from(shm),
        PathBuf::from(journal),
    ]
}

struct VerifiedIndexPaths {
    store: crate::cleanup::StoreRoot,
    /// `[broscribe.sqlite, -wal, -shm, -journal]`
    identities: [Option<crate::cleanup::FileIdentity>; 4],
    /// Metadata byte lengths matching `identities`.
    lens: [Option<u64>; 4],
}

impl VerifiedIndexPaths {
    fn main_missing_or_empty(&self) -> bool {
        self.identities[0].is_none() || self.lens[0] == Some(0)
    }

    fn has_nonempty_journal(&self) -> bool {
        self.identities[3].is_some() && self.lens[3].is_some_and(|n| n > 0)
    }

    fn check_nonempty_journal_with_missing_or_empty_main(&self, lib_root: &Path) -> Result<()> {
        if self.main_missing_or_empty() && self.has_nonempty_journal() {
            return Err(crate::cleanup::unproven(
                &Index::path(lib_root),
                "has an active rollback journal and cannot be opened safely without manual recovery",
            ));
        }
        Ok(())
    }

    /// True when `-wal`, `-shm`, or a proven cold 0-byte `-journal` exists
    /// while `broscribe.sqlite` is either absent or zero-length (and no
    /// non-empty rollback journal is present). In these states SQLite's pager
    /// would either delete `-wal` on the first read under shared access or
    /// fail a read-only preflight on the missing main file.
    fn has_orphaned_sidecars(&self) -> bool {
        let has_wal_or_shm = self.identities[1].is_some() || self.identities[2].is_some();
        let has_empty_journal = self.identities[3].is_some() && self.lens[3] == Some(0);
        self.main_missing_or_empty()
            && !self.has_nonempty_journal()
            && (has_wal_or_shm || has_empty_journal)
    }
}

fn verify_regular_index_paths(lib_root: &Path) -> Result<Option<VerifiedIndexPaths>> {
    let Some(store) = crate::cleanup::StoreRoot::open(lib_root)? else {
        return Ok(None);
    };
    let db_path = Index::path(lib_root);
    let files = index_db_files(&db_path);
    let main = store.regular_file_info(&files[0])?;
    let wal = store.regular_file_info(&files[1])?;
    let shm = store.regular_file_info(&files[2])?;
    let journal = store.regular_file_info(&files[3])?;
    Ok(Some(VerifiedIndexPaths {
        store,
        identities: [
            main.map(|(id, _)| id),
            wal.map(|(id, _)| id),
            shm.map(|(id, _)| id),
            journal.map(|(id, _)| id),
        ],
        lens: [
            main.map(|(_, len)| len),
            wal.map(|(_, len)| len),
            shm.map(|(_, len)| len),
            journal.map(|(_, len)| len),
        ],
    }))
}

enum ExistingIndexGuard {
    Missing,
    OrphanedSidecars,
    Ready(crate::lock::LockGuard),
}

/// Admits a read-only or probe operation on an existing index. Acquires the
/// shared `IndexAccessLock` BEFORE any SQLite access (including the rollback
/// journal preflight), rechecks the file set under that guard, and returns
/// the same guard to keep alive through the SQLite read.
fn admit_existing_shared(lib_root: &Path) -> Result<ExistingIndexGuard> {
    let Some(pre) = verify_regular_index_paths(lib_root)? else {
        return Ok(ExistingIndexGuard::Missing);
    };
    pre.check_nonempty_journal_with_missing_or_empty_main(lib_root)?;
    if pre.has_orphaned_sidecars() {
        return Ok(ExistingIndexGuard::OrphanedSidecars);
    }
    if pre.identities[0].is_none() {
        return Ok(ExistingIndexGuard::Missing);
    }
    let guard = crate::lock::IndexAccessLock::acquire_shared_existing(lib_root, BUSY_TIMEOUT)?;
    let Some(verified) = verify_regular_index_paths(lib_root)? else {
        return Ok(ExistingIndexGuard::Missing);
    };
    verified.check_nonempty_journal_with_missing_or_empty_main(lib_root)?;
    if verified.has_orphaned_sidecars() {
        return Ok(ExistingIndexGuard::OrphanedSidecars);
    }
    if verified.identities[0].is_none() {
        return Ok(ExistingIndexGuard::Missing);
    }
    if let Some(journal_len) = verified.lens[3] {
        refuse_hot_rollback_journal(&Index::path(lib_root), journal_len)?;
    }
    Ok(ExistingIndexGuard::Ready(guard))
}

/// Refuses an existing database that has an active rollback `-journal` beside
/// it before any read-write open can play the journal back into a foreign file.
/// Callers MUST hold `IndexAccessLock` (shared or exclusive) before calling.
fn refuse_hot_rollback_journal(db_path: &Path, journal_len: u64) -> Result<()> {
    #[cfg(test)]
    before_journal_probe();
    let ro = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    );
    match ro.and_then(|conn| schema::stored_version_raw(&conn)) {
        Ok(Some(0)) => Err(crate::cleanup::unproven(
            db_path,
            "is not a BroScribe search index",
        )),
        Err(e)
            if e.sqlite_error().is_some_and(|se| {
                matches!(
                    se.extended_code,
                    rusqlite::ffi::SQLITE_READONLY_RECOVERY
                        | rusqlite::ffi::SQLITE_READONLY_ROLLBACK
                )
            }) =>
        {
            Err(crate::cleanup::unproven(
                db_path,
                "has an active rollback journal and cannot be opened safely without manual recovery",
            ))
        }
        Ok(_) => Ok(()),
        Err(e) if is_corrupt_sqlite(&e) && journal_len == 0 => Ok(()),
        Err(e) if is_corrupt_sqlite(&e) => Err(crate::cleanup::unproven(
            db_path,
            "has an active rollback journal and cannot be opened safely without manual recovery",
        )),
        Err(e) => Err(db(e)),
    }
}

#[cfg(any(windows, test))]
const WINDOWS_SHARING_VIOLATION: i32 = 32;

#[cfg(any(windows, test))]
fn is_windows_sharing_violation_code(e: &std::io::Error) -> bool {
    e.raw_os_error() == Some(WINDOWS_SHARING_VIOLATION)
}

/// Whether `e` is Windows `ERROR_SHARING_VIOLATION` (raw error code 32).
/// Deliberately excludes permanent ACL `PermissionDenied` (`ERROR_ACCESS_DENIED`)
/// so access denials are never mislabeled as transient reader contention.
fn is_windows_sharing_violation(e: &std::io::Error) -> bool {
    #[cfg(windows)]
    {
        is_windows_sharing_violation_code(e)
    }
    #[cfg(not(windows))]
    {
        let _ = e;
        false
    }
}

fn map_retire_error(err: Error, windows_sharing: impl Fn(&std::io::Error) -> bool) -> Error {
    match err {
        Error::Io { source, .. } if windows_sharing(&source) => {
            Error::LibraryBusy(format!("search index ({source})"))
        }
        other => other,
    }
}

/// Captures metadata-only identities of `-wal`/`-shm` sidecars that were
/// absent before our probe and exist while `conn` is still open. NEVER opens
/// or closes any file descriptor on `main`, `-wal`, or `-shm` while a SQLite
/// connection may be open (closing a separate FD on Unix drops all POSIX
/// `fcntl` record locks held by the process on that inode!). Bounded byte
/// validation of these candidates is deferred until `resolve_probe_sidecars_under_exclusive`
/// runs under exclusive `IndexAccessLock` with zero live SQLite connections.
fn corrupt_with_probe_sidecars(
    lib_root: &Path,
    conn: Connection,
    pre_probe: Option<&VerifiedIndexPaths>,
    pre_open: Option<&VerifiedIndexPaths>,
    page_size: Option<u32>,
    error: rusqlite::Error,
) -> RebuildAttemptError {
    let mut probe_sidecars = pre_probe
        .map(|pre| capture_probe_sidecars_metadata(lib_root, pre, pre_open))
        .unwrap_or([None, None]);
    drop(conn);
    let files = index_db_files(&Index::path(lib_root));
    for idx in [1usize, 2usize] {
        if probe_sidecars[idx - 1].is_some()
            && matches!(crate::cleanup::present(&files[idx]), Ok(false))
        {
            probe_sidecars[idx - 1] = None;
        }
    }
    RebuildAttemptError::Corrupt(Box::new(CorruptProbe {
        error,
        page_size,
        sidecars: probe_sidecars,
    }))
}

/// Metadata-only (`statat` / `GetFileInformationByHandle`) capture of sidecars
/// that were absent in BOTH `pre_probe` and the pre-SQLite-open snapshot
/// `pre_open` and exist while `conn` is open. Files already visible before
/// SQLite opened are excluded so concurrent arrivals can never be mistaken for
/// probe-created sidecars.
fn capture_probe_sidecars_metadata(
    lib_root: &Path,
    pre_probe: &VerifiedIndexPaths,
    pre_open: Option<&VerifiedIndexPaths>,
) -> [Option<crate::cleanup::FileIdentity>; 2] {
    let files = index_db_files(&Index::path(lib_root));
    let mut out = [None, None];
    for idx in [1usize, 2usize] {
        let absent_before_open = pre_open.is_none_or(|now| now.identities[idx].is_none());
        if pre_probe.identities[idx].is_none()
            && absent_before_open
            && let Ok(Some((id, _))) = pre_probe.store.regular_file_info(&files[idx])
        {
            out[idx - 1] = Some(id);
        }
    }
    out
}

/// Runs ONLY under exclusive `IndexAccessLock` after every SQLite connection
/// has closed. Adopts a probe-created `-wal`/`-shm` identity from `probe` only
/// if it was absent in `pre`, still holds the exact `FileIdentity` captured
/// while `conn` was open, and matches SQLite's bounded WAL / WAL-index header
/// (including when `main`'s 100-byte header is damaged/zeroed alongside an
/// existing or probe-created `-wal`).
fn resolve_probe_sidecars_under_exclusive(
    lib_root: &Path,
    mut pre: VerifiedIndexPaths,
    probe: &CorruptProbe,
) -> Result<VerifiedIndexPaths> {
    let files = index_db_files(&Index::path(lib_root));
    let db_page_size = probe
        .page_size
        .or_else(|| sqlite_header_page_size(&pre.store, &files[0]));

    if pre.identities[1].is_none()
        && let Some(captured_id) = probe.sidecars[0]
        && let Ok(Some((live_id, len))) = pre.store.regular_file_info(&files[1])
        && live_id == captured_id
        && is_sqlite_probe_wal(&pre.store, &files[1], len, db_page_size)
    {
        pre.identities[1] = Some(captured_id);
        pre.lens[1] = Some(len);
    }

    let wal_known = pre.identities[1].is_some();
    if pre.identities[2].is_none()
        && wal_known
        && let Some(captured_id) = probe.sidecars[1]
        && let Ok(Some((live_id, len))) = pre.store.regular_file_info(&files[2])
        && live_id == captured_id
        && is_sqlite_probe_shm(&pre.store, &files[2], len, db_page_size)
    {
        pre.identities[2] = Some(captured_id);
        pre.lens[2] = Some(len);
    }

    Ok(pre)
}

fn valid_sqlite_page_size(size: u32) -> bool {
    (512..=65_536).contains(&size) && size.is_power_of_two()
}

fn sqlite_header_page_size(store: &crate::cleanup::StoreRoot, db_path: &Path) -> Option<u32> {
    let header = store.read_regular_file_prefix(db_path, 20).ok()??;
    if header.len() < 20 || &header[..16] != b"SQLite format 3\0" {
        return None;
    }
    if header[18] != 2 || header[19] != 2 {
        return None;
    }
    let raw = u16::from_be_bytes([header[16], header[17]]);
    let size = if raw == 1 { 65_536 } else { u32::from(raw) };
    valid_sqlite_page_size(size).then_some(size)
}

fn is_sqlite_probe_wal(
    store: &crate::cleanup::StoreRoot,
    path: &Path,
    len: u64,
    db_page_size: Option<u32>,
) -> bool {
    // A freshly opened WAL before the first committed frame is 0 bytes; once
    // initialized, bytes 0..4 hold the WAL magic and bytes 8..12 hold page_size.
    if len == 0 {
        return true;
    }
    let Ok(Some(bytes)) = store.read_regular_file_prefix(path, 32) else {
        return false;
    };
    if bytes.len() < 32 {
        return false;
    }
    let magic = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let wal_page_size = u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
    matches!(magic, 0x377f_0682 | 0x377f_0683)
        && valid_sqlite_page_size(wal_page_size)
        && db_page_size.is_none_or(|ps| wal_page_size == ps)
}

fn is_sqlite_probe_shm(
    store: &crate::cleanup::StoreRoot,
    path: &Path,
    len: u64,
    db_page_size: Option<u32>,
) -> bool {
    // SQLite's WalIndexHdr is 48 bytes duplicated at 0..48 and 48..96:
    // iVersion == 3007000 (native-endian u32 at 0..4), isInit == 1 at 12,
    // szPage (u16 at 14..16, with 1 meaning 65536), mxFrame at 16..20.
    // On a zeroed/damaged main DB with a truncated WAL, SQLite either writes
    // an initialized empty-WAL header (`szPage == 0 && mxFrame == 0`) or
    // leaves the mapped 32 KiB header region zeroed if recovery aborted early.
    if len < 32_768 || !len.is_multiple_of(32_768) {
        return false;
    }
    let Ok(Some(bytes)) = store.read_regular_file_prefix(path, 96) else {
        return false;
    };
    if bytes.len() < 96 || bytes[0..48] != bytes[48..96] {
        return false;
    }
    if bytes[..96].iter().all(|&b| b == 0) {
        return true;
    }
    let version = u32::from_ne_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let is_init = bytes[12];
    let raw_sz = u16::from_ne_bytes([bytes[14], bytes[15]]);
    let mx_frame = u32::from_ne_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let shm_page_size = if raw_sz == 1 {
        65_536
    } else {
        u32::from(raw_sz)
    };
    let page_matches = (shm_page_size == 0 && mx_frame == 0)
        || (valid_sqlite_page_size(shm_page_size)
            && db_page_size.is_none_or(|ps| shm_page_size == ps));
    version == 3_007_000 && is_init == 1 && page_matches
}

/// Two-phase pinned retirement of `broscribe.sqlite`, `-wal`, `-shm`, and any
/// proven cold 0-byte `-journal`: phase 1 validates EVERY file in the set
/// against its expected identity (refusing links, hard links, changed files,
/// non-empty rollback journals, and newly appeared files) BEFORE phase 2
/// unlinks any file.
fn retire_index_files(lib_root: &Path, verified: Option<&VerifiedIndexPaths>) -> Result<()> {
    let Some(verified) = verified else {
        return Ok(());
    };
    let db_path = Index::path(lib_root);
    let files = index_db_files(&db_path);
    let mut prepared = Vec::with_capacity(4);
    for (idx, path) in files.iter().enumerate() {
        let require_empty = idx == 3;
        if let Some(removal) =
            verified
                .store
                .prepare_pinned_removal(path, verified.identities[idx], require_empty)?
        {
            prepared.push(removal);
        }
    }
    let mut removed_any = false;
    for removal in prepared {
        match removal.unlink() {
            Ok(removed) => removed_any |= removed,
            Err(err) => return Err(map_retire_error(err, is_windows_sharing_violation)),
        }
    }
    if removed_any {
        fsutil::sync_dir(&lib_root.join(paths::INDEX_DIR))?;
    }
    Ok(())
}

/// How the index database stands ([`Index::health`]). Never creates,
/// upgrades or writes it: a reader connection with `query_only` reads the
/// layout marks. Without a database, a library with nothing to index needs
/// none.
fn database_state(lib_root: &Path) -> Result<(IndexDatabase, schema::PendingBackfill)> {
    let path = Index::path(lib_root);
    let _access = match admit_existing_shared(lib_root)? {
        ExistingIndexGuard::Missing => {
            let indexable = match Library::open_existing(lib_root) {
                Ok(lib) => has_indexable_files(&lib)?,
                // No people, meeting year or index folder: nothing to index.
                Err(Error::NotFound(_)) => false,
                Err(e) => return Err(e),
            };
            let state = if indexable {
                IndexDatabase::Missing
            } else {
                IndexDatabase::NotNeeded
            };
            return Ok((state, schema::PendingBackfill::default()));
        }
        ExistingIndexGuard::OrphanedSidecars => {
            // Missing or zero-byte main DB with WAL/SHM or empty journal:
            // report Corrupt without opening SQLite.
            return Ok((IndexDatabase::Corrupt, schema::PendingBackfill::default()));
        }
        ExistingIndexGuard::Ready(guard) => guard,
    };
    match database_state_raw(lib_root, &path) {
        Ok(state) => Ok(state),
        Err(RebuildAttemptError::Corrupt(_)) => {
            Ok((IndexDatabase::Corrupt, schema::PendingBackfill::default()))
        }
        Err(RebuildAttemptError::Other(e)) => Err(e),
    }
}

fn database_state_raw(
    lib_root: &Path,
    path: &Path,
) -> std::result::Result<(IndexDatabase, schema::PendingBackfill), RebuildAttemptError> {
    let conn = open_reader_raw(path).map_err(map_rebuild_sqlite)?;
    conn.execute_batch("PRAGMA query_only = ON")
        .map_err(map_rebuild_sqlite)?;
    Ok(
        match schema::stored_version_raw(&conn).map_err(map_rebuild_sqlite)? {
            None => (
                IndexDatabase::Incomplete,
                schema::PendingBackfill::default(),
            ),
            Some(0) => {
                return Err(RebuildAttemptError::Other(crate::cleanup::unproven(
                    path,
                    "is not a BroScribe search index",
                )));
            }
            Some(v) if v < schema::REVIEW_EVIDENCE_VERSION && schema::is_migratable(v) => {
                (IndexDatabase::Outdated, schema::PendingBackfill::default())
            }
            Some(v) if (schema::REVIEW_EVIDENCE_VERSION..=INDEX_SCHEMA_VERSION).contains(&v) => {
                if !schema::is_complete_raw(&conn).map_err(map_rebuild_sqlite)? {
                    (
                        IndexDatabase::Incomplete,
                        schema::PendingBackfill::default(),
                    )
                } else if schema::review_rebuild_required_raw(&conn).map_err(map_rebuild_sqlite)? {
                    (IndexDatabase::Outdated, schema::PendingBackfill::default())
                } else {
                    let backfill = schema::PendingBackfill {
                        meetings: if v < schema::NOTES_VERSION {
                            conn.query_row("SELECT EXISTS(SELECT 1 FROM meetings)", [], |row| {
                                row.get(0)
                            })
                            .map_err(map_rebuild_sqlite)?
                        } else {
                            schema::has_mark_raw(&conn, schema::MEETINGS_BACKFILL)
                                .map_err(map_rebuild_sqlite)?
                        },
                        manual_actions: (v < schema::MANUAL_ACTIONS_VERSION
                            || schema::has_mark_raw(&conn, schema::MANUAL_ACTIONS_BACKFILL)
                                .map_err(map_rebuild_sqlite)?)
                            && canonical_file_present(&lib_root.join(paths::ACTIONS_JSON))
                                .map_err(RebuildAttemptError::Other)?,
                        people_crm: v < schema::PERSON_CRM_VERSION
                            || schema::has_mark_raw(&conn, schema::PEOPLE_CRM_BACKFILL)
                                .map_err(map_rebuild_sqlite)?,
                    };
                    (IndexDatabase::Ready, backfill)
                }
            }
            Some(_) => (
                IndexDatabase::Incompatible,
                schema::PendingBackfill::default(),
            ),
        },
    )
}

fn review_upgrade_pending_raw(conn: &Connection) -> rusqlite::Result<bool> {
    match schema::stored_version_raw(conn)? {
        Some(INDEX_SCHEMA_VERSION) => schema::review_rebuild_required_raw(conn),
        Some(v) if schema::is_migratable(v) => {
            Ok(v < schema::REVIEW_EVIDENCE_VERSION || schema::review_rebuild_required_raw(conn)?)
        }
        _ => Ok(false),
    }
}

/// Writes only what differs: a revision covers every column of its row.
fn write_manual_actions(conn: &Connection, items: &[ManualAction]) -> rusqlite::Result<()> {
    let mut stored: HashMap<String, (String, String)> = conn
        .prepare("SELECT action_id, revision, text FROM manual_actions")?
        .query_map([], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?))))?
        .collect::<rusqlite::Result<_>>()?;
    let mut write = conn.prepare(
        "INSERT OR REPLACE INTO manual_actions(action_id,text,owner_person_id,due,meeting_id,status,status_updated_at,created_at,created_key,revision)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)"
    )?;
    let mut add_words =
        conn.prepare("INSERT INTO manual_actions_fts(action_id,text) VALUES (?1,?2)")?;
    let mut drop_words = conn.prepare("DELETE FROM manual_actions_fts WHERE action_id = ?1")?;
    for a in items {
        let revision = a.revision();
        let before = stored.remove(&a.id);
        if before.as_ref().is_some_and(|(old, _)| *old == revision) {
            continue;
        }
        write.execute(params![
            a.id,
            a.text,
            a.owner_person_id.as_ref().map(PersonId::as_str),
            a.due.map(|d| d.to_string()),
            a.meeting_id.as_ref().map(MeetingId::as_str),
            action_status_str(a.status),
            a.status_updated_at.map(|at| at.to_rfc3339()),
            a.created_at.to_rfc3339(),
            schema::start_key(&a.created_at),
            revision
        ])?;
        if before.as_ref().is_none_or(|(_, text)| *text != a.text) {
            if before.is_some() {
                drop_words.execute([&a.id])?;
            }
            add_words.execute([&a.id, &a.text])?;
        }
    }
    for id in stored.keys() {
        conn.execute("DELETE FROM manual_actions WHERE action_id = ?1", [id])?;
        drop_words.execute([id])?;
    }
    Ok(())
}

fn backfill_people_crm_rows(
    lib: &Library,
    index: &mut Index,
    handled_people: &BTreeSet<PersonId>,
    report: &mut RepairReport,
) -> Result<()> {
    let mut to_write = Vec::new();
    let mut unindexed = PendingRepair::default();
    for id in person_ids_on_disk(lib)? {
        if handled_people.contains(&id) {
            continue;
        }
        match lib.load_person(&id) {
            Ok(person) => to_write.push(person),
            Err(e) => {
                report.skipped.push(SkippedFile {
                    path: lib.person_dir(&id).join(paths::PERSON_MD),
                    error: e.to_string(),
                });
                unindexed.people.insert(id);
            }
        }
    }
    let t = index.write_tx()?;
    for person in &to_write {
        write_person(&t, person).map_err(db)?;
        report.people += 1;
    }
    schema::clear_backfill(&t, schema::PEOPLE_CRM_BACKFILL)?;
    if !to_write.is_empty() {
        schema::bump_revision(&t)?;
    }
    // Readers need the skipped IDs before SQLite clears the backfill mark.
    unindexed.record_skipped(lib.root())?;
    t.commit().map_err(db)?;
    Ok(())
}

/// Whether the library holds a meeting folder or a person the index must
/// hold (folder names and file presence only; nothing is read).
fn has_indexable_files(lib: &Library) -> Result<bool> {
    // An uninspectable meeting folder may hold a record. The index must
    // stay incomplete until rebuilt, but can still be opened for writes.
    let mut skipped = Vec::new();
    Ok(
        canonical_file_present(&lib.root().join(paths::ACTIONS_JSON))?
            || !scan_indexable_folders(lib, &mut skipped)?.is_empty()
            || !skipped.is_empty()
            || !person_ids_on_disk(lib)?.is_empty(),
    )
}

fn scan_indexable_folders(lib: &Library, skipped: &mut Vec<SkippedFile>) -> Result<Vec<PathBuf>> {
    let mut errors = Vec::new();
    let mut dirs = lib.scan_meeting_folders(&mut errors)?;
    skipped.extend(
        errors
            .into_iter()
            .map(|error| skipped_folder(lib.root(), error)),
    );
    dirs.retain(|dir| {
        !matches!(
            canonical_file_present(&dir.join(paths::MEETING_JSON)),
            Ok(false)
        )
    });
    Ok(dirs)
}

fn skipped_folder(root: &Path, error: Error) -> SkippedFile {
    SkippedFile {
        path: match &error {
            Error::Io { context, .. } => PathBuf::from(context),
            _ => root.to_owned(),
        },
        error: error.to_string(),
    }
}

fn configure_writer_durability(conn: &Connection, durable: bool) -> rusqlite::Result<()> {
    if durable {
        // Sync every WAL commit before retiring `.index/pending.json` entries.
        conn.query_row("PRAGMA journal_mode = WAL", [], |r| r.get::<_, String>(0))?;
        conn.execute_batch("PRAGMA synchronous = FULL")?;
    } else {
        conn.execute_batch("PRAGMA synchronous = OFF")?;
        conn.query_row("PRAGMA journal_mode = WAL", [], |r| r.get::<_, String>(0))?;
    }
    Ok(())
}

/// A writable connection in WAL mode, creating `.index/` and the file if needed.
/// Returns the connection together with the pre-SQLite-open regular-path snapshot.
fn open_rw_raw(
    lib_root: &Path,
    pre_probe: Option<&VerifiedIndexPaths>,
) -> std::result::Result<(Connection, Option<VerifiedIndexPaths>), RebuildAttemptError> {
    let verified = verify_regular_index_paths(lib_root).map_err(RebuildAttemptError::Other)?;
    let db_path = Index::path(lib_root);
    if let Some(v) = verified.as_ref() {
        v.check_nonempty_journal_with_missing_or_empty_main(lib_root)
            .map_err(RebuildAttemptError::Other)?;
    }
    if verified
        .as_ref()
        .is_some_and(VerifiedIndexPaths::has_orphaned_sidecars)
    {
        return Err(RebuildAttemptError::Other(crate::cleanup::unproven(
            &db_path,
            "has orphaned WAL/SHM sidecars requiring exclusive recovery",
        )));
    }
    if let Some(journal_len) = verified.as_ref().and_then(|v| v.lens[3]) {
        refuse_hot_rollback_journal(&db_path, journal_len).map_err(RebuildAttemptError::Other)?;
    }
    let dir = lib_root.join(paths::INDEX_DIR);
    fsutil::create_dir_durable(&dir).map_err(RebuildAttemptError::Other)?;
    let conn = Connection::open_with_flags(
        &db_path,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(map_rebuild_sqlite)?;
    conn.busy_timeout(BUSY_TIMEOUT)
        .map_err(map_rebuild_sqlite)?;
    // Suppress close-time WAL checkpointing until BroScribe ownership is
    // proven so refusing a foreign WAL DB never checkpoints its frames or
    // removes its sidecars on drop.
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
        .map_err(map_rebuild_sqlite)?;
    // Verify the database is either empty or a recognized BroScribe index
    // BEFORE `PRAGMA journal_mode = WAL` so foreign rollback-journal DBs are
    // refused byte-for-byte untouched (header bytes 18-19 stay unmodified).
    match schema::stored_version_raw(&conn) {
        Ok(Some(0)) => {
            return Err(RebuildAttemptError::Other(crate::cleanup::unproven(
                &db_path,
                "is not a BroScribe search index",
            )));
        }
        Ok(_) => {}
        Err(e) if is_corrupt_sqlite(&e) => {
            return Err(corrupt_with_probe_sidecars(
                lib_root,
                conn,
                pre_probe,
                verified.as_ref(),
                None,
                e,
            ));
        }
        Err(e) => return Err(RebuildAttemptError::Other(db(e))),
    }
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, false)
        .map_err(map_rebuild_sqlite)?;
    conn.execute_batch(&format!(
        "PRAGMA cache_size = -65536; PRAGMA temp_store = MEMORY; PRAGMA journal_size_limit = {WAL_JOURNAL_SIZE_LIMIT};"
    ))
    .map_err(map_rebuild_sqlite)?;
    let durable = !cfg!(any(test, all(debug_assertions, feature = "test-no-fsync")));
    if let Err(e) = configure_writer_durability(&conn, durable) {
        return Err(if is_corrupt_sqlite(&e) {
            corrupt_with_probe_sidecars(lib_root, conn, pre_probe, verified.as_ref(), None, e)
        } else {
            RebuildAttemptError::Other(db(e))
        });
    }
    schema::register_has_text(&conn).map_err(map_rebuild_sqlite)?;
    Ok((conn, verified))
}

fn open_rw(lib_root: &Path) -> Result<Connection> {
    open_rw_raw(lib_root, None)
        .map(|(conn, _)| conn)
        .map_err(RebuildAttemptError::into_error)
}

use crate::fold;

/// The snake_case name serde gives a unit enum variant.
fn enum_str<T: Serialize>(v: &T) -> Result<String> {
    match serde_json::to_value(v) {
        Ok(serde_json::Value::String(s)) => Ok(s),
        Ok(other) => Err(Error::Internal(format!("not a unit variant: {other}"))),
        Err(e) => Err(Error::Internal(e.to_string())),
    }
}

fn assignment_str(v: Assignment) -> &'static str {
    match v {
        Assignment::Confirmed => "confirmed",
        Assignment::Auto => "auto",
        Assignment::Suggested => "suggested",
        Assignment::None => "none",
    }
}

fn source_str(v: Source) -> &'static str {
    match v {
        Source::Import => "import",
        Source::Recording => "recording",
    }
}

fn processing_status_str(v: ProcessingStatus) -> &'static str {
    match v {
        ProcessingStatus::Queued => "queued",
        ProcessingStatus::Analyzed => "analyzed",
        ProcessingStatus::Provisional => "provisional",
        ProcessingStatus::Done => "done",
        ProcessingStatus::Failed => "failed",
    }
}

fn recording_state_str(v: RecordingState) -> &'static str {
    match v {
        RecordingState::Available => "available",
        RecordingState::Missing => "missing",
        RecordingState::Deleted => "deleted",
    }
}

fn person_relation_str(v: PersonRelation) -> &'static str {
    match v {
        PersonRelation::Speaker => "speaker",
        PersonRelation::Line => "line",
        PersonRelation::Participant => "participant",
        PersonRelation::LiveReview => "live_review",
    }
}

pub(super) fn action_status_str(v: ActionStatus) -> &'static str {
    match v {
        ActionStatus::Open => "open",
        ActionStatus::Done => "done",
        ActionStatus::Dropped => "dropped",
    }
}

pub(super) fn status_source_str(v: StatusSource) -> &'static str {
    match v {
        StatusSource::User => "user",
        StatusSource::Llm => "llm",
    }
}

/// The meeting's folder: the path its ID and creation data give, else the
/// transaction's lookup ([`WriteTx::meeting_dir`]).
fn meeting_dir(tx: &WriteTx<'_>, meeting: &Meeting) -> Result<PathBuf> {
    let lib = tx.library();
    let guess = lib.root().join(paths::meeting_rel_dir(
        &meeting.started_at,
        meeting.title.as_deref(),
        &meeting.id,
    ));
    if guess.join(paths::MEETING_JSON).is_file() {
        return Ok(guess);
    }
    tx.meeting_dir(&meeting.id)
}

fn pending_path(lib_root: &Path) -> PathBuf {
    lib_root.join(paths::INDEX_DIR).join(PENDING_REPAIR)
}

/// `.index/pending.json`; empty when missing. An unreadable one asks for a
/// full rebuild and lists every meeting, as it may have listed any of them.
/// Validates the file and its ancestors through `StoreRoot` before reading so
/// symlinks, hard links, and special files (such as Unix FIFOs) are refused
/// without blocking.
fn read_pending(lib_root: &Path) -> Result<PendingRepair> {
    let Some(store) = crate::cleanup::StoreRoot::open(lib_root)? else {
        return Ok(PendingRepair::default());
    };
    let path = pending_path(lib_root);
    let Some(bytes) = store.read_regular_file_optional(&path)? else {
        return Ok(PendingRepair::default());
    };
    match serde_json::from_slice::<PendingRepair>(&bytes) {
        Ok(p) => Ok(p),
        Err(_) => {
            // Refused while a folder cannot be listed: the damaged list stays.
            let folders = Library::open_existing(lib_root)?.list_meeting_folders()?;
            Ok(PendingRepair {
                rebuild: true,
                meetings: folders
                    .iter()
                    .filter_map(|dir| crate::lifecycle::meeting_id_of_folder(dir))
                    .collect(),
                ..PendingRepair::default()
            })
        }
    }
}

/// Writes `.index/pending.json` (durably), or removes it when empty.
fn write_pending(lib_root: &Path, pending: &PendingRepair) -> Result<()> {
    let path = pending_path(lib_root);
    if pending.is_empty() {
        return match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
            Err(e) => Err(Error::io_at(&path, e)),
        };
    }
    fsutil::create_dir_durable(&lib_root.join(paths::INDEX_DIR))?;
    fsutil::write_json_atomic(&path, pending)
}

/// Lists every missing item from `items` in `.index/pending.json` in a single
/// read-union-write pass. Returns the items newly added so callers can roll
/// back only what this call added. Under the library lock.
pub(crate) fn mark_pending_batch(lib_root: &Path, items: &[IndexItem]) -> Result<Vec<IndexItem>> {
    if items.is_empty() {
        return Ok(Vec::new());
    }
    let mut pending = read_pending(lib_root)?;
    let mut added = Vec::new();
    for item in items {
        if !pending.contains(item) {
            pending.insert(item);
            added.push(item.clone());
        }
    }
    if !added.is_empty() {
        write_pending(lib_root, &pending)?;
    }
    Ok(added)
}

/// Takes `items`, whose rows now match their files, off
/// `.index/pending.json`. A rebuild it asks for stays due. Under the library
/// lock.
pub(crate) fn clear_pending(lib_root: &Path, items: &BTreeSet<IndexItem>) -> Result<()> {
    if items.is_empty() {
        return Ok(());
    }
    let mut pending = read_pending(lib_root)?;
    let before = pending.clone();
    for item in items {
        pending.remove(item);
    }
    if pending == before {
        return Ok(());
    }
    write_pending(lib_root, &pending)
}

/// `dir` relative to the library root, with `/` separators.
fn rel_dir(lib: &Library, dir: &Path) -> String {
    slashed(dir.strip_prefix(lib.root()).unwrap_or(dir))
}

/// A path under the library root as the index stores it.
fn slashed(relative: &Path) -> String {
    relative
        .components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

/// IDs of `people/<id>/` folders holding a `person.md`, sorted.
pub fn person_ids_on_disk(lib: &Library) -> Result<Vec<PersonId>> {
    let dir = lib.people_dir();
    let entries = match fs::read_dir(&dir) {
        Ok(e) => e,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(Error::io_at(&dir, e)),
    };
    let mut ids = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| Error::io_at(&dir, e))?;
        let Some(id) = entry
            .file_name()
            .to_str()
            .and_then(|n| PersonId::parse(n).ok())
        else {
            continue;
        };
        let path = entry.path();
        let kind = entry
            .file_type()
            .map_err(|error| Error::io_at(&path, error))?;
        if (kind.is_dir() || kind.is_symlink())
            && canonical_file_present(&path.join(paths::PERSON_MD))?
        {
            ids.push(id);
        }
    }
    ids.sort();
    Ok(ids)
}

/// Deletes every row of meeting `id`; `true` when it was indexed.
fn delete_meeting_rows(conn: &Connection, id: &str) -> Result<bool> {
    delete_transcript_rows(conn, id)?;
    delete_meeting_level_rows(conn, id)
}

/// Deletes the meeting's windows, utterances and their full-text rows.
fn delete_transcript_rows(conn: &Connection, id: &str) -> Result<()> {
    // External-content FTS: remove the indexed text before the rows go.
    conn.execute(
        "INSERT INTO utterances_fts(utterances_fts, rowid, text)
         SELECT 'delete', id, text FROM utterances WHERE meeting_id = ?1",
        [id],
    )
    .map_err(db)?;
    for table in ["utterances", "windows"] {
        conn.execute(&format!("DELETE FROM {table} WHERE meeting_id = ?1"), [id])
            .map_err(db)?;
    }
    Ok(())
}

/// Deletes one meeting's rows of `kind` from its FTS table and
/// `meeting_fts_rowids` via the indexed map rather than scanning the
/// unindexed FTS table.
fn delete_fts_rows(conn: &Connection, id: &str, kind: &str) -> Result<()> {
    let fts_sql = match kind {
        "meeting" => {
            "DELETE FROM meetings_fts WHERE rowid IN (
                 SELECT fts_rowid FROM meeting_fts_rowids WHERE kind = ?2 AND meeting_id = ?1
             )"
        }
        "enrichment" | "note" => {
            "DELETE FROM enrichment_fts WHERE rowid IN (
                 SELECT fts_rowid FROM meeting_fts_rowids WHERE kind = ?2 AND meeting_id = ?1
             )"
        }
        other => {
            return Err(Error::Internal(format!("unknown FTS row kind: {other}")));
        }
    };
    for sql in [
        fts_sql,
        "DELETE FROM meeting_fts_rowids WHERE kind = ?2 AND meeting_id = ?1",
    ] {
        conn.prepare_cached(sql)
            .map_err(db)?
            .execute([id, kind])
            .map_err(db)?;
    }
    Ok(())
}

/// Deletes the meeting's rows other than its transcript's; `true` when it
/// was indexed.
fn delete_meeting_level_rows(conn: &Connection, id: &str) -> Result<bool> {
    for table in ["speakers", "tags", "participants", "person_meetings"] {
        conn.execute(&format!("DELETE FROM {table} WHERE meeting_id = ?1"), [id])
            .map_err(db)?;
    }
    delete_fts_rows(conn, id, "meeting")?;
    enrichment::delete_rows(conn, id)?;
    let removed = conn
        .execute("DELETE FROM meetings WHERE id = ?1", [id])
        .map_err(db)?;
    Ok(removed > 0)
}

/// A `windows` row of a meeting, without its ID and meeting.
#[derive(Debug, PartialEq)]
struct WindowRow {
    speaker: Option<String>,
    person: Option<String>,
    first: i64,
    last: i64,
    start: f64,
    end: f64,
    text_sha256: String,
}

/// An `utterances` row of a meeting, without its row ID and meeting.
#[derive(Debug, PartialEq)]
struct UtteranceRow {
    segment: i64,
    speaker: Option<String>,
    person: Option<String>,
    start: f64,
    end: f64,
    text: String,
    window: String,
}

/// Result of comparing a meeting's new transcript rows against what is stored.
enum TranscriptDiff {
    /// Windows, utterances and FTS rows are already exact.
    Identical,
    /// Only `speaker_id` and/or `person_id` changed while window boundaries,
    /// text hashes and utterance text/order are identical; update attribution
    /// columns in place without touching `utterances_fts`.
    AttributionOnly {
        windows: Vec<(String, Option<String>, Option<String>)>,
        utterances: Vec<(i64, Option<String>, Option<String>)>,
    },
    /// Structural change (added/removed/split windows or utterances, or edited
    /// text/timestamps); delete and rewrite transcript + FTS rows.
    Structural,
}

/// Classifies how meeting `id`'s stored windows (by ID) and utterances (in the
/// order they were written) differ from `windows` and `utterances`.
fn diff_transcript_rows(
    conn: &Connection,
    id: &str,
    windows: &BTreeMap<String, WindowRow>,
    utterances: &[UtteranceRow],
) -> Result<TranscriptDiff> {
    let mut changed_windows = Vec::new();
    let mut stmt = conn
        .prepare_cached(
            "SELECT id, speaker_id, person_id, first_segment, last_segment, start_s, end_s,
                    text_sha256
             FROM windows WHERE meeting_id = ?1 ORDER BY id",
        )
        .map_err(db)?;
    let stored = stmt
        .query_map([id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                WindowRow {
                    speaker: r.get(1)?,
                    person: r.get(2)?,
                    first: r.get(3)?,
                    last: r.get(4)?,
                    start: r.get(5)?,
                    end: r.get(6)?,
                    text_sha256: r.get(7)?,
                },
            ))
        })
        .map_err(db)?;
    let mut expected = windows.iter();
    for row in stored {
        let (wid, w) = row.map_err(db)?;
        let Some((e_id, e)) = expected.next() else {
            return Ok(TranscriptDiff::Structural);
        };
        if *e_id != wid
            || e.first != w.first
            || e.last != w.last
            || e.start != w.start
            || e.end != w.end
            || e.text_sha256 != w.text_sha256
        {
            return Ok(TranscriptDiff::Structural);
        }
        if e.speaker != w.speaker || e.person != w.person {
            changed_windows.push((wid, e.speaker.clone(), e.person.clone()));
        }
    }
    if expected.next().is_some() {
        return Ok(TranscriptDiff::Structural);
    }

    let mut changed_utterances = Vec::new();
    let mut stmt = conn
        .prepare_cached(
            "SELECT id, segment_id, speaker_id, person_id, start_s, end_s, text, window_id
             FROM utterances WHERE meeting_id = ?1 ORDER BY id",
        )
        .map_err(db)?;
    let stored = stmt
        .query_map([id], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                UtteranceRow {
                    segment: r.get(1)?,
                    speaker: r.get(2)?,
                    person: r.get(3)?,
                    start: r.get(4)?,
                    end: r.get(5)?,
                    text: r.get(6)?,
                    window: r.get(7)?,
                },
            ))
        })
        .map_err(db)?;
    let mut expected = utterances.iter();
    for row in stored {
        let (uid, u) = row.map_err(db)?;
        let Some(e) = expected.next() else {
            return Ok(TranscriptDiff::Structural);
        };
        if e.segment != u.segment
            || e.start != u.start
            || e.end != u.end
            || e.text != u.text
            || e.window != u.window
        {
            return Ok(TranscriptDiff::Structural);
        }
        if e.speaker != u.speaker || e.person != u.person {
            changed_utterances.push((uid, e.speaker.clone(), e.person.clone()));
        }
    }
    if expected.next().is_some() {
        return Ok(TranscriptDiff::Structural);
    }
    if changed_windows.is_empty() && changed_utterances.is_empty() {
        Ok(TranscriptDiff::Identical)
    } else {
        Ok(TranscriptDiff::AttributionOnly {
            windows: changed_windows,
            utterances: changed_utterances,
        })
    }
}

/// Pre-computed per-meeting derived rows built once for both parallel bulk
/// rebuilds and incremental meeting updates.
struct PreparedMeetingData {
    rel_dir: String,
    attribution: Vec<crate::ops::SegmentAttribution>,
    windows: Vec<Window>,
    window_rev: String,
    attr_rev: Option<String>,
    speakers: Vec<PreparedSpeaker>,
    review_audio_json: Option<String>,
    has_live_review: bool,
    has_live_naming: bool,
}

struct PreparedBulkMeeting {
    meeting: Meeting,
    data: PreparedMeetingData,
}

enum WriteMode<'a> {
    Bulk {
        people_names: &'a HashMap<PersonId, (String, String)>,
    },
    Incremental,
}

struct PreparedSpeaker {
    speaker_id: String,
    person_id: Option<PersonId>,
    assignment: &'static str,
    score: Option<f64>,
    suggested_person_id: Option<PersonId>,
    suggested_score: Option<f64>,
    talk_s: f64,
    track: String,
    label: String,
    review_json: String,
    check_json: Option<String>,
}

fn shown_speakers_with_segments(m: &Meeting) -> HashSet<SpeakerId> {
    let mut set = HashSet::new();
    for seg in &m.segments {
        if let Some(id) = seg.speaker {
            set.insert(crate::ops::effective_speaker(m, id));
        }
    }
    set
}

fn prepare_meeting_data(
    m: &Meeting,
    rel_dir: String,
    with_attr_rev: bool,
) -> Result<PreparedMeetingData> {
    let mut attribution = crate::ops::effective_attribution(m);
    for (who, seg) in attribution.iter_mut().zip(&m.segments) {
        // As the transcript shows it. The windows stay the same ones.
        if crate::transcript::is_unattributed(!seg.speech_overlap.is_empty(), who.line_person()) {
            who.person_id = None;
        }
    }
    let windows = windows::attributed_windows(m, &attribution);
    let window_rev = window_revision(&windows);
    let attr_rev = (with_attr_rev && (!m.template_results.is_empty() || m.enrichment.is_some()))
        .then(|| crate::ops::attribution_revision(m));
    let has_seg = shown_speakers_with_segments(m);
    let user_evidence = crate::ops::UserSpeakerEvidence::of_with_attribution(m, &attribution);
    let mut needs_audio_presence = false;
    let mut speakers = Vec::new();
    for s in crate::ops::effective_speakers(m) {
        let review = crate::ops::ReviewEvidence::of_with_evidence(
            m,
            s.id,
            has_seg.contains(&s.id),
            &user_evidence,
        );
        needs_audio_presence |= review.needs_audio_presence();
        let group = crate::ops::GroupEvidence::for_index_with_evidence(m, s.id, &user_evidence)?;
        let check = crate::ops::CheckEvidence::of(m, s);
        speakers.push(PreparedSpeaker {
            speaker_id: s.id.to_string(),
            person_id: s.person_id.clone(),
            assignment: assignment_str(s.assignment),
            score: s.score.map(f64::from),
            suggested_person_id: s.suggestion.as_ref().map(|x| x.person_id.clone()),
            suggested_score: s.suggestion.as_ref().map(|x| f64::from(x.score)),
            talk_s: crate::ops::effective_talk_s(m, s.id),
            track: s.track.clone(),
            label: crate::render::unnamed_speaker_label(m, s.id),
            review_json: projection_json(&(review, group))?,
            check_json: check.as_ref().map(projection_json).transpose()?,
        });
    }
    let audio = needs_audio_presence
        .then(|| crate::ops::ReviewAudio::of(m))
        .flatten();
    let review_audio_json = audio.as_ref().map(projection_json).transpose()?;
    let has_live_review = crate::live_identity::has_live_review(m);
    let has_live_naming = !crate::live_identity::speaker_namings(m).is_empty();
    Ok(PreparedMeetingData {
        rel_dir,
        attribution,
        windows,
        window_rev,
        attr_rev,
        speakers,
        review_audio_json,
        has_live_review,
        has_live_naming,
    })
}

fn prepare_bulk_meeting(lib: &Library, dir: &Path) -> Result<PreparedBulkMeeting> {
    let meeting = lib.load_meeting_without_words_at(dir)?;
    let data = prepare_meeting_data(&meeting, rel_dir(lib, dir), true)?;
    Ok(PreparedBulkMeeting { meeting, data })
}

fn write_prepared_meeting_bulk(
    conn: &Connection,
    prepared: &PreparedBulkMeeting,
    people_names: &HashMap<PersonId, (String, String)>,
) -> std::result::Result<usize, RebuildAttemptError> {
    write_meeting_rows(
        conn,
        &prepared.meeting,
        &prepared.data,
        WriteMode::Bulk { people_names },
    )
}

/// Writes every row of the meeting; returns its window count. The
/// transcript rows (windows, utterances, their full text) are rewritten
/// only when they differ from what is stored.
fn write_meeting(conn: &Connection, m: &Meeting, dir: &str) -> Result<usize> {
    let data = prepare_meeting_data(m, dir.to_owned(), false)?;
    write_meeting_rows(conn, m, &data, WriteMode::Incremental)
        .map_err(RebuildAttemptError::into_error)
}

fn write_meeting_rows(
    conn: &Connection,
    m: &Meeting,
    data: &PreparedMeetingData,
    mode: WriteMode<'_>,
) -> std::result::Result<usize, RebuildAttemptError> {
    let id = m.id.as_str();
    let mut window_of: HashMap<u32, &str> = HashMap::with_capacity(m.segments.len());
    for w in &data.windows {
        for &seg in &w.segment_ids {
            window_of.insert(seg, w.id.as_str());
        }
    }

    let keep_transcript = if matches!(mode, WriteMode::Incremental) {
        let mut window_rows: BTreeMap<String, WindowRow> = BTreeMap::new();
        for w in &data.windows {
            let (Some(first), Some(last)) = (w.segment_ids.first(), w.segment_ids.last()) else {
                continue;
            };
            window_rows.insert(
                w.id.clone(),
                WindowRow {
                    speaker: w.speaker.map(|s| s.to_string()),
                    person: w.person_id.as_ref().map(|p| p.as_str().to_owned()),
                    first: i64::from(*first),
                    last: i64::from(*last),
                    start: w.start,
                    end: w.end,
                    text_sha256: w.text_sha256.clone(),
                },
            );
        }
        let utterance_rows: Vec<UtteranceRow> = m
            .segments
            .iter()
            .zip(&data.attribution)
            .map(|(seg, who)| UtteranceRow {
                segment: i64::from(seg.id),
                speaker: seg
                    .speaker
                    .map(|s| crate::ops::effective_speaker(m, s).to_string()),
                person: who.person_id.as_ref().map(|p| p.as_str().to_owned()),
                start: seg.start,
                end: seg.end,
                text: seg.text.clone(),
                window: window_of
                    .get(&seg.id)
                    .copied()
                    .unwrap_or_default()
                    .to_owned(),
            })
            .collect();
        let keep = match diff_transcript_rows(conn, id, &window_rows, &utterance_rows)? {
            TranscriptDiff::Identical => true,
            TranscriptDiff::AttributionOnly {
                windows,
                utterances,
            } => {
                if !windows.is_empty() {
                    let mut stmt = conn
                        .prepare_cached(
                            "UPDATE windows SET speaker_id = ?1, person_id = ?2 WHERE id = ?3",
                        )
                        .map_err(db)?;
                    for (wid, speaker, person) in windows {
                        stmt.execute(params![speaker, person, wid]).map_err(db)?;
                    }
                }
                if !utterances.is_empty() {
                    let mut stmt = conn
                        .prepare_cached(
                            "UPDATE utterances SET speaker_id = ?1, person_id = ?2 WHERE id = ?3",
                        )
                        .map_err(db)?;
                    for (uid, speaker, person) in utterances {
                        stmt.execute(params![speaker, person, uid]).map_err(db)?;
                    }
                }
                true
            }
            TranscriptDiff::Structural => {
                delete_transcript_rows(conn, id)?;
                false
            }
        };
        delete_meeting_level_rows(conn, id)?;
        keep
    } else {
        false
    };

    let mut languages: Vec<&str> = Vec::new();
    for span in &m.languages {
        if !languages.contains(&span.lang.as_str()) {
            languages.push(&span.lang);
        }
    }
    let language = (!languages.is_empty()).then(|| languages.join(","));
    let recording_state = m.recording.as_ref().map(|r| recording_state_str(r.state));
    if !data.speakers.is_empty() {
        let mut speaker_stmt = conn.prepare_cached(
            "INSERT OR REPLACE INTO speakers(meeting_id, speaker_id, person_id, assignment, score,
                                             suggested_person_id, suggested_score, talk_s,
                                             track, label, review_evidence, check_evidence)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
        )?;
        for s in &data.speakers {
            speaker_stmt.execute(params![
                id,
                s.speaker_id,
                s.person_id.as_ref().map(PersonId::as_str),
                s.assignment,
                s.score,
                s.suggested_person_id.as_ref().map(PersonId::as_str),
                s.suggested_score,
                s.talk_s,
                s.track,
                s.label,
                s.review_json,
                s.check_json,
            ])?;
        }
    }
    let session = (m.source == Source::Recording
        && m.processing.status == ProcessingStatus::Provisional)
        .then(|| m.source_id.as_deref()?.strip_prefix("recording:"))
        .flatten();
    {
        let mut meeting_stmt = conn.prepare_cached(
            "INSERT INTO meetings(id, dir, title, started_at, started_unix, duration_s, source,
                                  app, app_fold, language, recording_state, processing_status,
                                  window_revision, setup, has_live_review, review_audio, provisional_session_id, has_live_naming, import_kind)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19)",
        )?;
        meeting_stmt.execute(params![
            id,
            data.rel_dir,
            m.title,
            m.started_at.to_rfc3339(),
            schema::start_key(&m.started_at),
            m.duration_s,
            source_str(m.source),
            m.app,
            m.app.as_deref().map(fold).filter(|a| !a.is_empty()),
            language,
            recording_state,
            processing_status_str(m.processing.status),
            data.window_rev,
            m.setup,
            data.has_live_review,
            data.review_audio_json,
            session,
            data.has_live_naming,
            m.import_kind.as_str(),
        ])?;
    }

    // Displayed tags: user ∪ enrichment − removed (plan §10.3).
    let is_bulk = matches!(mode, WriteMode::Bulk { .. });
    let mut fts_tags: Vec<(String, String)> = Vec::new();
    {
        let tags = m.effective_tags();
        if !tags.is_empty() {
            let mut seen_folds: HashSet<String> = if is_bulk {
                HashSet::with_capacity(tags.len())
            } else {
                HashSet::new()
            };
            let mut tag_stmt = conn.prepare_cached(
                "INSERT OR IGNORE INTO tags(meeting_id, tag, tag_fold) VALUES (?1, ?2, ?3)",
            )?;
            for tag in &tags {
                let folded = fold(tag);
                if !folded.is_empty() {
                    let trimmed = tag.trim();
                    tag_stmt.execute(params![id, trimmed, folded])?;
                    if is_bulk && seen_folds.insert(folded.clone()) {
                        fts_tags.push((folded, trimmed.to_owned()));
                    }
                }
            }
            if !fts_tags.is_empty() {
                fts_tags.sort_by(|a, b| a.0.cmp(&b.0));
            }
        }
    }

    let mut fts_participants: Vec<String> = Vec::new();
    let mut fts_person_ids: HashSet<&PersonId> = HashSet::new();
    if !m.participants.is_empty() {
        let mut participant_stmt = conn.prepare_cached(
            "INSERT INTO participants(meeting_id, name, name_fold, email, email_fold,
                                      person_id, is_self)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )?;
        for p in &m.participants {
            participant_stmt.execute(params![
                id,
                p.name,
                p.name.as_deref().map(fold),
                p.email,
                p.email.as_deref().map(fold),
                p.person_id.as_ref().map(PersonId::as_str),
                p.is_self,
            ])?;
            if is_bulk {
                fts_participants.push(format!(
                    "{} {}",
                    p.name.as_deref().unwrap_or(""),
                    p.email.as_deref().unwrap_or("")
                ));
                if let Some(pid) = &p.person_id {
                    fts_person_ids.insert(pid);
                }
            }
        }
    }

    let mut relations: BTreeSet<(&PersonId, PersonRelation)> = BTreeSet::new();
    for s in crate::ops::effective_speakers(m) {
        if let Some(p) = s.named_person() {
            relations.insert((p, PersonRelation::Speaker));
            if is_bulk {
                fts_person_ids.insert(p);
            }
        }
    }
    for a in &data.attribution {
        if is_bulk && let Some(p) = &a.person_id {
            fts_person_ids.insert(p);
        }
        if let Some(p) = a.line_person() {
            relations.insert((p, PersonRelation::Line));
        }
    }
    for p in m.participants.iter().filter_map(|p| p.person_id.as_ref()) {
        relations.insert((p, PersonRelation::Participant));
    }
    for r in m.live_attributions.iter().filter(|r| r.needs_review()) {
        if let Some(p) = &r.person_id {
            relations.insert((p, PersonRelation::LiveReview));
        }
    }
    if !relations.is_empty() {
        let mut rel_stmt = conn.prepare_cached(
            "INSERT INTO person_meetings(person_id, meeting_id, relation) VALUES (?1, ?2, ?3)",
        )?;
        for (person, relation) in relations {
            rel_stmt.execute(params![person.as_str(), id, person_relation_str(relation)])?;
        }
    }

    if !keep_transcript {
        if !data.windows.is_empty() {
            let mut win_stmt = conn.prepare_cached(
                "INSERT OR REPLACE INTO windows(id, meeting_id, speaker_id, person_id,
                                                first_segment, last_segment, start_s, end_s,
                                                text_sha256)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            )?;
            for w in &data.windows {
                let (Some(&first), Some(&last)) = (w.segment_ids.first(), w.segment_ids.last())
                else {
                    continue;
                };
                win_stmt.execute(params![
                    w.id,
                    id,
                    w.speaker.map(|s| s.to_string()),
                    w.person_id.as_ref().map(PersonId::as_str),
                    i64::from(first),
                    i64::from(last),
                    w.start,
                    w.end,
                    w.text_sha256,
                ])?;
            }
        }
        if !m.segments.is_empty() {
            let mut utt_stmt = conn.prepare_cached(
                "INSERT INTO utterances(meeting_id, segment_id, speaker_id, person_id,
                                        start_s, end_s, text, window_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )?;
            for (seg, who) in m.segments.iter().zip(&data.attribution) {
                let spk = seg
                    .speaker
                    .map(|s| crate::ops::effective_speaker(m, s).to_string());
                let wid = window_of.get(&seg.id).copied().unwrap_or_default();
                utt_stmt.execute(params![
                    id,
                    i64::from(seg.id),
                    spk,
                    who.person_id.as_ref().map(PersonId::as_str),
                    seg.start,
                    seg.end,
                    seg.text,
                    wid,
                ])?;
            }
            if matches!(mode, WriteMode::Incremental) {
                conn.prepare_cached(
                    "INSERT INTO utterances_fts(rowid, text)
                     SELECT id, text FROM utterances WHERE meeting_id = ?1",
                )?
                .execute([id])?;
            }
        }
    }

    match mode {
        WriteMode::Bulk { people_names } => {
            let mut linked_names: Vec<(&str, &str, &str)> = fts_person_ids
                .into_iter()
                .filter_map(|pid| {
                    people_names
                        .get(pid)
                        .map(|(name, folded)| (folded.as_str(), pid.as_str(), name.as_str()))
                })
                .collect();
            linked_names.sort_unstable();
            fts_participants.extend(linked_names.into_iter().map(|(_, _, name)| name.to_owned()));
            let tags_joined = fts_tags
                .iter()
                .map(|(_, tag)| tag.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            conn.prepare_cached(
                "INSERT INTO meetings_fts(meeting_id, title, tags, participants)
                 VALUES (?1, ?2, ?3, ?4)",
            )?
            .execute(params![
                id,
                m.title.as_deref().unwrap_or_default(),
                tags_joined,
                fts_participants.join(" "),
            ])?;
            let rowid = conn.last_insert_rowid();
            conn.prepare_cached(
                "INSERT INTO meeting_fts_rowids(kind, meeting_id, fts_rowid)
                 VALUES ('meeting', ?1, ?2)",
            )?
            .execute(params![id, rowid])?;
        }
        // This meeting's relations were written above.
        WriteMode::Incremental => refresh_meeting_fts(conn, id, false)?,
    }

    enrichment::write_rows(conn, m, &data.window_rev, data.attr_rev.as_deref())?;
    Ok(data.windows.len())
}

fn projection_json(value: &impl Serialize) -> Result<String> {
    serde_json::to_string(value).map_err(|e| Error::Internal(format!("index projection: {e}")))
}

/// Rewrites the meeting's `meetings_fts` row from the other tables: title,
/// tags, participants (names, e-mails, linked people) and named speakers.
fn refresh_meeting_fts(conn: &Connection, id: &str, delete_existing: bool) -> Result<()> {
    if delete_existing {
        delete_fts_rows(conn, id, "meeting")?;
    }
    let title: Option<String> = match conn
        .prepare_cached("SELECT title FROM meetings WHERE id = ?1")
        .map_err(db)?
        .query_row([id], |r| r.get(0))
    {
        Ok(t) => t,
        Err(rusqlite::Error::QueryReturnedNoRows) => return Ok(()),
        Err(e) => return Err(db(e)),
    };
    let tags = collect_strings(
        conn,
        "SELECT tag FROM tags WHERE meeting_id = ?1 ORDER BY tag_fold",
        id,
    )?;
    // Fixed order (participants as listed, then people by name), so the
    // text is the same however the rows were written.
    let participants: Vec<String> = search::people_texts(conn, id)?
        .into_iter()
        .map(|(.., text)| text)
        .collect();
    conn.prepare_cached(
        "INSERT INTO meetings_fts(meeting_id, title, tags, participants)
         VALUES (?1, ?2, ?3, ?4)",
    )
    .map_err(db)?
    .execute(params![
        id,
        title.unwrap_or_default(),
        tags.join(" "),
        participants.join(" ")
    ])
    .map_err(db)?;
    let rowid = conn.last_insert_rowid();
    conn.prepare_cached(
        "INSERT INTO meeting_fts_rowids(kind, meeting_id, fts_rowid)
         VALUES ('meeting', ?1, ?2)",
    )
    .map_err(db)?
    .execute(params![id, rowid])
    .map_err(db)?;
    Ok(())
}

fn collect_strings(conn: &Connection, sql: &str, id: &str) -> Result<Vec<String>> {
    let mut stmt = conn.prepare_cached(sql).map_err(db)?;
    stmt.query_map([id], |r| r.get(0))
        .map_err(db)?
        .collect::<rusqlite::Result<_>>()
        .map_err(db)
}

/// Refreshes `meetings_fts` and `enrichment_fts` for every meeting that
/// names or lists `person`, attributes a line to them, or refers to them
/// in its enrichment or template-result rows (`{{<person ID>}}`, see
/// `enrichment::write_rows`). Writers only (current layout).
fn refresh_person_meetings(conn: &Connection, person: &str) -> Result<()> {
    refresh_people_meetings(conn, &[person])
}

/// Canonical byte length of a person ID (`p-` + 6 lowercase hex digits).
const PERSON_ID_LEN: usize = 8;

fn contains_any_person_token(text: &str, changed: &HashSet<&str>) -> bool {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i + 2 + PERSON_ID_LEN + 2 <= bytes.len() {
        let Some(rel) = text[i..].find("{{") else {
            break;
        };
        let start = i + rel;
        let id_start = start + 2;
        let id_end = id_start + PERSON_ID_LEN;
        if id_end + 2 > bytes.len() {
            break;
        }
        if &bytes[id_end..id_end + 2] == b"}}"
            && let Some(candidate) = text.get(id_start..id_end)
            && changed.contains(candidate)
        {
            return true;
        }
        i = start + 1;
    }
    false
}

fn is_changed_person_token(value: Option<&str>, changed: &HashSet<&str>) -> bool {
    value
        .and_then(|s| s.strip_prefix("{{"))
        .and_then(|s| s.strip_suffix("}}"))
        .is_some_and(|id| changed.contains(id))
}

fn col_str<'a>(row: &'a rusqlite::Row<'_>, idx: usize) -> Result<&'a str> {
    row.get_ref(idx).map_err(db)?.as_str().map_err(|e| {
        db(rusqlite::Error::FromSqlConversionFailure(
            idx,
            rusqlite::types::Type::Text,
            Box::new(e),
        ))
    })
}

fn col_opt_str<'a>(row: &'a rusqlite::Row<'_>, idx: usize) -> Result<Option<&'a str>> {
    row.get_ref(idx).map_err(db)?.as_str_or_null().map_err(|e| {
        db(rusqlite::Error::FromSqlConversionFailure(
            idx,
            rusqlite::types::Type::Text,
            Box::new(e),
        ))
    })
}

fn affected_meetings_for_people(conn: &Connection, people: &[&str]) -> Result<BTreeSet<String>> {
    let mut unique = BTreeSet::new();
    if people.is_empty() {
        return Ok(unique);
    }
    let changed: HashSet<&str> = people.iter().copied().collect();
    if changed.len() == 1 {
        let person = *changed.iter().next().expect("non-empty set");
        for id in collect_strings(
            conn,
            // A line's person is its correction's, else its named speaker's.
            "SELECT meeting_id FROM person_meetings WHERE person_id = ?1 AND relation = 'line'
             UNION
             SELECT meeting_id FROM speakers WHERE person_id = ?1
             UNION
             SELECT meeting_id FROM participants WHERE person_id = ?1
             UNION
             SELECT meeting_id FROM enrichments WHERE instr(summary, '{{' || ?1 || '}}') > 0
             UNION
             SELECT meeting_id FROM decisions
             WHERE instr(text, '{{' || ?1 || '}}') > 0 OR by_name = '{{' || ?1 || '}}'
             UNION
             SELECT meeting_id FROM actions
             WHERE instr(text, '{{' || ?1 || '}}') > 0 OR owner_name = '{{' || ?1 || '}}'
             UNION
             SELECT meeting_id FROM template_results WHERE instr(markdown, '{{' || ?1 || '}}') > 0",
            person,
        )? {
            unique.insert(id);
        }
        return Ok(unique);
    }
    // Batch path: run the indexed relation queries per changed person, then
    // scan each generated-text table once instead of once per person.
    for &person in &changed {
        for id in collect_strings(
            conn,
            "SELECT meeting_id FROM person_meetings WHERE person_id = ?1 AND relation = 'line'
             UNION
             SELECT meeting_id FROM speakers WHERE person_id = ?1
             UNION
             SELECT meeting_id FROM participants WHERE person_id = ?1",
            person,
        )? {
            unique.insert(id);
        }
    }
    for sql in [
        "SELECT meeting_id, summary FROM enrichments",
        "SELECT meeting_id, markdown FROM template_results",
    ] {
        let mut stmt = conn.prepare_cached(sql).map_err(db)?;
        let mut rows = stmt.query([]).map_err(db)?;
        while let Some(row) = rows.next().map_err(db)? {
            let mid = col_str(row, 0)?;
            if !unique.contains(mid) && contains_any_person_token(col_str(row, 1)?, &changed) {
                unique.insert(mid.to_owned());
            }
        }
    }
    for sql in [
        "SELECT meeting_id, text, by_name FROM decisions",
        "SELECT meeting_id, text, owner_name FROM actions",
    ] {
        let mut stmt = conn.prepare_cached(sql).map_err(db)?;
        let mut rows = stmt.query([]).map_err(db)?;
        while let Some(row) = rows.next().map_err(db)? {
            let mid = col_str(row, 0)?;
            if !unique.contains(mid)
                && (contains_any_person_token(col_str(row, 1)?, &changed)
                    || is_changed_person_token(col_opt_str(row, 2)?, &changed))
            {
                unique.insert(mid.to_owned());
            }
        }
    }
    Ok(unique)
}

/// Union-batched counterpart of [`refresh_person_meetings`] across multiple
/// changed people: deletes and re-inserts each affected meeting's FTS rows at
/// most once.
fn refresh_people_meetings(conn: &Connection, people: &[&str]) -> Result<()> {
    let unique = affected_meetings_for_people(conn, people)?;
    if unique.is_empty() {
        return Ok(());
    }
    let ids: Vec<String> = unique.into_iter().collect();
    if ids.len() == 1 {
        refresh_meeting_fts(conn, &ids[0], true)?;
        enrichment::refresh_fts(conn, &ids[0])?;
        return Ok(());
    }
    // Delete every affected meeting's FTS rows via the indexed
    // `meeting_fts_rowids` lookup table so neither FTS table is ever scanned.
    let ids_json = serde_json::to_string(&ids)
        .map_err(|e| Error::Internal(format!("encoding affected meeting IDs: {e}")))?;
    for sql in [
        "DELETE FROM meetings_fts WHERE rowid IN (
             SELECT fts_rowid FROM meeting_fts_rowids
             WHERE kind = 'meeting' AND meeting_id IN (SELECT value FROM json_each(?1))
         )",
        "DELETE FROM enrichment_fts WHERE rowid IN (
             SELECT fts_rowid FROM meeting_fts_rowids
             WHERE kind = 'enrichment' AND meeting_id IN (SELECT value FROM json_each(?1))
         )",
        "DELETE FROM meeting_fts_rowids
         WHERE kind IN ('meeting', 'enrichment')
           AND meeting_id IN (SELECT value FROM json_each(?1))",
    ] {
        conn.execute(sql, [&ids_json]).map_err(db)?;
    }
    for id in &ids {
        refresh_meeting_fts(conn, id, false)?;
        enrichment::refresh_fts_inner(conn, id, false)?;
    }
    Ok(())
}

fn delete_person_rows(conn: &Connection, id: &str) -> rusqlite::Result<bool> {
    conn.execute("DELETE FROM person_emails WHERE person_id = ?1", [id])?;
    conn.execute("DELETE FROM person_aliases WHERE person_id = ?1", [id])?;
    let removed = conn.execute("DELETE FROM people WHERE id = ?1", [id])?;
    Ok(removed > 0)
}

fn write_person(conn: &Connection, p: &Person) -> rusqlite::Result<()> {
    let id = p.id.as_str();
    fn non_blank(s: Option<&str>) -> Option<&str> {
        s.map(str::trim).filter(|v| !v.is_empty())
    }
    delete_person_rows(conn, id)?;
    conn.execute(
        "INSERT INTO people(id, name, name_fold, company, role, is_self, needs_review, hue)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            id,
            p.name,
            fold(&p.name),
            non_blank(p.company.as_deref()),
            non_blank(p.role.as_deref()),
            p.is_self,
            p.needs_review,
            p.hue()
        ],
    )?;
    for email in &p.emails {
        conn.execute(
            "INSERT INTO person_emails(person_id, email, email_fold) VALUES (?1, ?2, ?3)",
            params![id, email, fold(email)],
        )?;
    }
    for alias in &p.aliases {
        conn.execute(
            "INSERT INTO person_aliases(person_id, alias, alias_fold) VALUES (?1, ?2, ?3)",
            params![id, alias, fold(alias)],
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
