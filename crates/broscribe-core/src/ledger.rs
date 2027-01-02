//! The file ledger: what BroScribe created for each meeting or capture
//! session (design.md, "Deletion and cleanup invariants").
//!
//! Every file or folder BroScribe creates for a meeting is listed in that
//! meeting's ledger when it is created, with a mark that says what it held
//! then. A removal takes only listed items whose mark still matches and that
//! no other ledger lists. Anything else stays where it is.
//!
//! A ledger is one JSON file per owner in a store. The library's store
//! (`<library>/.ledger/`) lists the meeting folder, its files and the queue
//! job folders. Each profile also keeps two stores of its own for the open
//! library: `<cache_dir>/ledger/<library key>/` for its playback caches and
//! `<journal root>/.ledger/<library key>/` for its capture journals.
//!
//! A capture session's ledger lists its journal and record jobs until a
//! record job publishes its meeting. Publishing moves the entries into the
//! meeting's ledger and leaves the session ledger pointing at the meeting.

use std::collections::BTreeSet;
use std::fmt;
use std::fs;
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};

use chrono::{DateTime, FixedOffset};
use serde::{Deserialize, Serialize};

use crate::cleanup::StoreRoot;
use crate::error::{Error, Result};
use crate::fsutil;
use crate::ids::MeetingId;

mod migrate;
pub mod older;
mod plan;
pub mod visual;
pub use migrate::{migrate_library, migrate_profile, migrated_ledger};
pub use plan::{
    JournalHold, RecordingReferences, ReferenceProtection, Scope, Stores, Taken, listed_jobs,
    plan_owner,
};

/// The library store's folder.
pub const LIBRARY_DIR: &str = ".ledger";
/// The cache store's folder, in the profile's cache folder.
pub const CACHE_DIR: &str = "ledger";
/// The journal store's folder, in the profile's journal root.
pub const JOURNAL_DIR: &str = ".ledger";

const VERSION: u32 = 1;
/// Files up to twice this size are hashed whole; larger ones by their first
/// and last `MARK_SPAN` bytes and their length.
const MARK_SPAN: u64 = 1 << 20;

/// Whose a ledger is.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Owner {
    Meeting(MeetingId),
    /// A capture session, until its meeting is published.
    Session(String),
}

impl Owner {
    fn key(&self) -> String {
        match self {
            Self::Meeting(id) => format!("meeting-{id}"),
            Self::Session(session) => format!("session-{session}"),
        }
    }

    fn parse(key: &str) -> Option<Self> {
        if let Some(id) = key.strip_prefix("meeting-") {
            return MeetingId::parse(id).ok().map(Self::Meeting);
        }
        key.strip_prefix("session-")
            .filter(|s| crate::lifecycle::is_session_id(s))
            .map(|s| Self::Session(s.to_owned()))
    }
}

impl fmt::Display for Owner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Meeting(id) => write!(f, "meeting {id}"),
            Self::Session(session) => write!(f, "recording {session}"),
        }
    }
}

impl Serialize for Owner {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.serialize_str(&self.key())
    }
}

impl<'de> Deserialize<'de> for Owner {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let key = String::deserialize(d)?;
        Self::parse(&key).ok_or_else(|| serde::de::Error::custom(format!("not an owner: {key}")))
    }
}

/// The owner a new job's folder is listed for, from what the job is for:
/// a record job's capture session, or the meeting a meeting job's key
/// names. Imports are listed when their meeting is saved.
pub fn owner_of_job(kind: &str, key: &str) -> Option<Owner> {
    use crate::queue::*;
    let before = |sep: char| key.split(sep).next().unwrap_or(key);
    let session = match kind {
        RECORD_FINAL_KIND => Some(key),
        RECORD_PROVISIONAL_KIND => Some(before('@')),
        _ => None,
    };
    if let Some(session) = session {
        return crate::lifecycle::is_session_id(session)
            .then(|| Owner::Session(session.to_owned()));
    }
    let meeting = match kind {
        ENRICH_KIND | REPROCESS_KIND | VECTORS_KIND => key,
        TEMPLATE_KIND | TRANSLATE_KIND | CONFIRM_KIND | PLAYBACK_KIND => before('/'),
        _ => return None,
    };
    MeetingId::parse(meeting).ok().map(Owner::Meeting)
}

/// The mark of job `id`'s folder, with the capture journal its `input`
/// names, if any.
pub fn job_mark(id: &str, input: &serde_json::Value) -> Mark {
    Mark::Job {
        id: id.to_owned(),
        journal: input
            .get("journal_dir")
            .and_then(|v| v.as_str())
            .map(PathBuf::from),
    }
}

/// What an entry is, for the removals that take it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// The meeting's own folder: removed once nothing else is in it.
    Folder,
    /// `meeting.json`, `meeting.md`, a rendered template.
    Record,
    /// The meeting's own recording.
    Recording,
    /// Other files a record job placed in the meeting folder.
    Sidecar,
    /// A queue job folder, removed whole.
    Job,
    /// A playback cache file (cache store).
    PlaybackCache,
    /// A capture journal folder, removed whole (journal store).
    Journal,
}

impl Kind {
    /// Whether removing the recording alone takes it.
    pub fn is_recording(self) -> bool {
        matches!(self, Self::Recording | Self::PlaybackCache | Self::Journal)
    }
}

/// What an entry held when BroScribe made it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mark {
    /// A file: its length and the SHA-256 of its length, first and last
    /// MiB (the whole file when it is at most 2 MiB).
    File { len: u64, sha256: String },
    /// A file hashed in full (length + whole contents), for replaceable
    /// metadata and evidence so same-length middle edits are never missed.
    FullFile { len: u64, sha256: String },
    /// A job reserved this path before writing. Until the writer supplies a
    /// content mark, cleanup can report the path but cannot remove it.
    UnfinishedStage,
    /// A folder BroScribe made for the owner.
    Folder,
    /// A record BroScribe rewrites on every save (`meeting.json`,
    /// `meeting.md`, a rendered template): an ordinary file at its path.
    Rewritten,
    /// A queue job folder whose record names this job ID (and, for a record
    /// job, the capture journal it reads).
    Job {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        journal: Option<PathBuf>,
    },
    /// A capture journal whose manifest names this session, start and
    /// library.
    Capture {
        session: String,
        started_at: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        library: Option<PathBuf>,
    },
}

impl Mark {
    pub fn is_file(&self) -> bool {
        matches!(self, Self::File { .. } | Self::FullFile { .. })
    }

    pub fn is_full_file(&self) -> bool {
        matches!(self, Self::FullFile { .. })
    }

    /// Byte length recorded by a file mark (`File` or `FullFile`).
    pub fn byte_len(&self) -> Option<u64> {
        match self {
            Self::File { len, .. } | Self::FullFile { len, .. } => Some(*len),
            _ => None,
        }
    }

    /// Whether this mark covers every byte of the file (either a `FullFile`
    /// mark, or a legacy `File` mark on a file within the un-sampled 2 MiB
    /// span). A sampled mark on a larger file is insufficient to overwrite.
    pub fn is_full_content(&self) -> bool {
        match self {
            Self::FullFile { .. } => true,
            Self::File { len, .. } => *len <= 2 * MARK_SPAN,
            _ => false,
        }
    }

    pub fn matches_bytes(&self, bytes: &[u8]) -> bool {
        match self {
            Self::FullFile { .. } => full_bytes_mark(bytes) == *self,
            Self::File { .. } => bytes_mark(bytes) == *self,
            _ => false,
        }
    }

    pub fn matches_file(&self, path: &Path) -> Result<bool> {
        match self {
            Self::FullFile { .. } => Ok(full_file_mark(path)? == *self),
            Self::File { .. } => Ok(file_mark(path)? == *self),
            _ => Ok(false),
        }
    }

    pub fn matches_handle(&self, path: &Path, file: &mut fs::File) -> Result<bool> {
        match self {
            Self::FullFile { .. } => Ok(full_handle_mark(path, file)? == *self),
            Self::File { .. } => Ok(handle_mark(path, file)? == *self),
            _ => Ok(false),
        }
    }
}

/// One item of a ledger, relative to its store's base folder.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub path: PathBuf,
    pub kind: Kind,
    pub mark: Mark,
    /// Full recording revision behind a playback copy with a readable name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recording_sha256: Option<String>,
    /// True for frozen pre-upgrade files, false for verified new files.
    /// Older ledgers omitted false, so absence retains the old fallback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub legacy: Option<bool>,
    /// Persisted OS file identity recorded when a recording is published.
    /// Absent in older ledgers; retiring a superseded recording requires both
    /// a matching full-content mark and this identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_id: Option<String>,
    /// For selected text or image crops. Older readers ignore this field and
    /// can still delete the meeting. Losing it never renews authorization.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visual_lifetime: Option<visual::Lifetime>,
    /// Only a live capture's journal entry can authorize the handoff of
    /// these exact bytes. Adoption carries it to the final job. An older
    /// writer dropping the receipt cancels the handoff.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visual_approval: Option<Mark>,
    /// Retire the approval before removing journal text. A retry can only
    /// remove these bytes, even if the clock has moved back since expiry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visual_expired: Option<Mark>,
}

impl Entry {
    fn new(path: PathBuf, kind: Kind, mark: Mark) -> Self {
        Self {
            path,
            kind,
            mark,
            recording_sha256: None,
            legacy: Some(false),
            file_id: None,
            visual_lifetime: None,
            visual_approval: None,
            visual_expired: None,
        }
    }

    fn legacy(path: PathBuf, kind: Kind, mark: Mark) -> Self {
        Self {
            legacy: Some(true),
            ..Self::new(path, kind, mark)
        }
    }
}

/// Whether `entry` in `ledger` is frozen legacy audio (created by an older
/// version of BroScribe, or synthesised by migration for pre-existing files).
pub fn is_legacy_entry(ledger: &Ledger, entry: &Entry) -> bool {
    // Older captures were marked current but did not record the published
    // file identity. Session adoption distinguishes them from imports.
    (entry.kind == Kind::Recording && entry.file_id.is_none() && !ledger.sessions.is_empty())
        || is_legacy_mark(ledger, entry)
}

// Older releases recorded creation marks before they recorded physical identities.
fn is_legacy_mark(ledger: &Ledger, entry: &Entry) -> bool {
    entry
        .legacy
        .unwrap_or(ledger.migrated && matches!(entry.kind, Kind::Recording | Kind::Journal))
}

/// Provenance of a meeting's owned recording for Storage retention.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecordingOrigin {
    /// Created by this version and listed as non-legacy in the meeting's library ledger.
    CurrentVersion,
    /// Created before the upgrade; never removed by BroScribe.
    Legacy,
    /// The meeting's library ledger is damaged, unreadable, or awaiting repair.
    LedgerUnreadable,
}

/// Whether `meeting`'s owned recording was created by this version or is frozen
/// legacy audio. Never treats a damaged or repair-blocked ledger as legacy.
pub fn recording_origin(
    lib: &crate::library::Library,
    dir: &Path,
    meeting: &crate::schema::Meeting,
) -> Result<RecordingOrigin> {
    let Some(owned) = crate::lifecycle::owned_recording_file(dir, meeting) else {
        return Ok(RecordingOrigin::CurrentVersion);
    };
    let store = Store::library(lib.root());
    let owner = Owner::Meeting(meeting.id.clone());
    let file = store.file(&owner);
    if store.awaiting_repair(&file) {
        return Ok(RecordingOrigin::LedgerUnreadable);
    }
    let pending_repair = crate::cleanup::pending_entries(lib.root())?
        .iter()
        .flat_map(|entry| &entry.items)
        .any(|item| item.path == file && migrate::needs_original_ledger(&store, &file, item));
    if pending_repair {
        return Ok(RecordingOrigin::LedgerUnreadable);
    }
    let ledger = match store.read(&owner) {
        Ok(Some(ledger)) => ledger,
        Ok(None) => return Ok(RecordingOrigin::Legacy),
        Err(_) => return Ok(RecordingOrigin::LedgerUnreadable),
    };
    if ledger.only_jobs() {
        return Ok(RecordingOrigin::Legacy);
    }
    let mut rebased = ledger.clone();
    let _ = store.rebase_meeting(&mut rebased, dir);
    let owned_id = crate::cleanup::path_identity(&owned);
    if let Some(entry) = rebased.entries.iter().find(|entry| {
        entry.kind == Kind::Recording
            && (store.resolve(entry) == owned
                || crate::cleanup::path_identity(&store.resolve(entry)) == owned_id)
    }) {
        return Ok(if is_legacy_entry(&rebased, entry) {
            RecordingOrigin::Legacy
        } else {
            RecordingOrigin::CurrentVersion
        });
    }
    if rebased.migrated {
        Ok(RecordingOrigin::Legacy)
    } else {
        Ok(RecordingOrigin::CurrentVersion)
    }
}

/// Manual deletion advice requires proof for the whole folder, including
/// files that the removal engine would otherwise leave in place.
pub(crate) fn meeting_folder_is_fully_listed(root: &Path, id: &MeetingId) -> bool {
    let store = Store::library(root);
    let owner = Owner::Meeting(id.clone());
    if store.awaiting_repair(&store.file(&owner)) {
        return false;
    }
    let Ok(Some(ledger)) = store.read(&owner) else {
        return false;
    };
    let Ok(dir) = crate::library::Library::open_existing(root).and_then(|lib| lib.meeting_dir(id))
    else {
        return false;
    };
    let Ok(Some(boundary)) = StoreRoot::open(root) else {
        return false;
    };
    let mut paths = vec![dir];
    while let Some(path) = paths.pop() {
        let Some(entry) = ledger
            .entries
            .iter()
            .find(|entry| store.resolve(entry) == path)
        else {
            return false;
        };
        if ledger.migrated || is_legacy_entry(&ledger, entry) {
            return false;
        }
        let accepts = match entry.kind {
            Kind::Folder => fs::Metadata::is_dir,
            Kind::Record | Kind::Recording | Kind::Sidecar => fs::Metadata::is_file,
            _ => return false,
        };
        let Ok(Some(checked)) = boundary.check(&path, accepts) else {
            return false;
        };
        if entry.kind == Kind::Folder {
            let Ok(children) = crate::cleanup::entries(&checked) else {
                return false;
            };
            paths.extend(
                children
                    .into_iter()
                    .map(|child| path.join(child.file_name())),
            );
        } else if entry.mark.is_file() {
            if !entry.mark.matches_file(&checked).unwrap_or(false) {
                return false;
            }
        } else if mark_of(&checked, entry.kind).ok().as_ref() != Some(&entry.mark) {
            return false;
        }
    }
    true
}

fn plain_relative(path: &Path) -> bool {
    path.components().all(|c| matches!(c, Component::Normal(_)))
        && path.to_str().is_some_and(|path| {
            path.split(std::path::is_separator).all(|part| {
                matches!(
                    Path::new(part).components().next(),
                    Some(Component::Normal(_))
                )
            })
        })
}

/// What follows meeting `id`'s own folder (`<year>/<month>/<name>-<id>`)
/// in `parts`, when they lie in it.
fn own_folder<'a, 'b>(parts: &'a [&'b str], id: &MeetingId) -> Option<&'a [&'b str]> {
    let digits = |s: &str, n| s.len() == n && s.bytes().all(|b| b.is_ascii_digit());
    match parts {
        [year, month, folder, inside @ ..]
            if digits(year, 4)
                && digits(month, 2)
                && crate::lifecycle::meeting_id_of_folder(Path::new(folder)).as_ref()
                    == Some(id) =>
        {
            Some(inside)
        }
        _ => None,
    }
}

/// The ledger of one owner in one store.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ledger {
    pub version: u32,
    pub owner: Owner,
    /// Built from existing files by the upgrade (rule 4), not as they were
    /// created.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub migrated: bool,
    /// A session's published meeting: what it records next is the
    /// meeting's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meeting: Option<MeetingId>,
    /// A meeting's recording sessions, whose ledgers point at it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sessions: Vec<String>,
    /// When the startup playback sweep first observed this meeting's folder
    /// gone; cleared if the folder returns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orphan_since: Option<DateTime<FixedOffset>>,
    /// Capture identity whose final save kept the journal when `.broscribe-saved.json`
    /// could not be created because an unrelated file occupied that name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub saved_capture: Option<Mark>,
    #[serde(default)]
    pub entries: Vec<Entry>,
}

impl Ledger {
    pub fn new(owner: Owner) -> Self {
        Self {
            version: VERSION,
            owner,
            migrated: false,
            meeting: None,
            sessions: Vec::new(),
            orphan_since: None,
            saved_capture: None,
            entries: Vec::new(),
        }
    }

    fn put(&mut self, entry: Entry) {
        match self.entries.iter_mut().find(|e| e.path == entry.path) {
            Some(old) => *old = entry,
            None => self.entries.push(entry),
        }
    }

    fn only_jobs(&self) -> bool {
        self.entries.iter().all(|entry| entry.kind == Kind::Job)
    }

    pub(crate) fn meeting_folders(&self) -> impl Iterator<Item = &Path> {
        self.entries.iter().filter_map(|entry| {
            let Owner::Meeting(id) = &self.owner else {
                return None;
            };
            (entry.kind == Kind::Folder
                && entry.mark == Mark::Folder
                && entry.path.components().count() == 3
                && crate::lifecycle::meeting_id_of_folder(&entry.path).as_ref() == Some(id))
            .then_some(entry.path.as_path())
        })
    }
}

/// How an entry compares with what is on disk now.
#[derive(Debug)]
pub enum Check {
    /// It is what BroScribe made.
    Matches,
    /// Something else is there now.
    Changed,
    Missing,
    /// It could not be looked at.
    Unreadable(Error),
}

/// What the startup sweep may do with an entry in a verified playback ledger.
pub enum PlaybackSweepEntry {
    Eligible,
    Missing,
    Keep(crate::cleanup::Left),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum StoreKind {
    Library,
    Cache,
    Journal,
}

/// A folder of ledgers and the folder their entries are relative to.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Store {
    base: PathBuf,
    dir: PathBuf,
    kind: StoreKind,
}

/// The repair obligation of ledger `file`, beside it: `<owner key>.repair`.
/// A pending request asking to restore the ledger writes it, and it stays
/// when the request is dismissed. It lists the digest of every ledger
/// BroScribe itself wrote there since, so no later writer satisfies it; only
/// a readable ledger BroScribe did not write (the restored original) does.
pub fn repair_file(file: &Path) -> PathBuf {
    file.with_extension(REPAIR_EXT)
}

const REPAIR_EXT: &str = "repair";

#[derive(Debug, Default, Serialize, Deserialize)]
struct Repair {
    /// SHA-256 of ledger contents that do not restore the original.
    written: Vec<String>,
}

/// Records that ledger `file` must be restored before anything it may list
/// is removed. A ledger rejected for what it lists is restored by fixing
/// those files, so its bytes still count; a library meeting ledger without
/// its folder (a writer's, from before obligations) never does.
pub(crate) fn require_repair(file: &Path) -> Result<()> {
    let ledger = file
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_suffix(".json"))
        .and_then(Owner::parse);
    let marker = repair_file(file);
    if ledger.is_none() {
        return Ok(());
    }
    if crate::cleanup::present(&marker)? {
        return Ok(());
    }
    let mut repair = Repair::default();
    let library = file
        .parent()
        .and_then(Path::file_name)
        .is_some_and(|name| name == LIBRARY_DIR);
    // inspected: an unreadable or absent ledger still gets a conservative obligation
    if library
        && let Ok(bytes) = fs::read(file)
        && let Ok(parsed) = serde_json::from_slice::<Ledger>(&bytes)
        && matches!(parsed.owner, Owner::Meeting(_))
        && parsed.meeting_folders().next().is_none()
    {
        repair.written.push(crate::schema::sha256_hex(&bytes));
    }
    if let Some(dir) = file.parent() {
        fsutil::create_dir_durable(dir)?;
    }
    fsutil::write_json_atomic(&marker, &repair)
}

/// A library's key in a profile store: the start of the SHA-256 of its
/// canonical path.
pub fn library_key(library_root: &Path) -> String {
    let root = library_root
        .canonicalize()
        .unwrap_or_else(|_| library_root.to_owned());
    let digest = crate::schema::sha256_hex(root.to_string_lossy().as_bytes());
    digest[..16].to_owned()
}

impl Store {
    pub fn library(root: &Path) -> Self {
        Self {
            base: root.to_owned(),
            dir: root.join(LIBRARY_DIR),
            kind: StoreKind::Library,
        }
    }

    pub fn cache(cache_dir: &Path, library_root: &Path) -> Self {
        Self {
            base: cache_dir.to_owned(),
            dir: cache_dir.join(CACHE_DIR).join(library_key(library_root)),
            kind: StoreKind::Cache,
        }
    }

    pub fn journal(journal_root: &Path, library_root: &Path) -> Self {
        Self {
            base: journal_root.to_owned(),
            dir: journal_root
                .join(JOURNAL_DIR)
                .join(library_key(library_root)),
            kind: StoreKind::Journal,
        }
    }

    pub fn base(&self) -> &Path {
        &self.base
    }

    /// The ledger file of `owner`.
    pub fn file(&self, owner: &Owner) -> PathBuf {
        self.dir.join(format!("{}.json", owner.key()))
    }

    /// The path an entry names.
    pub fn resolve(&self, entry: &Entry) -> PathBuf {
        self.base.join(&entry.path)
    }

    fn relative(&self, path: &Path) -> Result<PathBuf> {
        let rel = path.strip_prefix(&self.base).map_err(|_| {
            Error::Internal(format!(
                "{} is outside {}",
                path.display(),
                self.base.display()
            ))
        })?;
        if !plain_relative(rel) {
            return Err(Error::Internal(format!(
                "{} is no plain path below {}",
                path.display(),
                self.base.display()
            )));
        }
        Ok(rel.to_owned())
    }

    /// Whether ledger `file` of this store still awaits its repair
    /// ([`repair_file`]): anything it may list stays in place until then.
    pub fn awaiting_repair(&self, file: &Path) -> bool {
        let marker = repair_file(file);
        match crate::cleanup::present(&marker) {
            Ok(false) => false,
            // inspected: an obligation that cannot be read still stands
            Ok(true) => fsutil::read_json::<Repair>(&marker)
                .map_or(true, |repair| !self.restored(file, &repair)),
            Err(_) => true,
        }
    }

    /// A readable ledger BroScribe did not write since the obligation.
    fn restored(&self, file: &Path, repair: &Repair) -> bool {
        // inspected: a ledger that cannot be read is not restored
        let Ok(bytes) = fs::read(file) else {
            return false;
        };
        if repair.written.contains(&crate::schema::sha256_hex(&bytes)) {
            return false;
        }
        self.read_file(file).is_ok()
    }

    /// Before BroScribe writes `bytes` as ledger `file`: an obligation the
    /// restored original met goes; otherwise these contents join it.
    fn note_repair_write(&self, file: &Path, bytes: &[u8]) -> Result<()> {
        let marker = repair_file(file);
        if !crate::cleanup::present(&marker)? {
            return Ok(());
        }
        // inspected: an unreadable obligation is started again, never dropped
        let (mut repair, readable) = match fsutil::read_json::<Repair>(&marker) {
            Ok(repair) => (repair, true),
            Err(_) => (Repair::default(), false),
        };
        if !readable || !self.restored(file, &repair) {
            repair.written.push(crate::schema::sha256_hex(bytes));
            return fsutil::write_json_atomic(&marker, &repair);
        }
        match fs::remove_file(&marker) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
            Err(e) => Err(Error::io_at(&marker, e)),
        }
    }

    /// The ledger of `owner`; `None` when it has none.
    pub fn read(&self, owner: &Owner) -> Result<Option<Ledger>> {
        let path = self.file(owner);
        match self.read_file(&path) {
            Ok(ledger) if &ledger.owner == owner => Ok(Some(ledger)),
            Ok(_) => Err(Error::Schema(format!(
                "{}: the file records name another owner",
                path.display()
            ))),
            Err(Error::NotFound(_)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn read_file(&self, file: &Path) -> Result<Ledger> {
        let missing = || Error::NotFound(file.display().to_string());
        let root = StoreRoot::open(&self.base)?.ok_or_else(missing)?;
        let path = root
            .check(file, fs::Metadata::is_file)
            .map_err(|(path, why)| Error::Schema(format!("{}: {}", path.display(), why.words())))?
            .ok_or_else(missing)?;
        let ledger: Ledger = fsutil::read_json(&path).map_err(|error| match error {
            Error::Io { .. } => Error::Schema(error.to_string()),
            other => other,
        })?;
        let owner = file
            .file_stem()
            .and_then(|name| name.to_str())
            .and_then(Owner::parse);
        if owner.as_ref() != Some(&ledger.owner) {
            return Err(Error::Schema(format!(
                "{}: the file records name another owner",
                file.display()
            )));
        }
        self.validate(file, &ledger)?;
        Ok(ledger)
    }

    /// Only what the ledger file says: whether a listed path goes through a
    /// link on disk is checked per entry ([`check`]), so a link leaves its
    /// own entries in place and nothing else.
    fn validate(&self, file: &Path, ledger: &Ledger) -> Result<()> {
        let damaged = |reason: &str| Error::Schema(format!("{}: {reason}", file.display()));
        if ledger.version != VERSION {
            return Err(damaged("unsupported version of the file records"));
        }
        if !ledger
            .sessions
            .iter()
            .all(|id| crate::lifecycle::is_session_id(id))
        {
            return Err(damaged("the file records contain an invalid session ID"));
        }
        if let Some(mark) = &ledger.saved_capture {
            let valid = self.kind == StoreKind::Journal
                && matches!(
                    mark,
                    Mark::Capture { session, .. }
                        if crate::lifecycle::is_session_id(session)
                            && match &ledger.owner {
                                Owner::Session(own) => own == session,
                                Owner::Meeting(_) => ledger.sessions.contains(session),
                            }
                );
            if !valid {
                return Err(damaged("the file records contain an invalid saved capture"));
            }
        }
        if !ledger
            .entries
            .iter()
            .all(|entry| plain_relative(&entry.path) && self.accepts(ledger, entry))
        {
            return Err(damaged("the file records contain an invalid entry"));
        }
        Ok(())
    }

    /// Whether `entry` is of a kind this store holds, with its mark, at the
    /// one place that kind lives for the ledger's owner: the meeting's own
    /// folder, a queue job folder, a playback cache file, or the journal of
    /// one of the ledger's own sessions.
    fn accepts(&self, ledger: &Ledger, entry: &Entry) -> bool {
        let Some(parts) = entry
            .path
            .iter()
            .map(|part| part.to_str())
            .collect::<Option<Vec<_>>>()
        else {
            return false;
        };
        let meeting = match &ledger.owner {
            Owner::Meeting(id) if self.kind == StoreKind::Library => own_folder(&parts, id),
            _ => None,
        };
        if entry.recording_sha256.as_deref().is_some_and(|sha| {
            entry.kind != Kind::PlaybackCache
                || !matches!(ledger.owner, Owner::Meeting(_))
                || !crate::cleanup::is_sha256(sha)
        }) {
            return false;
        }
        match (entry.kind, &entry.mark) {
            (Kind::Folder, Mark::Folder) => {
                matches!(meeting, Some([] | [crate::paths::MEETING_TEMPLATES_DIR]))
            }
            (
                Kind::Record,
                mark @ (Mark::Rewritten | Mark::File { .. } | Mark::FullFile { .. }),
            ) => match meeting {
                Some([name]) if matches!(mark, Mark::Rewritten) => {
                    [crate::paths::MEETING_JSON, crate::paths::MEETING_MD].contains(name)
                }
                Some([crate::paths::MEETING_TEMPLATES_DIR, name]) => name
                    .strip_suffix(".md")
                    .is_some_and(|id| crate::templates::validate_id(id).is_ok()),
                _ => false,
            },
            (Kind::Recording | Kind::Sidecar, Mark::File { .. } | Mark::FullFile { .. }) => {
                meeting.is_some_and(|inside| !inside.is_empty())
            }
            (Kind::PlaybackCache, Mark::File { .. }) => {
                self.kind == StoreKind::Cache
                    && matches!(parts[..], [crate::retention::PLAYBACK_CACHE_DIR, _])
            }
            (Kind::Journal, Mark::Capture { session, .. }) => {
                self.kind == StoreKind::Journal
                    && parts == [session.as_str()]
                    && crate::lifecycle::is_session_id(session)
                    && match &ledger.owner {
                        Owner::Session(own) => own == session,
                        Owner::Meeting(_) => ledger.sessions.contains(session),
                    }
            }
            (Kind::Job, Mark::Job { id, .. })
                if self.kind == StoreKind::Library && crate::queue::JobId::parse(id).is_ok() =>
            {
                let queue = Path::new(crate::paths::QUEUE_DIR);
                entry.path == queue.join(id)
                    || (entry.path.parent()
                        == Some(queue.join(crate::queue::Queue::QUARANTINE_DIR).as_path())
                        && entry
                            .path
                            .file_name()
                            .and_then(|name| name.to_str())
                            .and_then(|name| name.strip_prefix(id)?.strip_prefix('-'))
                            .is_some_and(|stamp| stamp.parse::<i64>().is_ok()))
            }
            _ => false,
        }
    }

    /// Saves `ledger`.
    pub fn write(&self, ledger: &Ledger) -> Result<()> {
        fsutil::create_dir_durable(&self.dir)?;
        let file = self.file(&ledger.owner);
        let mut bytes = serde_json::to_vec_pretty(ledger)
            .map_err(|e| Error::Internal(format!("serialising {}: {e}", file.display())))?;
        bytes.push(b'\n');
        self.note_repair_write(&file, &bytes)?;
        fsutil::write_atomic(&file, &bytes)
    }

    /// Changes `owner`'s ledger (a new one when it has none). A session
    /// whose meeting is published records into the meeting's ledger.
    pub fn update(&self, owner: &Owner, f: impl FnOnce(&mut Ledger)) -> Result<()> {
        let mut owner = owner.clone();
        if let Owner::Session(_) = owner
            && let Some(meeting) = self.read(&owner)?.and_then(|l| l.meeting)
        {
            owner = Owner::Meeting(meeting);
        }
        let mut ledger = self.read(&owner)?.unwrap_or_else(|| Ledger::new(owner));
        f(&mut ledger);
        self.write(&ledger)
    }

    /// Lists `path`, which BroScribe just made for `owner`, with its mark now.
    pub fn record(&self, owner: &Owner, path: &Path, kind: Kind) -> Result<()> {
        let mark = mark_of(path, kind)?;
        self.record_mark(owner, path, kind, mark)
    }

    /// Lists `path` for `owner` with `mark`.
    pub fn record_mark(&self, owner: &Owner, path: &Path, kind: Kind, mark: Mark) -> Result<()> {
        let path = self.relative(path)?;
        self.update(owner, |ledger| ledger.put(Entry::new(path, kind, mark)))
    }

    /// Lists `path` for `owner` with both its content `mark` and the published
    /// destination's OS [`crate::cleanup::FileIdentity`].
    pub fn record_owned_mark(
        &self,
        owner: &Owner,
        path: &Path,
        kind: Kind,
        mark: Mark,
        identity: crate::cleanup::FileIdentity,
    ) -> Result<()> {
        let path = self.relative(path)?;
        let mut entry = Entry::new(path, kind, mark);
        entry.file_id = Some(identity.to_journal());
        self.update(owner, |ledger| ledger.put(entry))
    }

    /// Lists a newly published playback copy with its recording revision and
    /// the mark of the copy itself. The caller holds the library write lock.
    pub fn record_playback(
        &self,
        meeting: &MeetingId,
        path: &Path,
        mark: Mark,
        recording_sha256: String,
    ) -> Result<()> {
        let path = self.relative(path)?;
        self.update(&Owner::Meeting(meeting.clone()), |ledger| {
            ledger.put(Entry {
                recording_sha256: Some(recording_sha256),
                ..Entry::new(path, Kind::PlaybackCache, mark)
            });
        })
    }

    /// Lists the destination before a job is quarantined, so a failed move
    /// still leaves the original listed and a successful move is tracked.
    pub(crate) fn list_quarantined_job(&self, from: &Path, to: &Path) -> Result<()> {
        let (from, to) = (self.relative(from)?, self.relative(to)?);
        for owner in self.owners()? {
            let Some(mut ledger) = self.read(&owner)? else {
                continue;
            };
            if let Some(entry) = ledger
                .entries
                .iter()
                .find(|e| e.kind == Kind::Job && e.path == from)
            {
                ledger.put(Entry {
                    path: to.clone(),
                    ..entry.clone()
                });
                self.write(&ledger)?;
            }
        }
        Ok(())
    }

    /// Moves a meeting's existing evidence when its folder moves. The caller
    /// holds the library write lock and has found the folder by meeting ID.
    pub fn relocate_meeting(&self, id: &MeetingId, dir: &Path) -> Result<()> {
        if let Some(mut ledger) = self.read(&Owner::Meeting(id.clone()))? {
            self.relocate_meeting_ledger(&mut ledger, dir)?;
        }
        Ok(())
    }

    pub(crate) fn relocate_meeting_ledger(&self, ledger: &mut Ledger, dir: &Path) -> Result<bool> {
        if !ledger.only_jobs() && self.rebase_meeting(ledger, dir)? {
            self.write(ledger)?;
            return Ok(true);
        }
        Ok(false)
    }

    /// Creation evidence entry (mark and optional published file identity)
    /// for this owner's unchanged item.
    pub fn current_entry(&self, owner: &Owner, path: &Path, kind: Kind) -> Option<Entry> {
        self.matching_entry(owner, path, kind, is_legacy_entry)
    }

    /// Content evidence for verifying a save, never authority to remove or replace audio.
    pub fn recording_mark_matches(&self, owner: &Owner, path: &Path) -> bool {
        self.matching_entry(owner, path, Kind::Recording, is_legacy_mark)
            .is_some_and(|entry| entry.mark.is_file())
    }

    fn matching_entry(
        &self,
        owner: &Owner,
        path: &Path,
        kind: Kind,
        legacy: fn(&Ledger, &Entry) -> bool,
    ) -> Option<Entry> {
        if self.awaiting_repair(&self.file(owner)) {
            return None;
        }
        let ledger = self.read(owner).ok()??;
        ledger.entries.iter().find_map(|entry| {
            (entry.kind == kind
                && self.resolve(entry) == path
                && !legacy(&ledger, entry)
                && matches!(check(self, entry), Check::Matches))
            .then(|| entry.clone())
        })
    }

    /// Creation evidence for this owner's unchanged item.
    pub fn current_mark(&self, owner: &Owner, path: &Path, kind: Kind) -> Option<Mark> {
        self.current_entry(owner, path, kind)
            .map(|entry| entry.mark)
    }

    /// Reads a meeting's saved sidecar (`captions.jsonl`, `roster.json`) when
    /// it can be used for speaker naming:
    /// - listed for this meeting with a matching full-content, non-legacy mark
    ///   (rebasing a renamed meeting folder in memory without writing); or
    /// - unlisted in a pre-upgrade meeting (no ledger yet, job-only ledger, or
    ///   migrated ledger with no entry for this path), never when the ledger is
    ///   damaged or awaiting repair.
    ///
    /// Always reads inside the library root without following links, and never
    /// changes what removal may delete.
    pub fn read_meeting_sidecar(
        &self,
        meeting: &MeetingId,
        dir: &Path,
        name: &str,
    ) -> Option<Vec<u8>> {
        // The pre-upgrade fallback is only for speaker evidence. It must
        // never grant access to visual text or other unlisted sidecars.
        if self.kind != StoreKind::Library || !matches!(name, "captions.jsonl" | "roster.json") {
            return None;
        }
        let path = dir.join(name);
        let owner = Owner::Meeting(meeting.clone());
        let file = self.file(&owner);
        if self.awaiting_repair(&file) {
            return None;
        }
        let expected = match self.read(&owner) {
            Ok(Some(mut ledger)) if !ledger.only_jobs() => {
                if self.rebase_meeting(&mut ledger, dir).is_err() {
                    return None;
                }
                if let Some(entry) = ledger
                    .entries
                    .iter()
                    .find(|entry| self.resolve(entry) == path)
                {
                    if entry.kind != Kind::Sidecar
                        || is_legacy_entry(&ledger, entry)
                        || !entry.mark.is_full_content()
                    {
                        return None;
                    }
                    Some(entry.mark.clone())
                } else if ledger.migrated {
                    None
                } else {
                    return None;
                }
            }
            Ok(_) => {
                let pending_repair = crate::cleanup::pending_entries(&self.base)
                    .map(|entries| {
                        entries.iter().flat_map(|entry| &entry.items).any(|item| {
                            item.path == file && migrate::needs_original_ledger(self, &file, item)
                        })
                    })
                    .unwrap_or(true);
                if pending_repair
                    || crate::lifecycle::meeting_id_of_folder(dir).as_ref() != Some(meeting)
                {
                    return None;
                }
                None
            }
            Err(_) => return None,
        };
        let bound = StoreRoot::open(&self.base).ok()??;
        if expected.is_none() {
            let record = dir.join(crate::paths::MEETING_JSON);
            let _ = bound.check(&record, fs::Metadata::is_file).ok()??;
            let (bytes, _) = bound.read_marked_bytes(&record).ok()??;
            let record =
                crate::schema::migrate_meeting(serde_json::from_slice(&bytes).ok()?).ok()?;
            if record.ledger_tracked || &record.id != meeting {
                return None;
            }
        }
        let _ = bound.check(&path, fs::Metadata::is_file).ok()??;
        let (bytes, _) = bound.read_marked_bytes(&path).ok()??;
        if let Some(mark) = expected
            && !mark.matches_bytes(&bytes)
        {
            return None;
        }
        Some(bytes)
    }

    pub(crate) fn template_preflight_mark(
        &self,
        root: &StoreRoot,
        ledger: Option<&Ledger>,
        awaiting_repair: bool,
        path: &Path,
        prove_legacy: impl FnOnce() -> Result<Option<Mark>>,
    ) -> Result<TemplatePreflight> {
        if !crate::cleanup::present(path)? {
            return Ok(TemplatePreflight {
                mark: None,
                version: None,
            });
        }
        if awaiting_repair {
            return Err(write_conflict(path));
        }
        let Some(ledger) = ledger else {
            return Err(write_conflict(path));
        };
        let Some(entry) = ledger.entries.iter().find(|entry| {
            entry.kind == Kind::Record
                && self.resolve(entry) == path
                && !is_legacy_entry(ledger, entry)
        }) else {
            return Err(write_conflict(path));
        };
        if matches!(entry.mark, Mark::Rewritten) {
            let Some(mark) = prove_legacy()?.filter(Mark::is_full_content) else {
                return Err(write_conflict(path));
            };
            return Ok(TemplatePreflight {
                mark: Some(mark),
                version: None,
            });
        }
        if entry.mark.is_full_content() {
            let before = root.file_version(path);
            if matches!(check_with_root(root, self, entry), Check::Matches) {
                let after = root.file_version(path);
                return Ok(TemplatePreflight {
                    mark: Some(entry.mark.clone()),
                    version: before.filter(|v| after == Some(*v)),
                });
            }
        }
        Err(write_conflict(path))
    }

    /// Only the directory prefix changes. In particular, keep the old file
    /// marks so the removal planner can still detect changed files.
    fn rebase_meeting(&self, ledger: &mut Ledger, dir: &Path) -> Result<bool> {
        let to = self.relative(dir)?;
        let ambiguous = || {
            Error::Schema(format!(
                "{}: the meeting folder is unclear in the file records",
                dir.display()
            ))
        };
        let from = {
            let mut folders = ledger.meeting_folders();
            let from = folders.next().ok_or_else(ambiguous)?.to_owned();
            if folders.next().is_some() {
                return Err(ambiguous());
            }
            from
        };
        if from == to {
            return Ok(false);
        }
        if crate::lifecycle::meeting_id_of_folder(&from)
            != crate::lifecycle::meeting_id_of_folder(&to)
            || crate::cleanup::present(&self.base.join(&from))?
            || ledger
                .entries
                .iter()
                .any(|entry| entry.path.starts_with(&to))
        {
            return Err(ambiguous());
        }
        for entry in &mut ledger.entries {
            if entry.path == from {
                entry.path.clone_from(&to);
            } else if let Ok(suffix) = entry.path.strip_prefix(&from) {
                entry.path = to.join(suffix);
            }
        }
        Ok(true)
    }

    /// Moves what session `session` recorded into `meeting`'s ledger and
    /// leaves the session pointing at the meeting.
    pub fn adopt(&self, session: &str, meeting: &MeetingId) -> Result<()> {
        let owner = Owner::Session(session.to_owned());
        let mut ledger = self.read(&owner)?.unwrap_or_else(|| Ledger::new(owner));
        if ledger.meeting.as_ref() == Some(meeting) && ledger.entries.is_empty() {
            return Ok(());
        }
        let entries = std::mem::take(&mut ledger.entries);
        let target = Owner::Meeting(meeting.clone());
        let mut adopted = self.read(&target)?.unwrap_or_else(|| Ledger::new(target));
        for entry in entries {
            adopted.put(entry);
        }
        if !adopted.sessions.iter().any(|s| s == session) {
            adopted.sessions.push(session.to_owned());
        }
        self.write(&adopted)?;
        ledger.meeting = Some(meeting.clone());
        self.write(&ledger)
    }

    /// The owners with a ledger in this store (this library's).
    pub fn owners(&self) -> Result<Vec<Owner>> {
        let mut owners = Vec::new();
        let entries = match fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(owners),
            Err(e) => return Err(Error::io_at(&self.dir, e)),
        };
        for entry in entries {
            let entry = entry.map_err(|e| Error::io_at(&self.dir, e))?;
            let name = entry.file_name();
            // inspected: a file name, not I/O
            if let Some(owner) = name
                .to_str()
                .and_then(|n| n.strip_suffix(".json"))
                .and_then(Owner::parse)
            {
                owners.push(owner);
            }
        }
        owners.sort();
        Ok(owners)
    }

    /// Paths listed by readable ledgers, including peer libraries' reservations
    /// when lists refer to one shared playback directory.
    pub fn reserved_paths(&self) -> ReservedPaths {
        let mut paths = self.peer_playback_paths();
        self.add_reservations(&mut paths);
        paths
    }

    /// Classify a listed playback copy for the sweep and its Activity receipt.
    /// The caller verifies the owner ledger and handles the orphan grace period.
    pub fn playback_sweep_entry(
        &self,
        ledger: &Ledger,
        entry: &Entry,
        peers: &ReservedPaths,
    ) -> PlaybackSweepEntry {
        use crate::cleanup::Left;

        let path = self.resolve(entry);
        let legacy = if is_legacy_entry(ledger, entry) {
            Some(Left::LegacyAudio)
        } else if !entry
            .path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(crate::ops::is_readable_playback_cache_name)
        {
            Some(Left::LegacyPlayback)
        } else {
            None
        };
        if let Some(reason) = legacy {
            return if crate::cleanup::present_or_unknown(&path) {
                PlaybackSweepEntry::Keep(reason)
            } else {
                PlaybackSweepEntry::Missing
            };
        }

        match check(self, entry) {
            Check::Missing => PlaybackSweepEntry::Missing,
            Check::Changed | Check::Unreadable(_) => PlaybackSweepEntry::Keep(Left::Changed),
            Check::Matches if peers.contains(&path) => PlaybackSweepEntry::Keep(Left::Shared),
            Check::Matches => PlaybackSweepEntry::Eligible,
        }
    }

    /// Other libraries' reservations in this profile's playback directory.
    pub fn peer_playback_paths(&self) -> ReservedPaths {
        let mut paths = ReservedPaths::default();
        if self.kind == StoreKind::Cache
            && let Some(parent) = self.dir.parent()
            && let Ok(dirs) = fs::read_dir(parent)
        {
            for entry in dirs.flatten() {
                let dir = entry.path();
                if dir != self.dir && entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                    Self {
                        dir,
                        ..self.clone()
                    }
                    .add_reservations(&mut paths);
                }
            }
        }
        paths
    }

    fn add_reservations(&self, paths: &mut ReservedPaths) {
        for owner in self.owners().unwrap_or_default() {
            if let Ok(Some(ledger)) = self.read(&owner) {
                paths.0.extend(
                    ledger
                        .entries
                        .iter()
                        .map(|entry| crate::cleanup::path_identity(&self.resolve(entry))),
                );
            }
        }
    }
}

/// Paths reserved by readable ledgers in a store.
#[derive(Debug, Default)]
pub struct ReservedPaths(BTreeSet<PathBuf>);

impl ReservedPaths {
    pub fn contains(&self, path: &Path) -> bool {
        self.0.contains(&crate::cleanup::path_identity(path))
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// Keeps a saved meeting's ledger up to date: its folder, its records
/// and rendered templates. Only a meeting whose ledger exists (one
/// BroScribe created after ledgers) is listed here.
pub fn list_meeting_files(root: &Path, dir: &Path, meeting: &crate::schema::Meeting) -> Result<()> {
    let store = Store::library(root);
    let owner = Owner::Meeting(meeting.id.clone());
    let Some(mut ledger) = store.read(&owner)? else {
        return Ok(());
    };
    let before = ledger.clone();
    if ledger.only_jobs() || store.rebase_meeting(&mut ledger, dir).is_err() {
        // There is no unambiguous meeting folder whose ownership we can keep.
        return Ok(());
    }
    let templates = dir.join(crate::paths::MEETING_TEMPLATES_DIR);
    let keep = meeting
        .template_results
        .iter()
        .filter(|result| crate::templates::validate_id(&result.template_id).is_ok())
        .map(|result| templates.join(format!("{}.md", result.template_id)))
        .collect::<BTreeSet<_>>();
    if !store.awaiting_repair(&store.file(&owner))
        && let Some(bound) = StoreRoot::open(root)?
    {
        let mut stale = BTreeSet::new();
        for entry in &ledger.entries {
            let path = store.resolve(entry);
            if entry.kind == Kind::Record
                && entry.mark.is_file()
                && path.parent() == Some(&templates)
                && !keep.contains(&path)
                && !is_legacy_entry(&ledger, entry)
            {
                match check_with_root(&bound, &store, entry) {
                    Check::Missing => {}
                    Check::Matches => {
                        if !bound.remove_file(&path, &entry.mark)? {
                            continue;
                        }
                    }
                    Check::Changed | Check::Unreadable(_) => continue,
                }
                stale.insert(entry.path.clone());
            }
        }
        ledger.entries.retain(|entry| !stale.contains(&entry.path));
        if keep.is_empty()
            && ledger
                .entries
                .iter()
                .any(|entry| entry.kind == Kind::Folder && store.resolve(entry) == templates)
            && let Ok(Some(folder)) = bound.check(&templates, fs::Metadata::is_dir)
            && fs::remove_dir(folder).is_ok()
        {
            ledger
                .entries
                .retain(|entry| store.resolve(entry) != templates);
        }
    }
    let mut put = |path: &Path, kind: Kind, mark: Mark| -> Result<()> {
        let path = store.relative(path)?;
        if !ledger.entries.iter().any(|e| e.path == path) {
            ledger.put(Entry::new(path, kind, mark));
        }
        Ok(())
    };
    put(dir, Kind::Folder, Mark::Folder)?;
    put(
        &dir.join(crate::paths::MEETING_JSON),
        Kind::Record,
        Mark::Rewritten,
    )?;
    put(
        &dir.join(crate::paths::MEETING_MD),
        Kind::Record,
        Mark::Rewritten,
    )?;
    if !keep.is_empty() {
        put(&templates, Kind::Folder, Mark::Folder)?;
    }
    if ledger != before {
        store.write(&ledger)?;
    }
    Ok(())
}

/// Persist a new canonical record's path before it can become visible.
pub(crate) fn reserve_meeting_record(root: &Path, dir: &Path, id: &MeetingId) -> Result<()> {
    let store = Store::library(root);
    let owner = Owner::Meeting(id.clone());
    if let Some(mut ledger) = store.read(&owner)?
        && !ledger.only_jobs()
    {
        // A recovered recording may only have entries for audio placed
        // during retry. Reserve the record without claiming the folder.
        if ledger.meeting_folders().next().is_some() {
            store.rebase_meeting(&mut ledger, dir)?;
        }
        let path = store.relative(&dir.join(crate::paths::MEETING_JSON))?;
        ledger.put(Entry::new(path, Kind::Record, Mark::Rewritten));
        store.write(&ledger)?;
    }
    Ok(())
}

/// The mark of what is at `path` now, for an entry of `kind`.
pub fn mark_of(path: &Path, kind: Kind) -> Result<Mark> {
    match kind {
        Kind::Folder => Ok(Mark::Folder),
        Kind::Job => {
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or_else(|| Error::Internal(format!("{} is no job folder", path.display())))?;
            Ok(Mark::Job {
                id: name.to_owned(),
                journal: None,
            })
        }
        Kind::Journal => capture_mark(path),
        Kind::Record => Ok(Mark::Rewritten),
        Kind::Recording | Kind::Sidecar | Kind::PlaybackCache => file_mark(path),
    }
}

fn open_file_for_mark(path: &Path) -> Result<fs::File> {
    let meta = fs::symlink_metadata(path).map_err(|e| Error::io_at(path, e))?;
    if !meta.is_file() {
        return Err(Error::InvalidInput(format!(
            "{} is not an ordinary file",
            path.display()
        )));
    }
    fs::File::open(path).map_err(|e| Error::io_at(path, e))
}

/// The mark of the regular file at `path`.
pub fn file_mark(path: &Path) -> Result<Mark> {
    let mut file = open_file_for_mark(path)?;
    opened_file_mark(path, &mut file)
}

/// Whether publication may replace an existing file. Missing names must
/// still be published exclusively.
pub fn check_file_write(path: &Path, expected: Option<&Mark>) -> Result<bool> {
    if !crate::cleanup::present(path)? {
        return Ok(false);
    }
    if let Some(expected) = expected
        && expected.is_full_content()
        && expected.matches_file(path).unwrap_or(false)
    {
        return Ok(true);
    }
    Err(write_conflict(path))
}

pub(crate) fn write_conflict(path: &Path) -> Error {
    Error::AlreadyExists(format!(
        "{} is unlisted or changed. Move it out of the way and retry",
        path.display()
    ))
}

/// Proves a regular template file matches what `meeting` renders for
/// `template_id` (without following symlinks) and returns its content mark.
pub(crate) fn prove_template_file(
    store: &StoreRoot,
    path: &Path,
    meeting: &crate::schema::Meeting,
    template_id: &str,
    people: &crate::render::PeopleLookup,
) -> Option<Mark> {
    let window_rev = crate::index::meeting_window_revision(meeting);
    let attr_rev = crate::ops::attribution_revision(meeting);
    prove_template_file_with_revisions(
        store,
        path,
        meeting,
        template_id,
        people,
        &window_rev,
        &attr_rev,
    )
}

pub(crate) fn prove_template_file_with_revisions(
    store: &StoreRoot,
    path: &Path,
    meeting: &crate::schema::Meeting,
    template_id: &str,
    people: &crate::render::PeopleLookup,
    window_rev: &str,
    attr_rev: &str,
) -> Option<Mark> {
    let result = meeting
        .template_results
        .iter()
        .rev()
        .find(|r| r.template_id == template_id)?;
    let Ok(Some(_)) = store.check(path, fs::Metadata::is_file) else {
        return None;
    };
    let Ok(Some((bytes, _))) = store.read_marked_bytes(path) else {
        return None;
    };
    use crate::render::{NameStyle, render_template_file_as_with_revisions};
    // v0.3.0 used machine-style labels for unnamed speakers in these files.
    [NameStyle::Markdown, NameStyle::JsonMarkdown]
        .into_iter()
        .any(|style| {
            bytes
                == render_template_file_as_with_revisions(
                    meeting, result, people, style, window_rev, attr_rev,
                )
                .as_bytes()
        })
        .then(|| full_bytes_mark(&bytes))
}

/// The mark of the bytes behind an open handle (read from its start), never
/// of whatever the path names now.
pub fn handle_mark(path: &Path, file: &mut fs::File) -> Result<Mark> {
    file.rewind().map_err(|e| Error::io_at(path, e))?;
    opened_file_mark(path, file)
}

/// The mark a file holding exactly `bytes` has: the mark of what this
/// process wrote, never of whatever a path names later.
pub fn bytes_mark(bytes: &[u8]) -> Mark {
    use sha2::{Digest as _, Sha256};

    let len = bytes.len() as u64;
    let mut hasher = Sha256::new();
    hasher.update(len.to_le_bytes());
    if len <= 2 * MARK_SPAN {
        hasher.update(bytes);
    } else {
        let span = MARK_SPAN as usize;
        hasher.update(&bytes[..span]);
        hasher.update(&bytes[bytes.len() - span..]);
    }
    Mark::File {
        len,
        sha256: crate::schema::hex(&hasher.finalize()),
    }
}

/// Streaming builder for [`Mark::File`] that computes the exact same hash as
/// [`bytes_mark`] in constant memory (`2 * MARK_SPAN` bytes).
#[derive(Default)]
pub struct FileMarkBuilder {
    len: u64,
    head: Vec<u8>,
    tail: Vec<u8>,
    tail_pos: usize,
}

impl FileMarkBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn update(&mut self, mut bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let span = MARK_SPAN as usize;
        self.len = self
            .len
            .checked_add(bytes.len() as u64)
            .expect("file length overflows u64");
        if self.head.len() < span {
            let take = (span - self.head.len()).min(bytes.len());
            self.head.extend_from_slice(&bytes[..take]);
            bytes = &bytes[take..];
        }
        if bytes.is_empty() {
            return;
        }
        if bytes.len() >= span {
            let recent = &bytes[bytes.len() - span..];
            self.tail.clear();
            self.tail.extend_from_slice(recent);
            self.tail_pos = 0;
            return;
        }
        if self.tail.len() < span {
            let take = (span - self.tail.len()).min(bytes.len());
            self.tail.extend_from_slice(&bytes[..take]);
            bytes = &bytes[take..];
        }
        if !bytes.is_empty() {
            let first = (span - self.tail_pos).min(bytes.len());
            self.tail[self.tail_pos..self.tail_pos + first].copy_from_slice(&bytes[..first]);
            let rem = bytes.len() - first;
            if rem > 0 {
                self.tail[..rem].copy_from_slice(&bytes[first..]);
            }
            self.tail_pos = (self.tail_pos + bytes.len()) % span;
        }
    }

    pub fn finish(self) -> Mark {
        use sha2::{Digest as _, Sha256};

        let mut hasher = Sha256::new();
        hasher.update(self.len.to_le_bytes());
        hasher.update(&self.head);
        if !self.tail.is_empty() {
            hasher.update(&self.tail[self.tail_pos..]);
            hasher.update(&self.tail[..self.tail_pos]);
        }
        Mark::File {
            len: self.len,
            sha256: crate::schema::hex(&hasher.finalize()),
        }
    }
}

/// Marks the file from its open handle, with its cursor at the start.
pub fn opened_file_mark(path: &Path, file: &mut fs::File) -> Result<Mark> {
    use sha2::{Digest as _, Sha256};

    let len = file.metadata().map_err(|e| Error::io_at(path, e))?.len();
    let mut hasher = Sha256::new();
    hasher.update(len.to_le_bytes());
    let mut buf = [0u8; 64 * 1024];
    let mut hash_exact = |file: &mut fs::File, mut remaining: u64| -> Result<()> {
        while remaining > 0 {
            let want = (remaining as usize).min(buf.len());
            let n = match file.read(&mut buf[..want]) {
                Ok(n) => n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(Error::io_at(path, e)),
            };
            if n == 0 {
                return Err(Error::io_at(
                    path,
                    std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "file length changed while hashing",
                    ),
                ));
            }
            hasher.update(&buf[..n]);
            remaining -= n as u64;
        }
        Ok(())
    };
    if len <= 2 * MARK_SPAN {
        hash_exact(file, len)?;
    } else {
        hash_exact(file, MARK_SPAN)?;
        file.seek(SeekFrom::Start(len - MARK_SPAN))
            .map_err(|e| Error::io_at(path, e))?;
        hash_exact(file, MARK_SPAN)?;
    }
    Ok(Mark::File {
        len,
        sha256: crate::schema::hex(&hasher.finalize()),
    })
}

/// Full-content mark of `bytes` (length + SHA-256 of every byte).
pub fn full_bytes_mark(bytes: &[u8]) -> Mark {
    use sha2::{Digest as _, Sha256};
    let len = bytes.len() as u64;
    let mut hasher = Sha256::new();
    hasher.update(len.to_le_bytes());
    hasher.update(bytes);
    Mark::FullFile {
        len,
        sha256: crate::schema::hex(&hasher.finalize()),
    }
}

/// Full-content mark of the regular file at `path`.
pub fn full_file_mark(path: &Path) -> Result<Mark> {
    let mut file = open_file_for_mark(path)?;
    full_opened_file_mark(path, &mut file)
}

/// Full-content mark behind an open handle (read from its start).
pub fn full_handle_mark(path: &Path, file: &mut fs::File) -> Result<Mark> {
    file.rewind().map_err(|e| Error::io_at(path, e))?;
    full_opened_file_mark(path, file)
}

/// Writes `buf` to `file`, returning how many bytes succeeded before any error.
pub fn write_all_counting(file: &mut fs::File, mut buf: &[u8]) -> (usize, std::io::Result<()>) {
    use std::io::Write as _;
    let mut written = 0usize;
    while !buf.is_empty() {
        match file.write(buf) {
            Ok(0) => {
                return (
                    written,
                    Err(std::io::Error::new(
                        std::io::ErrorKind::WriteZero,
                        "failed to write whole buffer",
                    )),
                );
            }
            Ok(n) => {
                written += n;
                buf = &buf[n..];
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return (written, Err(e)),
        }
    }
    (written, Ok(()))
}

/// Truncates `file` back to `old_len` and syncs data ONLY if the file currently
/// holds exactly the original prefix (`old_len`, `prev_sha`) followed by the
/// exact `written` bytes from `appended` (never discarding foreign bytes).
pub fn rollback_verified_append(
    file: &mut fs::File,
    old_len: u64,
    prev_sha: &str,
    appended: &[u8],
    written: usize,
) -> bool {
    use sha2::{Digest as _, Sha256};
    let Some(expected_len) = old_len.checked_add(written as u64) else {
        return false;
    };
    let Ok(meta) = file.metadata() else {
        return false;
    };
    if meta.len() != expected_len || written > appended.len() {
        return false;
    }
    if file.rewind().is_err() {
        return false;
    }
    let mut hasher = Sha256::new();
    hasher.update(old_len.to_le_bytes());
    let mut buf = [0u8; 64 * 1024];
    let mut rem = old_len;
    while rem > 0 {
        let want = (rem as usize).min(buf.len());
        match file.read(&mut buf[..want]) {
            Ok(0) | Err(_) => return false,
            Ok(n) => {
                hasher.update(&buf[..n]);
                rem -= n as u64;
            }
        }
    }
    if crate::schema::hex(&hasher.finalize()) != prev_sha {
        return false;
    }
    if written == 0 {
        return true;
    }
    let mut suffix = Vec::with_capacity(written);
    if file
        .by_ref()
        .take((written as u64).saturating_add(1))
        .read_to_end(&mut suffix)
        .is_err()
    {
        return false;
    }
    if suffix != appended[..written] {
        return false;
    }
    file.set_len(old_len).is_ok() && fsutil::sync_file_data(file).is_ok()
}

#[cfg(any(
    test,
    feature = "test-support",
    all(debug_assertions, feature = "test-no-fsync")
))]
thread_local! {
    static BEFORE_APPEND_WRITE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Test hook: run `hook` once on the current thread inside
/// [`verify_and_append_full_mark`] right after positioning at EOF and before
/// writing `appended` (only active in tests / `test-support` / debug `test-no-fsync`).
#[doc(hidden)]
#[cfg(any(
    test,
    feature = "test-support",
    all(debug_assertions, feature = "test-no-fsync")
))]
pub fn on_next_append_after_seek(hook: Option<Box<dyn FnOnce()>>) {
    BEFORE_APPEND_WRITE.with(|cell| {
        *cell.borrow_mut() = hook;
    });
}

#[cfg(any(
    test,
    feature = "test-support",
    all(debug_assertions, feature = "test-no-fsync")
))]
fn run_before_append_write_hook() {
    let hook = BEFORE_APPEND_WRITE.with(|cell| cell.borrow_mut().take());
    if let Some(hook) = hook {
        hook();
    }
}

/// Verifies `file` against `prev`, appends `appended`, flushes data with
/// [`fsutil::sync_file_data`], and returns the updated full-content mark in a
/// single read pass (avoiding re-reading the file a second time after append).
/// Returns `Ok(None)` if `file` no longer matches `prev` or if the post-write
/// file length drifted due to a concurrent writer.
pub fn verify_and_append_full_mark(
    path: &Path,
    file: &mut fs::File,
    prev: &Mark,
    appended: &[u8],
) -> Result<Option<Mark>> {
    use std::io::{Seek as _, SeekFrom};
    let Mark::FullFile {
        len: prev_len,
        sha256: prev_sha,
    } = prev
    else {
        if !prev.matches_handle(path, file)? {
            return Ok(None);
        }
        let Mark::FullFile {
            len: old_len,
            sha256: old_sha,
        } = full_handle_mark(path, file)?
        else {
            unreachable!("full_handle_mark always returns FullFile");
        };
        let Some(expected_len) = old_len.checked_add(appended.len() as u64) else {
            return Err(Error::io_at(
                path,
                std::io::Error::other("file length overflow"),
            ));
        };
        file.seek(SeekFrom::End(0))
            .map_err(|e| Error::io_at(path, e))?;
        #[cfg(any(
            test,
            feature = "test-support",
            all(debug_assertions, feature = "test-no-fsync")
        ))]
        run_before_append_write_hook();
        let (written, write_res) = write_all_counting(file, appended);
        let outcome = write_res
            .and_then(|()| fsutil::sync_file_data(file))
            .map_err(|e| Error::io_at(path, e))
            .and_then(|()| {
                let actual_len = file.metadata().map_err(|e| Error::io_at(path, e))?.len();
                if actual_len != expected_len {
                    return Ok(None);
                }
                full_handle_mark(path, file).map(Some)
            });
        return match outcome {
            Ok(mark) => Ok(mark),
            Err(err) => {
                let _ = rollback_verified_append(file, old_len, &old_sha, appended, written);
                Err(err)
            }
        };
    };
    use sha2::{Digest as _, Sha256};
    let old_len = file.metadata().map_err(|e| Error::io_at(path, e))?.len();
    if old_len != *prev_len {
        return Ok(None);
    }
    let Some(new_len) = old_len.checked_add(appended.len() as u64) else {
        return Err(Error::io_at(
            path,
            std::io::Error::other("file length overflow"),
        ));
    };
    file.rewind().map_err(|e| Error::io_at(path, e))?;
    let mut old_hasher = Sha256::new();
    old_hasher.update(old_len.to_le_bytes());
    let mut new_hasher = Sha256::new();
    new_hasher.update(new_len.to_le_bytes());
    let mut buf = [0u8; 64 * 1024];
    let mut seen = 0u64;
    loop {
        let n = file.read(&mut buf).map_err(|e| Error::io_at(path, e))?;
        if n == 0 {
            break;
        }
        seen = seen.saturating_add(n as u64);
        old_hasher.update(&buf[..n]);
        new_hasher.update(&buf[..n]);
    }
    if seen != old_len || crate::schema::hex(&old_hasher.finalize()) != *prev_sha {
        return Ok(None);
    }
    file.seek(SeekFrom::End(0))
        .map_err(|e| Error::io_at(path, e))?;
    #[cfg(any(
        test,
        feature = "test-support",
        all(debug_assertions, feature = "test-no-fsync")
    ))]
    run_before_append_write_hook();
    let (written, write_res) = write_all_counting(file, appended);
    if let Err(e) = write_res.and_then(|()| fsutil::sync_file_data(file)) {
        let _ = rollback_verified_append(file, old_len, prev_sha, appended, written);
        return Err(Error::io_at(path, e));
    }
    let actual_len = file.metadata().map_err(|e| Error::io_at(path, e))?.len();
    if actual_len != new_len {
        // Another writer modified the file concurrently; refuse publication and leave
        // the file intact so foreign bytes are never discarded.
        return Ok(None);
    }
    new_hasher.update(appended);
    Ok(Some(Mark::FullFile {
        len: new_len,
        sha256: crate::schema::hex(&new_hasher.finalize()),
    }))
}

/// Full-content mark of an open file whose cursor is at the start.
pub fn full_opened_file_mark(path: &Path, file: &mut fs::File) -> Result<Mark> {
    use sha2::{Digest as _, Sha256};
    let len = file.metadata().map_err(|e| Error::io_at(path, e))?.len();
    let mut hasher = Sha256::new();
    hasher.update(len.to_le_bytes());
    let mut buf = [0u8; 64 * 1024];
    let mut seen = 0u64;
    loop {
        let n = file.read(&mut buf).map_err(|e| Error::io_at(path, e))?;
        if n == 0 {
            break;
        }
        seen = seen.saturating_add(n as u64);
        hasher.update(&buf[..n]);
    }
    if seen != len {
        return Err(Error::io_at(
            path,
            std::io::Error::other("file length changed while hashing"),
        ));
    }
    Ok(Mark::FullFile {
        len,
        sha256: crate::schema::hex(&hasher.finalize()),
    })
}

#[derive(Deserialize)]
struct CaptureIdentity {
    #[serde(rename = "version")]
    _version: crate::lifecycle::JournalVersion,
    session_id: String,
    started_at: String,
    #[serde(default)]
    meta: CaptureLibrary,
}

#[derive(Default, Deserialize)]
struct CaptureLibrary {
    #[serde(default)]
    library_root: Option<PathBuf>,
}

/// The identity of the capture journal in `dir`, from its manifest.
pub fn capture_mark(dir: &Path) -> Result<Mark> {
    let path = dir.join(crate::lifecycle::SESSION_MANIFEST);
    let id: CaptureIdentity = fsutil::read_json(&path)?;
    Ok(Mark::Capture {
        session: id.session_id,
        started_at: id.started_at,
        library: id.meta.library_root,
    })
}

/// Result of preflighting an existing or new template output against one
/// opened [`StoreRoot`] and meeting [`Ledger`]. Only verified, recorded
/// full-content marks carry a bracketed `version`.
pub(crate) struct TemplatePreflight {
    pub(crate) mark: Option<Mark>,
    pub(crate) version: Option<crate::cleanup::FileVersion>,
}

/// How `entry` of `store` compares with what is there now.
pub fn check(store: &Store, entry: &Entry) -> Check {
    match StoreRoot::open(&store.base) {
        Ok(Some(root)) => check_with_root(&root, store, entry),
        Ok(None) => Check::Missing,
        Err(e) => Check::Unreadable(e),
    }
}

fn check_with_root(root: &StoreRoot, store: &Store, entry: &Entry) -> Check {
    let listed = store.resolve(entry);
    // Reached from the store root without following a link: a link on the
    // way, or at the entry itself, is not what BroScribe made.
    let path = match root.check(&listed, |_| true) {
        Ok(Some(path)) => path,
        Ok(None) => return Check::Missing,
        Err((at, crate::cleanup::Doubt::Unreadable)) => {
            return Check::Unreadable(Error::Schema(format!("{}: cannot be read", at.display())));
        }
        Err(_) => return Check::Changed,
    };
    let found = match fs::symlink_metadata(&path) {
        Ok(meta) => meta.file_type(),
        Err(e) if e.kind() == ErrorKind::NotFound => return Check::Missing,
        Err(e) => return Check::Unreadable(Error::io_at(&path, e)),
    };
    let folder = matches!(
        entry.mark,
        Mark::Folder | Mark::Job { .. } | Mark::Capture { .. }
    );
    // inspected: a file type already read, not I/O
    if found.is_symlink() || folder != found.is_dir() || (!folder && !found.is_file()) {
        return Check::Changed;
    }
    let now = match &entry.mark {
        Mark::Folder | Mark::Rewritten => return Check::Matches,
        Mark::UnfinishedStage => return Check::Changed,
        Mark::Job { id, journal } => {
            let record = path.join(crate::queue::JOB_JSON);
            return match fsutil::read_json::<serde_json::Value>(&record) {
                Ok(job) if job.get("id").and_then(|v| v.as_str()) != Some(id.as_str()) => {
                    Check::Changed
                }
                Ok(job) => match (journal, job.pointer("/input/journal_dir")) {
                    (None, _) => Check::Matches,
                    (Some(journal), Some(read)) if read.as_str() == journal.to_str() => {
                        Check::Matches
                    }
                    (Some(_), Some(_)) => Check::Changed,
                    // A record that lost what it reads cannot say whose it is.
                    (Some(_), None) => Check::Unreadable(Error::Schema(format!(
                        "{}: the record no longer names its journal",
                        record.display()
                    ))),
                },
                // A folder whose record is gone is still the job's folder.
                Err(Error::NotFound(_)) => Check::Matches,
                // A record that does not read cannot say it is another job.
                Err(e) => Check::Unreadable(e),
            };
        }
        // What an interrupted removal left of the journal has no manifest.
        // A folder without its session record is no proof of the capture.
        Mark::Capture { .. } => capture_mark(&path),
        Mark::File { .. } => file_mark(&path),
        Mark::FullFile { .. } => full_file_mark(&path),
    };
    match now {
        Ok(mark) if mark == entry.mark => Check::Matches,
        Ok(_) => Check::Changed,
        Err(Error::NotFound(_)) => Check::Changed,
        Err(e @ Error::Io { .. }) => Check::Unreadable(e),
        Err(e @ Error::Schema(_)) if entry.kind == Kind::Journal => Check::Unreadable(e),
        Err(_) => Check::Changed,
    }
}

#[cfg(test)]
mod tests;
